//! PintailDB as a network service: Postgres clients (`psql`, drivers, BI tools) connect over the Postgres wire
//! protocol and run SQL on the databases of one server process.
//!
//! The network side is async (tokio, pgwire); the engine is not. Each client session owns one
//! [`pintail::Connection`], used only on blocking threads. A SELECT's rows stream to the client while the query runs
//! ([`pintail::Connection::query_stream`]), so a large result is never all in memory, and a Postgres cancel request
//! interrupts the query through the connection's [`pintail::InterruptHandle`]. See `docs/PINTAIL_SERVER_DESIGN.md`.

pub mod config;
mod encode;
mod session;
mod tls;

pub use config::Config;

use futures::Sink;
use pgwire::api::ClientInfo;
use pgwire::api::auth::sasl::SASLAuthStartupHandler;
use pgwire::api::auth::sasl::scram::{ScramAuth, gen_salted_password};
use pgwire::api::auth::{AuthSource, DefaultServerParameterProvider, LoginInfo, Password, StartupHandler};
use pgwire::api::cancel::CancelHandler;
use pgwire::api::query::{ExtendedQueryHandler, SimpleQueryHandler};
use pgwire::api::{ErrorHandler, PgWireServerHandlers};
use pgwire::error::{PgWireError, PgWireResult};
use pgwire::messages::cancel::CancelRequest;
use pgwire::messages::{PgWireBackendMessage, PgWireFrontendMessage};
use pintail::{Database, InterruptHandle};
use std::collections::HashMap;
use std::fmt::Debug;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_rustls::TlsAcceptor;

/// What every session of a server shares: its configuration, its open databases, the interrupt handles that
/// cancel requests reach, and the limits on sessions and running queries.
pub struct Server {
    config: Config,
    /// the TLS of `config.tls`, and its certificates as PEM for SCRAM channel binding
    tls: Option<(TlsAcceptor, Vec<u8>)>,
    databases: Mutex<HashMap<String, Arc<Database>>>,
    /// the running sessions by their `BackendKeyData` (process id and secret key)
    sessions: Mutex<HashMap<(i32, Vec<u8>), InterruptHandle>>,
    /// a permit per client session (`limits.max_connections`)
    connections: Arc<Semaphore>,
    /// a permit per running query (`limits.max_running_queries`)
    queries: Arc<Semaphore>,
}

impl Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server")
            .field("config", &self.config)
            .field("tls", &self.tls.is_some())
            .finish_non_exhaustive()
    }
}

/// The settings a client may still change once the configuration is locked: those of its own session that
/// reach neither the server's files nor its resources.
const SESSION_SETTINGS: &[&str] = &["default_order", "default_null_order", "errors_as_json"];

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Server {
    /// A server of `config`; fails when its TLS certificate or key can't be read.
    pub fn new(config: Config) -> Result<Arc<Self>, String> {
        let tls = config.tls.as_ref().map(tls::acceptor).transpose()?;
        Ok(Arc::new(Self {
            tls,
            databases: Mutex::default(),
            sessions: Mutex::default(),
            connections: Arc::new(Semaphore::new(config.limits.max_connections)),
            queries: Arc::new(Semaphore::new(config.limits.max_running_queries)),
            config,
        }))
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Serves the clients `listener` accepts, until the task is dropped.
    pub async fn serve(self: Arc<Self>, listener: TcpListener) -> std::io::Result<()> {
        loop {
            let (socket, _) = listener.accept().await?;
            let handlers = Handlers::new(self.clone());
            let tls = self.tls.as_ref().map(|(acceptor, _)| acceptor.clone());
            tokio::spawn(async move {
                // a client that goes away is no error of the server
                let _ = pgwire::tokio::process_socket(socket, tls, handlers).await;
            });
        }
    }

    /// The database named `name`, opened once and shared by every session that uses it. Blocking: opening a file
    /// reads it.
    fn database(&self, name: &str) -> pintail::Result<Arc<Database>> {
        let mut databases = lock(&self.databases);
        if let Some(database) = databases.get(name) {
            return Ok(database.clone());
        }
        let database = match &self.config.data_dir {
            Some(dir) => Database::open(dir.join(format!("{name}.db")), false)?,
            None => Database::open_in_memory()?,
        };
        // Set by SQL, which gives the settings their types: `Database::set_startup_setting` stores text, which
        // `enable_external_access` doesn't read as false.
        let mut settings = Vec::new();
        let limits = &self.config.limits;
        if limits.statement_timeout_ms > 0 {
            settings.push(format!(
                "SET GLOBAL max_execution_time = {}",
                limits.statement_timeout_ms
            ));
        }
        if let Some(memory) = &limits.memory_limit {
            // `Config::check` let only letters, digits, dots and spaces into it
            settings.push(format!("SET GLOBAL memory_limit = '{memory}'"));
        }
        if let Some(threads) = limits.threads {
            settings.push(format!("SET GLOBAL threads = {threads}"));
        }
        if !self.config.external_access {
            // no file or URL of the server's, and no SET that would allow one or lift a limit
            settings.push("SET GLOBAL enable_external_access = false".into());
            settings.push(format!(
                "SET GLOBAL allowed_configs = [{}]",
                SESSION_SETTINGS
                    .iter()
                    .map(|name| format!("'{name}'"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            settings.push("SET GLOBAL lock_configuration = true".into());
        }
        if !settings.is_empty() {
            database.connect()?.query(&settings.join("; "))?;
        }
        let database = Arc::new(database);
        databases.insert(name.to_string(), database.clone());
        Ok(database)
    }

    /// Waits for a query's turn, at most `limits.queue_timeout_ms`; the permit lets it run until it is dropped.
    async fn query_permit(&self) -> PgWireResult<OwnedSemaphorePermit> {
        let wait = Duration::from_millis(self.config.limits.queue_timeout_ms);
        match tokio::time::timeout(wait, self.queries.clone().acquire_owned()).await {
            Ok(Ok(permit)) => Ok(permit),
            _ => Err(encode::query_error(
                "53000",
                format!(
                    "too many queries are running: waited {} ms for one to end (limits.max_running_queries = {})",
                    wait.as_millis(),
                    self.config.limits.max_running_queries
                ),
            )),
        }
    }

    fn register_session(&self, key: (i32, Vec<u8>), interrupt: InterruptHandle) {
        lock(&self.sessions).insert(key, interrupt);
    }

    fn unregister_session(&self, key: &(i32, Vec<u8>)) {
        lock(&self.sessions).remove(key);
    }

    /// A Postgres `CancelRequest`: interrupts the query of the session with that key, if there is one.
    fn cancel(&self, key: &(i32, Vec<u8>)) {
        if let Some(interrupt) = lock(&self.sessions).get(key) {
            interrupt.interrupt();
        }
    }
}

/// The salt and SCRAM-SHA-256 salted password of `password`, as a `[[users]]` entry of the configuration holds them.
pub fn hash_password(password: &str) -> (Vec<u8>, Vec<u8>) {
    let mut salt = vec![0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut salt).expect("the system has randomness");
    let salted = gen_salted_password(password, &salt, config::SCRAM_ITERATIONS);
    (salt, salted)
}

/// The users of the configuration, for SCRAM: a user may log in only to a database it is allowed to open.
#[derive(Debug)]
struct Users(Arc<Server>);

#[async_trait::async_trait]
impl AuthSource for Users {
    async fn get_password(&self, login: &LoginInfo) -> PgWireResult<Password> {
        let name = login.user().unwrap_or_default();
        let fail = || encode::server_error("28P01", format!("password authentication failed for user \"{name}\""));
        let user = self.0.config.user(name).ok_or_else(fail)?;
        let database = login.database().unwrap_or(name);
        if !config::valid_database_name(database) {
            return Err(encode::server_error(
                "3D000",
                format!("database \"{database}\" is not a valid name"),
            ));
        }
        if !user.may_open(database) {
            return Err(encode::server_error(
                "42501",
                format!("permission denied for database \"{database}\""),
            ));
        }
        let salt = config::from_hex(&user.salt).ok_or_else(fail)?;
        let salted = config::from_hex(&user.salted_password).ok_or_else(fail)?;
        Ok(Password::new(Some(salt), salted))
    }
}

/// The handlers of one client socket: pgwire asks for them per connection, so each socket gets its own session.
struct Handlers {
    server: Arc<Server>,
    session: Arc<session::Session>,
}

impl Handlers {
    fn new(server: Arc<Server>) -> Self {
        Self {
            session: session::with_parser(session::Session::new(server.clone())),
            server,
        }
    }
}

impl PgWireServerHandlers for Handlers {
    fn simple_query_handler(&self) -> Arc<impl SimpleQueryHandler> {
        self.session.clone()
    }

    fn extended_query_handler(&self) -> Arc<impl ExtendedQueryHandler> {
        self.session.clone()
    }

    fn startup_handler(&self) -> Arc<impl StartupHandler> {
        let mut parameters = DefaultServerParameterProvider::default();
        // clients parse this as a Postgres version; what PintailDB is goes after it
        parameters.server_version = format!("16.0 (PintailDB {})", env!("CARGO_PKG_VERSION"));
        parameters.scram_iterations = config::SCRAM_ITERATIONS;
        let mut scram = ScramAuth::new(Arc::new(Users(self.server.clone())));
        scram.set_iterations(config::SCRAM_ITERATIONS);
        if let Some((_, certificates)) = &self.server.tls {
            // SCRAM-SHA-256-PLUS: the password exchange is bound to this TLS session. The certificate was read
            // once already, so this can't fail on it; without binding, plain SCRAM still works.
            let _ = scram.configure_certificate(certificates);
        }
        Arc::new(Startup {
            server: self.server.clone(),
            session: self.session.clone(),
            sasl: SASLAuthStartupHandler::new(Arc::new(parameters)).with_scram(scram),
        })
    }

    fn cancel_handler(&self) -> Arc<impl CancelHandler> {
        Arc::new(Cancels(self.server.clone()))
    }

    fn error_handler(&self) -> Arc<impl ErrorHandler> {
        Arc::new(pgwire::api::NoopHandler)
    }
}

/// Login: refuses a client without TLS unless `plaintext` allows one, and one past `limits.max_connections`, then
/// SCRAM.
struct Startup {
    server: Arc<Server>,
    session: Arc<session::Session>,
    sasl: SASLAuthStartupHandler<DefaultServerParameterProvider>,
}

#[async_trait::async_trait]
impl StartupHandler for Startup {
    async fn on_startup<C>(&self, client: &mut C, message: PgWireFrontendMessage) -> PgWireResult<()>
    where
        C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        if let PgWireFrontendMessage::Startup(_) = &message {
            if !client.is_secure() && !self.server.config.plaintext {
                return Err(encode::server_error(
                    "28000",
                    "this server takes only connections with TLS (sslmode=require)",
                ));
            }
            let permit = self
                .server
                .connections
                .clone()
                .try_acquire_owned()
                .map_err(|_| encode::server_error("53300", "sorry, too many clients already"))?;
            self.session.hold_connection(permit);
        }
        self.sasl.on_startup(client, message).await
    }
}

struct Cancels(Arc<Server>);

#[async_trait::async_trait]
impl CancelHandler for Cancels {
    async fn on_cancel_request(&self, request: CancelRequest) {
        self.0.cancel(&(request.pid, request.secret_key.to_bytes().to_vec()));
    }
}
