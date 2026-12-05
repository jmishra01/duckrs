//! The kernel: one connection, on a thread of its own, that runs the notebook's SQL.
//!
//! Every cell runs on the same connection, so what one cell sets up (`SET`, `USE`, temporary tables, a transaction)
//! the next one sees. A run hands its rows over as they are made ([`Connection::query_stream`]) through a channel of
//! a few chunks, so a result of millions of rows is never all in memory: the page reads the first rows, and later
//! rows as it scrolls ([`Kernel::page`]). The connection stays inside that query until the result has been read to
//! its end or closed, so one result is open at a time; running a cell closes the one before.

use pintail::arrow::array::RecordBatch;
use pintail::arrow::datatypes::{Field, Schema, SchemaRef};
use pintail::{Connection, Database, Error, ErrorKind, InterruptHandle, StreamItem};
use std::collections::HashMap;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How many chunks the query may run ahead of the reader.
const AHEAD: usize = 4;
/// The most rows one page may ask for.
pub const MAX_PAGE_ROWS: usize = 100_000;

/// What the kernel thread sends a reader: the columns, then rows a batch at a time, then how the query ended.
enum Item {
    Columns(SchemaRef),
    Batch(RecordBatch),
    End(Result<(), Error>),
}

struct Job {
    sql: String,
    /// where the items of the run go
    items: SyncSender<Item>,
}

/// A result whose rows have not all been read.
struct Cursor {
    id: u64,
    schema: SchemaRef,
    items: Receiver<Item>,
    /// an item read ahead to see whether the rows had ended, to give out first
    pending: Option<Item>,
}

/// How long a full page waits to see whether its rows were the last: a result that ends exactly at a page's end is
/// then done at once, not after one more request for no rows.
const END_WAIT: Duration = Duration::from_millis(10);

/// Some rows of a result.
pub struct Page {
    /// the id to ask for the next page with; the same for every page of one run
    pub id: u64,
    pub schema: SchemaRef,
    pub batches: Vec<RecordBatch>,
    /// whether these are the last rows
    pub done: bool,
    /// from the start of the run to this page
    pub elapsed: Duration,
}

/// Why a run or a page failed.
pub enum Failure {
    /// the SQL failed: the engine's error
    Sql(Error),
    /// the result was closed (a later run closed it) or never existed
    Gone,
    /// the kernel thread has stopped
    Stopped,
}

pub struct Kernel {
    jobs: Mutex<std::sync::mpsc::Sender<Job>>,
    interrupt: InterruptHandle,
    /// runs one at a time
    running: Mutex<()>,
    cursor: Mutex<Option<Cursor>>,
    /// the id of the latest run; a page being read of an older one is dropped, not kept open, when it ends
    latest: Mutex<u64>,
    /// when each open run started, for the elapsed time of its pages
    started: Mutex<HashMap<u64, Instant>>,
}

impl Kernel {
    /// Connects to `database` and starts the kernel thread.
    pub fn start(database: &Database) -> pintail::Result<Self> {
        let connection = database.connect()?;
        let interrupt = connection.interrupt_handle();
        let (jobs, receiver) = std::sync::mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("pintail-notebook-kernel".into())
            .spawn(move || serve_jobs(connection, receiver))
            .map_err(|e| Error::new(ErrorKind::Io, format!("cannot start the kernel thread: {e}")))?;
        Ok(Kernel {
            jobs: Mutex::new(jobs),
            interrupt,
            running: Mutex::new(()),
            cursor: Mutex::new(None),
            latest: Mutex::new(0),
            started: Mutex::new(HashMap::new()),
        })
    }

    /// Runs `sql` (one or more statements; the last one's rows are the result) and returns its first `rows` rows.
    /// Closes the result before it. Blocks until those rows are there or the query ends.
    pub fn run(&self, sql: &str, rows: usize) -> Result<Page, Failure> {
        let _running = lock(&self.running);
        let started = Instant::now();
        // the connection is still inside the last run's query while its result is open: closing it ends that query.
        // The id moves on under the cursor's lock, so a page of the last run read meanwhile can't put it back.
        let (id, closed) = {
            let mut open = lock(&self.cursor);
            let mut latest = lock(&self.latest);
            *latest += 1;
            (*latest, open.take())
        };
        if let Some(closed) = closed {
            lock(&self.started).remove(&closed.id);
        }
        let (sender, items) = sync_channel(AHEAD);
        lock(&self.jobs)
            .send(Job {
                sql: sql.to_string(),
                items: sender,
            })
            .map_err(|_| Failure::Stopped)?;
        let schema = match items.recv() {
            Ok(Item::Columns(schema)) => schema,
            Ok(Item::End(Err(error))) => return Err(Failure::Sql(error)),
            Ok(Item::End(Ok(()))) => Arc::new(Schema::empty()),
            Ok(Item::Batch(_)) | Err(_) => return Err(Failure::Stopped),
        };
        let cursor = Cursor {
            id,
            schema,
            items,
            pending: None,
        };
        lock(&self.started).insert(id, started);
        self.read(cursor, rows)
    }

    /// The next `rows` rows of the open result `id`.
    pub fn page(&self, id: u64, rows: usize) -> Result<Page, Failure> {
        let cursor = {
            let mut open = lock(&self.cursor);
            match open.take() {
                Some(cursor) if cursor.id == id => cursor,
                other => {
                    *open = other;
                    return Err(Failure::Gone);
                }
            }
        };
        self.read(cursor, rows)
    }

    /// Closes result `id`, if it is the open one; the query behind it stops.
    pub fn close(&self, id: u64) {
        let mut open = lock(&self.cursor);
        if open.as_ref().is_some_and(|c| c.id == id) {
            *open = None;
            lock(&self.started).remove(&id);
        }
    }

    /// Stops the query that is running, with an `INTERRUPT` error.
    pub fn cancel(&self) {
        self.interrupt.interrupt();
    }

    /// Reads up to `rows` rows from `cursor`; keeps it open if the result goes on.
    fn read(&self, mut cursor: Cursor, rows: usize) -> Result<Page, Failure> {
        let rows = rows.clamp(1, MAX_PAGE_ROWS);
        let mut batches = Vec::new();
        let mut read = 0;
        let mut done = false;
        while read < rows {
            let item = match cursor.pending.take() {
                Some(item) => Ok(item),
                None => cursor.items.recv(),
            };
            match item {
                Ok(Item::Batch(batch)) => {
                    read += batch.num_rows();
                    batches.push(batch);
                }
                Ok(Item::End(Ok(()))) => {
                    done = true;
                    break;
                }
                Ok(Item::End(Err(error))) => {
                    lock(&self.started).remove(&cursor.id);
                    return Err(Failure::Sql(error));
                }
                Ok(Item::Columns(_)) | Err(_) => {
                    lock(&self.started).remove(&cursor.id);
                    return Err(Failure::Stopped);
                }
            }
        }
        if !done {
            match cursor.items.recv_timeout(END_WAIT) {
                Ok(Item::End(Ok(()))) => done = true,
                Ok(item) => cursor.pending = Some(item),
                // still running, or gone: the next page says which
                Err(_) => {}
            }
        }
        let id = cursor.id;
        let schema = cursor.schema.clone();
        let elapsed = {
            let mut started = lock(&self.started);
            let elapsed = started.get(&id).map(Instant::elapsed).unwrap_or_default();
            if done {
                started.remove(&id);
            }
            elapsed
        };
        if !done {
            // a run that started while this page was read has closed this result; dropping it ends its query
            let mut open = lock(&self.cursor);
            if *lock(&self.latest) == id {
                *open = Some(cursor);
            } else {
                drop(open);
                lock(&self.started).remove(&id);
            }
        }
        Ok(Page {
            id,
            schema,
            batches,
            done,
            elapsed,
        })
    }
}

/// The kernel thread: runs each job's SQL and sends its items, until the server drops the job sender.
fn serve_jobs(mut connection: Connection, jobs: Receiver<Job>) {
    for job in jobs {
        let mut columns: Option<(SchemaRef, Vec<pintail::LogicalType>)> = None;
        let result = connection.query_stream(&job.sql, |item| {
            match item {
                StreamItem::Columns { names, types } => {
                    let schema = Arc::new(typed_schema(&names, &types));
                    send(&job.items, Item::Columns(schema.clone()))?;
                    columns = Some((schema, types));
                }
                StreamItem::Chunk(mut chunk) => {
                    let Some((schema, types)) = &columns else {
                        return Err(Error::new(ErrorKind::Internal, "rows came before their columns"));
                    };
                    let batch = pintail::chunk_batch(&mut chunk, schema, types)?;
                    send(&job.items, Item::Batch(batch))?;
                }
            }
            Ok(())
        });
        // the reader may be gone (the result was closed), and then nobody waits for the end
        let _ = job.items.send(Item::End(result));
    }
}

fn send(items: &SyncSender<Item>, item: Item) -> pintail::Result<()> {
    // an error here stops the query: the reader closed the result
    items
        .send(item)
        .map_err(|_| Error::new(ErrorKind::Interrupt, "the result was closed"))
}

/// The Arrow schema of the columns, each field carrying its PintailDB type as `pintail.type`, for the grid's
/// column heads (Arrow has no VARCHAR or HUGEINT of its own).
fn typed_schema(names: &[String], types: &[pintail::LogicalType]) -> Schema {
    let schema = pintail::arrow_schema_of(names, types);
    let fields: Vec<Field> = schema
        .fields()
        .iter()
        .zip(types)
        .map(|(field, ty)| {
            let mut metadata = field.metadata().clone();
            metadata.insert("pintail.type".to_string(), ty.to_string());
            field.as_ref().clone().with_metadata(metadata)
        })
        .collect();
    Schema::new(fields)
}

/// A lock that a panicked holder doesn't make unusable: what it guards stays consistent between statements.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}
