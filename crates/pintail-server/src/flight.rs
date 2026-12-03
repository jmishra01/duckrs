//! Arrow Flight SQL (`[flight]`): data tools (ADBC, Polars, pyarrow, Spark) get results as Arrow record batches over
//! gRPC, converted from the engine's typed vectors ([`pintail::chunk_batch`]) with no row format in between.
//!
//! A client logs in with the handshake: HTTP Basic credentials of a `[[users]]` entry, checked against its SCRAM
//! salted password, and the database in a `database` header (or the user's only one). The handshake opens a session
//! (one connection, one of `limits.max_connections`) and answers with a bearer token, which every later call sends.
//! A session unused for `flight.session_idle_secs` is closed.
//!
//! This slice serves queries (`CommandStatementQuery`, its rows streamed by `DoGet` while the query runs) and updates
//! (`CommandStatementUpdate`). Queries take their turn under `limits.max_running_queries` as the Postgres ones do,
//! and are counted and logged the same way.

use crate::Server;
use crate::metrics::{QueryOutcome, Refusal};
use crate::session::{Who, command, log_statement};
use arrow_flight::encode::FlightDataEncoderBuilder;
use arrow_flight::error::FlightError;
use arrow_flight::flight_service_server::{FlightService, FlightServiceServer};
use arrow_flight::sql::server::{FlightSqlService, PeekableFlightDataStream};
use arrow_flight::sql::{
    CommandStatementQuery, CommandStatementUpdate, ProstMessageExt, SqlInfo, TicketStatementQuery,
};
use arrow_flight::{FlightDescriptor, FlightEndpoint, FlightInfo, HandshakeRequest, HandshakeResponse, Ticket};
use base64::Engine;
use futures::{Stream, StreamExt};
use pintail::arrow::datatypes::{Schema, SchemaRef};
use pintail::arrow::record_batch::RecordBatch;
use pintail::{ArrowStreamItem, Connection, ErrorKind, InterruptHandle, StatementReturnType};
use prost::Message;
use std::pin::Pin;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::OwnedSemaphorePermit;
use tonic::metadata::MetadataMap;
use tonic::{Request, Response, Status, Streaming};

/// The session ids of Flight sessions, as their log lines give them: apart from the Postgres ones.
const FIRST_SESSION: i32 = 1 << 28;

/// One logged-in Flight client: its connection, and what its log lines and metrics need.
pub(crate) struct FlightSession {
    who: Who,
    connection: Mutex<Connection>,
    interrupt: InterruptHandle,
    /// when a call last used the session, as milliseconds since `opened`
    last_used: AtomicU64,
    opened: Instant,
    statements: AtomicU64,
    /// one of `limits.max_connections`, held while the session is
    _slot: OwnedSemaphorePermit,
}

impl FlightSession {
    fn touch(&self) {
        let now = self.opened.elapsed().as_millis();
        self.last_used
            .store(u64::try_from(now).unwrap_or(u64::MAX), Ordering::Relaxed);
    }

    fn idle(&self) -> Duration {
        self.opened
            .elapsed()
            .saturating_sub(Duration::from_millis(self.last_used.load(Ordering::Relaxed)))
    }

    /// Interrupts the query the session runs, if one.
    pub(crate) fn interrupt(&self) {
        self.interrupt.interrupt();
    }
}

impl Drop for FlightSession {
    fn drop(&mut self) {
        tracing::info!(
            target: "pintail_server::session",
            session = self.who.session, user = %self.who.user, database = %self.who.database,
            statements = self.statements.load(Ordering::Relaxed), seconds = self.opened.elapsed().as_secs_f64(),
            "session closed"
        );
    }
}

/// The Flight SQL service of a server.
#[derive(Clone)]
pub struct Flight {
    server: Arc<Server>,
    next_session: Arc<AtomicI32>,
}

/// Serves Flight SQL on `listener` until the task is dropped: with TLS when the server has `[tls]`.
pub async fn serve(server: Arc<Server>, listener: TcpListener) -> Result<(), String> {
    let mut builder = tonic::transport::Server::builder();
    if let Some(tls) = &server.config.tls {
        let cert = std::fs::read(&tls.cert).map_err(|error| format!("{}: {error}", tls.cert.display()))?;
        let key = std::fs::read(&tls.key).map_err(|error| format!("{}: {error}", tls.key.display()))?;
        let identity = tonic::transport::Identity::from_pem(cert, key);
        builder = builder
            .tls_config(tonic::transport::ServerTlsConfig::new().identity(identity))
            .map_err(|error| format!("flight TLS: {error}"))?;
    }
    let flight = Flight {
        server,
        next_session: Arc::new(AtomicI32::new(FIRST_SESSION)),
    };
    builder
        .add_service(FlightServiceServer::new(flight))
        .serve_with_incoming(tonic::transport::server::TcpIncoming::from(listener))
        .await
        .map_err(|error| format!("flight: {error}"))
}

/// The status of an engine error: its message, and a code by its kind.
fn status(error: &pintail::Error) -> Status {
    let message = error.to_string();
    match error.kind {
        ErrorKind::Interrupt => Status::cancelled(message),
        ErrorKind::Permission => Status::permission_denied(message),
        ErrorKind::Internal | ErrorKind::Fatal => Status::internal(message),
        _ => Status::invalid_argument(message),
    }
}

/// A string of `metadata`, if it is there and is text.
fn header<'a>(metadata: &'a MetadataMap, name: &str) -> Option<&'a str> {
    metadata.get(name).and_then(|value| value.to_str().ok())
}

/// Whether `a` and `b` are equal, in time that does not depend on where they differ.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl Flight {
    /// The user of `Basic` credentials, if the password is theirs.
    fn check_login(&self, metadata: &MetadataMap) -> Result<String, Status> {
        let refused = || Status::unauthenticated("wrong user name or password");
        let credentials = header(metadata, "authorization")
            .and_then(|value| value.strip_prefix("Basic "))
            .and_then(|encoded| base64::engine::general_purpose::STANDARD.decode(encoded.trim()).ok())
            .and_then(|decoded| String::from_utf8(decoded).ok())
            .ok_or_else(|| Status::unauthenticated("log in with Basic credentials"))?;
        let (name, password) = credentials.split_once(':').ok_or_else(refused)?;
        let user = self.server.config.user(name).ok_or_else(refused)?;
        let (Some(salt), Some(stored)) = (
            crate::config::from_hex(&user.salt),
            crate::config::from_hex(&user.salted_password),
        ) else {
            return Err(refused());
        };
        let salted =
            pgwire::api::auth::sasl::scram::gen_salted_password(password, &salt, crate::config::SCRAM_ITERATIONS);
        if !same(&salted, &stored) {
            return Err(refused());
        }
        Ok(name.to_string())
    }

    /// The session of the call's bearer token. Closes the sessions idle too long first.
    fn session(&self, metadata: &MetadataMap) -> Result<Arc<FlightSession>, Status> {
        self.close_idle();
        let token = header(metadata, "authorization")
            .and_then(|value| value.strip_prefix("Bearer "))
            .ok_or_else(|| Status::unauthenticated("no session: log in with the handshake first"))?;
        let session = crate::lock(&self.server.flight_sessions)
            .get(token)
            .cloned()
            .ok_or_else(|| Status::unauthenticated("no such session, or it was closed: log in again"))?;
        session.touch();
        Ok(session)
    }

    fn close_idle(&self) {
        let idle = Duration::from_secs(
            self.server
                .config
                .flight
                .as_ref()
                .map_or(u64::MAX, |flight| flight.session_idle_secs),
        );
        // a session that runs a query has another reference, which keeps it until the query ends
        crate::lock(&self.server.flight_sessions).retain(|_, session| session.idle() < idle);
    }
}

/// Runs `work` on the session's connection on a blocking thread, once its turn under `max_running_queries` came.
async fn run<T: Send + 'static>(
    server: Arc<Server>,
    session: Arc<FlightSession>,
    work: impl FnOnce(&mut Connection) -> T + Send + 'static,
) -> Result<T, Status> {
    let permit = server
        .query_permit()
        .await
        .map_err(|error| Status::resource_exhausted(error.to_string()))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut connection = crate::lock(&session.connection);
        work(&mut connection)
    })
    .await
    .map_err(|error| Status::internal(error.to_string()))
}

/// What the blocking side of a query sends the stream of its `DoGet`.
enum Item {
    Schema(SchemaRef),
    Batch(RecordBatch),
    End(pintail::Result<()>),
}

type Stream_<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send + 'static>>;

#[tonic::async_trait]
impl FlightSqlService for Flight {
    type FlightService = Flight;

    async fn do_handshake(
        &self,
        request: Request<Streaming<HandshakeRequest>>,
    ) -> Result<Response<Stream_<HandshakeResponse>>, Status> {
        let client = request
            .remote_addr()
            .map_or_else(|| "unknown".to_string(), |address| address.to_string());
        let metadata = request.metadata();
        let name = self.check_login(metadata).inspect_err(|error| {
            tracing::warn!(target: "pintail_server::login", client = %client, reason = %error.message(), "login failed");
        })?;
        let user = self.server.config.user(&name).expect("checked");
        let database = match header(metadata, "database") {
            Some(database) => database.to_string(),
            None => match user.databases.as_slice() {
                [only] if only != "*" => only.clone(),
                _ => return Err(Status::invalid_argument("say which database in a `database` header")),
            },
        };
        if !crate::config::valid_database_name(&database) || !user.may_open(&database) {
            tracing::warn!(
                target: "pintail_server::login", client = %client, user = %name, database = %database, "login failed"
            );
            return Err(Status::permission_denied(format!(
                "user {name:?} may not open database {database:?}"
            )));
        }
        if *self.server.stopping.borrow() {
            return Err(Status::unavailable("the server is stopping"));
        }
        let Ok(slot) = self.server.connections.clone().try_acquire_owned() else {
            self.server.metrics.refused(Refusal::TooMany);
            tracing::warn!(target: "pintail_server::session", client = %client, "client refused: max_connections reached");
            return Err(Status::resource_exhausted(
                "too many sessions: limits.max_connections reached",
            ));
        };
        let permit = self
            .server
            .query_permit()
            .await
            .map_err(|error| Status::resource_exhausted(error.to_string()))?;
        let server = self.server.clone();
        let opening = database.clone();
        let connection = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            server.database(&opening)?.connect()
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))?
        .map_err(|error| status(&error))?;
        let mut token = [0u8; 32];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut token)
            .map_err(|_| Status::internal("no randomness for a session token"))?;
        let token = crate::config::to_hex(&token);
        let session = Arc::new(FlightSession {
            who: Who {
                session: self.next_session.fetch_add(1, Ordering::Relaxed),
                user: name,
                database,
                client,
            },
            interrupt: connection.interrupt_handle(),
            connection: Mutex::new(connection),
            last_used: AtomicU64::new(0),
            opened: Instant::now(),
            statements: AtomicU64::new(0),
            _slot: slot,
        });
        tracing::info!(
            target: "pintail_server::session",
            session = session.who.session, user = %session.who.user, database = %session.who.database,
            client = %session.who.client, protocol = "flight", "session opened"
        );
        crate::lock(&self.server.flight_sessions).insert(token.clone(), session);
        let answer = HandshakeResponse {
            protocol_version: 0,
            payload: token.clone().into(),
        };
        let mut response: Response<Stream_<HandshakeResponse>> =
            Response::new(Box::pin(futures::stream::iter([Ok(answer)])));
        let bearer = format!("Bearer {token}")
            .parse()
            .map_err(|_| Status::internal("a token that is no header"))?;
        response.metadata_mut().insert("authorization", bearer);
        Ok(response)
    }

    async fn get_flight_info_statement(
        &self,
        query: CommandStatementQuery,
        request: Request<FlightDescriptor>,
    ) -> Result<Response<FlightInfo>, Status> {
        let session = self.session(request.metadata())?;
        let sql = query.query;
        let schema = run(self.server.clone(), session, {
            let sql = sql.clone();
            move |connection| -> pintail::Result<Schema> {
                let statement = connection.prepare(&sql)?;
                Ok(match statement.result_columns() {
                    Some((names, types)) => pintail::arrow_schema_of(names, types),
                    None => Schema::empty(),
                })
            }
        })
        .await?
        .map_err(|error| status(&error))?;
        let ticket = TicketStatementQuery {
            statement_handle: sql.into_bytes().into(),
        };
        let ticket = Ticket {
            ticket: ticket.as_any().encode_to_vec().into(),
        };
        let info = FlightInfo::new()
            .try_with_schema(&schema)
            .map_err(|error| Status::internal(error.to_string()))?
            .with_endpoint(FlightEndpoint::new().with_ticket(ticket))
            .with_descriptor(request.into_inner())
            .with_total_records(-1)
            .with_total_bytes(-1);
        Ok(Response::new(info))
    }

    async fn do_get_statement(
        &self,
        ticket: TicketStatementQuery,
        request: Request<Ticket>,
    ) -> Result<Response<<Self as FlightService>::DoGetStream>, Status> {
        let session = self.session(request.metadata())?;
        let sql = String::from_utf8(ticket.statement_handle.to_vec())
            .map_err(|_| Status::invalid_argument("a ticket that is not this server's"))?;
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<Item>(2);
        let server = self.server.clone();
        let running = session.clone();
        // the blocking side runs until the query ends; the stream below reads what it sends
        let run = run(self.server.clone(), session, move |connection| {
            let started = Instant::now();
            running.statements.fetch_add(1, Ordering::Relaxed);
            let (mut rows, mut bytes) = (0usize, 0usize);
            let result = connection.query_arrow_stream(&sql, |item| {
                let item = match item {
                    ArrowStreamItem::Schema(schema) => Item::Schema(schema),
                    ArrowStreamItem::Batch(batch) => {
                        rows += batch.num_rows();
                        bytes += batch.get_array_memory_size();
                        Item::Batch(batch)
                    }
                };
                sender
                    .blocking_send(item)
                    .map_err(|_| pintail::Error::new(ErrorKind::Interrupt, "the client stopped reading the result"))
            });
            let kind = result.as_ref().err().map(|error| error.kind);
            server.metrics.query(QueryOutcome::of(kind), Some(started.elapsed()));
            server.metrics.sent(rows, bytes);
            log_statement(&running.who, &command(&sql), started, rows as u64, kind);
            let _ = sender.blocking_send(Item::End(result));
        });
        tokio::spawn(async move {
            if let Err(error) = run.await {
                tracing::warn!(target: "pintail_server::statement", %error, "flight query not run");
            }
        });
        let schema = match receiver.recv().await {
            Some(Item::Schema(schema)) => schema,
            Some(Item::End(Err(error))) => return Err(status(&error)),
            Some(Item::End(Ok(()))) => Arc::new(Schema::empty()),
            Some(Item::Batch(_)) => return Err(Status::internal("rows came before their schema")),
            None => return Err(Status::resource_exhausted("the query did not get its turn")),
        };
        let batches = futures::stream::unfold(receiver, |mut receiver| async move {
            match receiver.recv().await? {
                Item::Batch(batch) => Some((Ok(batch), receiver)),
                Item::End(Err(error)) => Some((Err(FlightError::Tonic(Box::new(status(&error)))), receiver)),
                Item::End(Ok(())) | Item::Schema(_) => None,
            }
        });
        let stream = FlightDataEncoderBuilder::new()
            .with_schema(schema)
            .build(batches)
            .map(|item| item.map_err(Status::from));
        Ok(Response::new(Box::pin(stream)))
    }

    async fn do_put_statement_update(
        &self,
        update: CommandStatementUpdate,
        request: Request<PeekableFlightDataStream>,
    ) -> Result<i64, Status> {
        let session = self.session(request.metadata())?;
        let server = self.server.clone();
        let running = session.clone();
        let sql = update.query;
        let result = run(self.server.clone(), session, move |connection| {
            let started = Instant::now();
            running.statements.fetch_add(1, Ordering::Relaxed);
            let properties = connection.statement_properties(&sql);
            let result = connection.query(&sql).map(|result| {
                let changes = properties.is_some_and(|p| p.return_type == StatementReturnType::ChangedRows);
                if changes && result.row_count() > 0 {
                    result.value(0, 0).as_i128().map_or(0, |n| n as i64)
                } else {
                    0
                }
            });
            let kind = result.as_ref().err().map(|error| error.kind);
            server.metrics.query(QueryOutcome::of(kind), Some(started.elapsed()));
            let rows = result.as_ref().map_or(0, |n| *n as u64);
            log_statement(&running.who, &command(&sql), started, rows, kind);
            result
        })
        .await?;
        result.map_err(|error| status(&error))
    }

    async fn register_sql_info(&self, _id: i32, _result: &SqlInfo) {}
}
