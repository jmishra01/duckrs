//! `pintail._pintail`: the native part of the `pintail` Python package (`docs/PYTHON_PACKAGE_DESIGN.md`).
//! A DB-API 2.0 connection over the public `pintail` API. The package's Python layer (`python/pintail`) defines
//! the exceptions and `connect`'s documentation, and re-exports what is here.

mod arrow_io;
mod convert;
mod error;
mod params;
mod pytypes;

use arrow_io::ScanState;
use pintail::arrow::datatypes::SchemaRef;
use pintail::arrow::record_batch::RecordBatch;
use pintail::{Database, ErrorKind, LogicalType, QueryResult, Value};
use pyo3::prelude::*;
use pyo3::types::{PyCapsule, PyDict, PyList, PyTuple};
use pyo3_arrow::{PyRecordBatchReader, PyTable};
use pytypes::PyTypes;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// Rows per record batch of a fetched result.
const BATCH_ROWS: usize = 2048;

/// The rows of the last statement a connection ran, and how far fetching has got.
struct ResultSet {
    names: Vec<String>,
    types: Vec<LogicalType>,
    batches: Vec<RecordBatch>,
    /// the batch and the row in it that the next fetch starts at
    batch: usize,
    row: usize,
}

impl ResultSet {
    fn new(result: &QueryResult) -> pintail::Result<Self> {
        Ok(Self {
            names: result.names.clone(),
            types: result.types.clone(),
            batches: pintail::record_batches(result, BATCH_ROWS)?,
            batch: 0,
            row: 0,
        })
    }

    /// Up to `limit` more rows as tuples, a column of a batch at a time.
    fn fetch(&mut self, t: &PyTypes<'_>, limit: usize) -> PyResult<Vec<Py<PyAny>>> {
        let mut rows = Vec::new();
        while rows.len() < limit && self.batch < self.batches.len() {
            let batch = &self.batches[self.batch];
            let take = (batch.num_rows() - self.row).min(limit - rows.len());
            let part = batch.slice(self.row, take);
            let columns = part
                .columns()
                .iter()
                .zip(&self.types)
                .map(|(array, ty)| convert::column(t, ty, array.as_ref()))
                .collect::<PyResult<Vec<_>>>()?;
            let mut columns: Vec<_> = columns.into_iter().map(Vec::into_iter).collect();
            for _ in 0..take {
                let row = columns.iter_mut().map(|c| c.next().expect("a value per row"));
                rows.push(PyTuple::new(t.py, row)?.into_any().unbind());
            }
            self.row += take;
            if self.row == batch.num_rows() {
                self.batch += 1;
                self.row = 0;
            }
        }
        Ok(rows)
    }

    /// The rows not fetched yet, as record batches of their schema; fetching then has nothing left.
    fn take_remaining(&mut self) -> (SchemaRef, Vec<RecordBatch>) {
        let schema = self.batches[0].schema();
        let mut remaining = Vec::new();
        for (i, batch) in self.batches.iter().enumerate().skip(self.batch) {
            let start = if i == self.batch { self.row } else { 0 };
            remaining.push(batch.slice(start, batch.num_rows() - start));
        }
        self.batch = self.batches.len();
        self.row = 0;
        (schema, remaining)
    }
}

/// Rows per record batch of `fetch_record_batch` and the Arrow stream, by default (as in DuckDB).
const ARROW_BATCH_ROWS: usize = 1_000_000;

/// A connection to a PintailDB database, which is also its own DB-API cursor: `execute` runs a statement on it, and
/// `fetchone` / `fetchmany` / `fetchall` give the rows of the last one.
#[pyclass(frozen, module = "pintail", name = "Connection")]
pub struct PyConnection {
    database: Arc<Database>,
    /// `None` once closed
    connection: Mutex<Option<pintail::Connection>>,
    result: Mutex<Option<ResultSet>>,
    arraysize: AtomicUsize,
    /// what the connection's replacement scan reads Python objects from
    scans: Arc<ScanState>,
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What a statement is run with: no parameters, parameters in order, or by name.
enum Parameters {
    None,
    Positional(Vec<Value>),
    Named(HashMap<String, Value>),
}

impl Parameters {
    fn from_py(t: &PyTypes<'_>, parameters: Option<&Bound<'_, PyAny>>) -> PyResult<Self> {
        let Some(parameters) = parameters.filter(|p| !p.is_none()) else {
            return Ok(Self::None);
        };
        if let Ok(dict) = parameters.cast::<PyDict>() {
            let mut named = HashMap::with_capacity(dict.len());
            for (key, value) in dict.iter() {
                let name: String = key.extract()?;
                named.insert(name.to_lowercase(), params::to_value(t, &value)?);
            }
            return Ok(Self::Named(named));
        }
        if parameters.is_instance_of::<pyo3::types::PyString>() {
            return Err(error::programming(
                t.py,
                "parameters must be a sequence or a dict, not a string",
            ));
        }
        let values = parameters
            .try_iter()?
            .map(|item| params::to_value(t, &item?))
            .collect::<PyResult<Vec<_>>>()?;
        Ok(Self::Positional(values))
    }
}

impl PyConnection {
    fn new(database: Arc<Database>, mut connection: pintail::Connection) -> Self {
        let scans = Arc::new(ScanState::default());
        let scan = scans.clone();
        connection.add_replacement_scan(move |name| scan.scan(name));
        Self {
            database,
            connection: Mutex::new(Some(connection)),
            result: Mutex::new(None),
            arraysize: AtomicUsize::new(1),
            scans,
        }
    }

    /// Runs `sql` (see [`Self::run_in`]) with the variables of the Python code that called into the connection in
    /// reach of the replacement scan.
    fn run(&self, py: Python<'_>, sql: &str, parameters: Parameters) -> PyResult<()> {
        // a call from Rust code pushes no frame: frame 0 is the caller's
        let frame = py
            .import("sys")
            .and_then(|sys| sys.call_method1("_getframe", (0,)))
            .ok()
            .map(Bound::unbind);
        *lock(&self.scans.frame) = frame;
        let outcome = self.run_in(py, sql, parameters);
        let frame = lock(&self.scans.frame).take();
        drop(frame);
        outcome
    }

    /// The rows the last statement left to fetch, as Arrow record batches of `rows` rows.
    fn take_arrow(&self, py: Python<'_>, rows: usize) -> PyResult<(SchemaRef, Vec<RecordBatch>)> {
        if lock(&self.connection).is_none() {
            return Err(error::programming(py, "Connection already closed"));
        }
        let mut result = lock(&self.result);
        let result = result
            .as_mut()
            .ok_or_else(|| error::programming(py, "No open result set: run a statement with execute() first"))?;
        let (schema, batches) = result.take_remaining();
        let batches = py
            .detach(|| arrow_io::rechunk(&schema, batches, rows))
            .map_err(|e| error::raise(py, "InvalidInputException", e.to_string()))?;
        Ok((schema, batches))
    }

    /// Runs `sql` with `parameters` without holding the GIL, and keeps its result for fetching.
    fn run_in(&self, py: Python<'_>, sql: &str, parameters: Parameters) -> PyResult<()> {
        let outcome = py.detach(|| -> Result<pintail::Result<ResultSet>, &'static str> {
            let mut guard = lock(&self.connection);
            let connection = guard.as_mut().ok_or("Connection already closed")?;
            Ok((|| {
                let result = match parameters {
                    Parameters::None => connection.query(sql)?,
                    Parameters::Positional(values) => {
                        let statement = connection.prepare(sql)?;
                        connection.execute(&statement, &values)?
                    }
                    Parameters::Named(values) => {
                        let statement = connection.prepare(sql)?;
                        connection.execute_named(&statement, values)?
                    }
                };
                ResultSet::new(&result)
            })())
        });
        match outcome {
            Err(message) => Err(error::programming(py, message)),
            Ok(Err(e)) => {
                *lock(&self.result) = None;
                Err(error::engine(py, &e, Some(sql)))
            }
            Ok(Ok(result)) => {
                *lock(&self.result) = Some(result);
                Ok(())
            }
        }
    }

    /// Runs `sql`, which takes no parameters, and drops its result; an error of kind `quiet` is not one.
    fn run_ignoring(&self, py: Python<'_>, sql: &str, quiet: Option<ErrorKind>) -> PyResult<()> {
        let outcome = py.detach(|| -> Result<pintail::Result<()>, &'static str> {
            let mut guard = lock(&self.connection);
            let connection = guard.as_mut().ok_or("Connection already closed")?;
            Ok(connection.query(sql).map(drop))
        });
        match outcome {
            Err(message) => Err(error::programming(py, message)),
            Ok(Err(e)) if Some(e.kind) == quiet => Ok(()),
            Ok(Err(e)) => Err(error::engine(py, &e, Some(sql))),
            Ok(Ok(())) => Ok(()),
        }
    }

    fn fetch(&self, py: Python<'_>, limit: usize) -> PyResult<Vec<Py<PyAny>>> {
        if lock(&self.connection).is_none() {
            return Err(error::programming(py, "Connection already closed"));
        }
        let mut result = lock(&self.result);
        let result = result
            .as_mut()
            .ok_or_else(|| error::programming(py, "No open result set: run a statement with execute() first"))?;
        result.fetch(&PyTypes::new(py)?, limit)
    }
}

#[pymethods]
impl PyConnection {
    /// Runs one statement, or several separated by `;` (without parameters), and keeps the result of the last
    /// for `fetchone` / `fetchmany` / `fetchall`. `parameters` is a sequence for `?` and `$1`, or a dict for
    /// `$name`. Returns the connection.
    #[pyo3(signature = (query, parameters = None))]
    fn execute<'py>(
        slf: &Bound<'py, Self>,
        query: &str,
        parameters: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, Self>> {
        let py = slf.py();
        let parameters = Parameters::from_py(&PyTypes::new(py)?, parameters)?;
        slf.get().run(py, query, parameters)?;
        Ok(slf.clone())
    }

    /// Runs `query` once for each item of `parameters`. Returns the connection.
    fn executemany<'py>(
        slf: &Bound<'py, Self>,
        query: &str,
        parameters: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, Self>> {
        let py = slf.py();
        let t = PyTypes::new(py)?;
        for item in parameters.try_iter()? {
            let item = item?;
            let parameters = Parameters::from_py(&t, Some(&item))?;
            slf.get().run(py, query, parameters)?;
        }
        Ok(slf.clone())
    }

    /// The next row as a tuple, or `None` after the last.
    fn fetchone(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        Ok(self.fetch(py, 1)?.pop().unwrap_or_else(|| py.None()))
    }

    /// Up to `size` more rows (`arraysize` when not given) as a list of tuples.
    #[pyo3(signature = (size = None))]
    fn fetchmany<'py>(&self, py: Python<'py>, size: Option<usize>) -> PyResult<Bound<'py, PyList>> {
        let size = size.unwrap_or_else(|| self.arraysize.load(Ordering::Relaxed));
        PyList::new(py, self.fetch(py, size)?)
    }

    /// The rows not fetched yet, as a list of tuples.
    fn fetchall<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        PyList::new(py, self.fetch(py, usize::MAX)?)
    }

    /// The columns of the last result, as 7-tuples `(name, type, None, None, None, None, None)`, the type as its
    /// SQL name; `None` before any statement.
    #[getter]
    fn description<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyList>>> {
        let result = lock(&self.result);
        let Some(result) = result.as_ref() else {
            return Ok(None);
        };
        let columns = result.names.iter().zip(&result.types).map(|(name, ty)| {
            (
                name.as_str(),
                ty.to_string(),
                py.None(),
                py.None(),
                py.None(),
                py.None(),
                py.None(),
            )
        });
        Ok(Some(PyList::new(py, columns)?))
    }

    /// Always -1, as in DuckDB: a result's row count is known only once it is fetched.
    #[getter]
    fn rowcount(&self) -> i64 {
        -1
    }

    /// How many rows `fetchmany` fetches by default.
    #[getter]
    fn get_arraysize(&self) -> usize {
        self.arraysize.load(Ordering::Relaxed)
    }

    #[setter]
    fn set_arraysize(&self, size: usize) {
        self.arraysize.store(size.max(1), Ordering::Relaxed);
    }

    /// A new connection to the same database, with its own transaction and result.
    fn cursor(&self, py: Python<'_>) -> PyResult<PyConnection> {
        if lock(&self.connection).is_none() {
            return Err(error::programming(py, "Connection already closed"));
        }
        let connection = self.database.connect().map_err(|e| error::engine(py, &e, None))?;
        Ok(PyConnection::new(self.database.clone(), connection))
    }

    /// Starts a transaction; until `commit` or `rollback`, statements are not committed one at a time.
    fn begin(&self, py: Python<'_>) -> PyResult<()> {
        self.run_ignoring(py, "BEGIN TRANSACTION", None)
    }

    /// Commits the transaction `begin` started; without one, does nothing.
    fn commit(&self, py: Python<'_>) -> PyResult<()> {
        self.run_ignoring(py, "COMMIT", Some(ErrorKind::Transaction))
    }

    /// Rolls back the transaction `begin` started; without one, does nothing.
    fn rollback(&self, py: Python<'_>) -> PyResult<()> {
        self.run_ignoring(py, "ROLLBACK", Some(ErrorKind::Transaction))
    }

    /// Closes the connection. The database closes with its last connection. Closing twice does nothing.
    fn close(&self, py: Python<'_>) {
        let connection = lock(&self.connection).take();
        *lock(&self.result) = None;
        lock(&self.scans.registered).clear();
        py.detach(|| drop(connection));
    }

    /// The rows not fetched yet as a `pyarrow.RecordBatchReader` of batches of `rows_per_batch` rows.
    #[pyo3(signature = (rows_per_batch = ARROW_BATCH_ROWS))]
    fn fetch_record_batch<'py>(&self, py: Python<'py>, rows_per_batch: usize) -> PyResult<Bound<'py, PyAny>> {
        let (schema, batches) = self.take_arrow(py, rows_per_batch)?;
        PyRecordBatchReader::new(arrow_io::reader(schema, batches)).into_pyarrow(py)
    }

    /// The rows not fetched yet as a `pyarrow.Table`.
    #[pyo3(signature = (rows_per_batch = ARROW_BATCH_ROWS))]
    fn arrow<'py>(&self, py: Python<'py>, rows_per_batch: usize) -> PyResult<Bound<'py, PyAny>> {
        let (schema, batches) = self.take_arrow(py, rows_per_batch)?;
        PyTable::try_new(batches, schema)?.into_pyarrow(py)
    }

    /// The same as `arrow`.
    #[pyo3(signature = (rows_per_batch = ARROW_BATCH_ROWS))]
    fn fetch_arrow_table<'py>(&self, py: Python<'py>, rows_per_batch: usize) -> PyResult<Bound<'py, PyAny>> {
        self.arrow(py, rows_per_batch)
    }

    /// The rows not fetched yet as a `pandas.DataFrame` (through pyarrow).
    fn df<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.arrow(py, ARROW_BATCH_ROWS)?.call_method0("to_pandas")
    }

    /// The same as `df`.
    fn fetchdf<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.df(py)
    }

    /// The rows not fetched yet as a `polars.DataFrame`, read from the Arrow stream (no pyarrow needed).
    fn pl<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let polars = py.import("polars")?;
        let (schema, batches) = self.take_arrow(py, ARROW_BATCH_ROWS)?;
        let stream = Bound::new(py, PyRecordBatchReader::new(arrow_io::reader(schema, batches)))?;
        polars.getattr("DataFrame")?.call1((stream,))
    }

    /// The Arrow PyCapsule stream interface: any library that reads Arrow streams (pyarrow, Polars, ...) reads the
    /// rows not fetched yet from the connection itself, as in `polars.DataFrame(con.execute(...))`.
    #[pyo3(signature = (requested_schema = None))]
    fn __arrow_c_stream__<'py>(
        &self,
        py: Python<'py>,
        requested_schema: Option<Bound<'py, PyCapsule>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let (schema, batches) = self.take_arrow(py, ARROW_BATCH_ROWS)?;
        let stream = Bound::new(py, PyRecordBatchReader::new(arrow_io::reader(schema, batches)))?;
        stream.call_method1("__arrow_c_stream__", (requested_schema,))
    }

    /// Makes `name` stand for `python_object` (a pandas, Polars or pyarrow object, or anything with an Arrow
    /// PyCapsule method) in this connection's queries, where no table or view has that name. Returns the
    /// connection.
    fn register<'py>(slf: &Bound<'py, Self>, name: &str, python_object: Bound<'py, PyAny>) -> Bound<'py, Self> {
        lock(&slf.get().scans.registered).insert(name.to_lowercase(), python_object.unbind());
        slf.clone()
    }

    /// Undoes `register`. Returns the connection.
    fn unregister<'py>(slf: &Bound<'py, Self>, name: &str) -> Bound<'py, Self> {
        lock(&slf.get().scans.registered).remove(&name.to_lowercase());
        slf.clone()
    }

    fn __enter__(slf: Bound<'_, Self>) -> Bound<'_, Self> {
        slf
    }

    #[pyo3(signature = (*_args))]
    fn __exit__(&self, py: Python<'_>, _args: &Bound<'_, PyTuple>) -> bool {
        self.close(py);
        false
    }

    fn __iter__(slf: Bound<'_, Self>) -> Bound<'_, Self> {
        slf
    }

    fn __next__(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        Ok(self.fetch(py, 1)?.pop())
    }
}

/// Opens the database at `database` (`:memory:` or an empty string for one in memory) and connects to it.
/// `config` holds settings to `SET` on the connection.
#[pyfunction]
#[pyo3(signature = (database = ":memory:", read_only = false, config = None))]
fn connect(
    py: Python<'_>,
    database: &str,
    read_only: bool,
    config: Option<&Bound<'_, PyDict>>,
) -> PyResult<PyConnection> {
    let opened = py.detach(|| -> pintail::Result<(Database, pintail::Connection)> {
        let database = if database.is_empty() || database == ":memory:" {
            Database::open_in_memory()?
        } else {
            Database::open(database, read_only)?
        };
        let connection = database.connect()?;
        Ok((database, connection))
    });
    let (database, connection) = opened.map_err(|e| error::engine(py, &e, None))?;
    let connection = PyConnection::new(Arc::new(database), connection);
    if let Some(config) = config {
        for (name, value) in config.iter() {
            let name: String = name.extract()?;
            let sql = format!("SET \"{}\" = {}", name.replace('"', "\"\""), setting_literal(&value)?);
            connection.run(py, &sql, Parameters::None)?;
        }
        *lock(&connection.result) = None;
    }
    Ok(connection)
}

/// A setting's value as a SQL literal.
fn setting_literal(value: &Bound<'_, PyAny>) -> PyResult<String> {
    if value.is_instance_of::<pyo3::types::PyBool>() {
        return Ok(value.extract::<bool>()?.to_string());
    }
    if value.is_instance_of::<pyo3::types::PyInt>() || value.is_instance_of::<pyo3::types::PyFloat>() {
        return value.str()?.extract();
    }
    let text: String = value.str()?.extract()?;
    Ok(format!("'{}'", text.replace('\'', "''")))
}

#[pymodule]
mod _pintail {
    #[pymodule_export]
    use super::{PyConnection, connect};
}
