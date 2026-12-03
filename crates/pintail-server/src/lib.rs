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

pub use config::Config;

use pgwire::api::auth::sasl::SASLAuthStartupHandler;
use pgwire::api::auth::sasl::scram::{ScramAuth, gen_salted_password};
use pgwire::api::auth::{AuthSource, DefaultServerParameterProvider, LoginInfo, Password, StartupHandler};
use pgwire::api::cancel::CancelHandler;
use pgwire::api::query::{ExtendedQueryHandler, SimpleQueryHandler};
use pgwire::api::{ErrorHandler, PgWireServerHandlers};
use pgwire::error::PgWireResult;
use pgwire::messages::cancel::CancelRequest;
use pintail::{Database, InterruptHandle};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::net::TcpListener;

/// What every session of a server shares: its configuration, its open databases, and the interrupt handles that
/// cancel requests reach.
#[derive(Debug)]
pub struct Server {
    config: Config,
    databases: Mutex<HashMap<String, Arc<Database>>>,
    /// the running sessions by their `BackendKeyData` (process id and secret key)
    sessions: Mutex<HashMap<(i32, Vec<u8>), InterruptHandle>>,
}

/// The settings a client may still change once the configuration is locked: those of its own session that
/// reach neither the server's files nor its resources.
const SESSION_SETTINGS: &[&str] = &["default_order", "default_null_order", "errors_as_json"];

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Server {
    pub fn new(config: Config) -> Arc<Self> {
        Arc::new(Self {
            config,
            databases: Mutex::default(),
            sessions: Mutex::default(),
        })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Serves the clients `listener` accepts, until the task is dropped.
    pub async fn serve(self: Arc<Self>, listener: TcpListener) -> std::io::Result<()> {
        loop {
            let (socket, _) = listener.accept().await?;
            let handlers = Handlers::new(self.clone());
            tokio::spawn(async move {
                // a client that goes away is no error of the server
                let _ = pgwire::tokio::process_socket(socket, None, handlers).await;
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
        if !self.config.external_access {
            // no file or URL of the server's, and no SET that would allow one. Set by SQL, which gives the settings
            // their types: `Database::set_startup_setting` stores text, which `enable_external_access` doesn't read
            // as false.
            database
                .connect()?
                .query(&format!(
                    "SET GLOBAL enable_external_access = false; SET GLOBAL allowed_configs = [{}]; \
                     SET GLOBAL lock_configuration = true",
                    SESSION_SETTINGS.iter().map(|name| format!("'{name}'")).collect::<Vec<_>>().join(", ")
                ))?;
        }
        let database = Arc::new(database);
        databases.insert(name.to_string(), database.clone());
        Ok(database)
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
        Arc::new(SASLAuthStartupHandler::new(Arc::new(parameters)).with_scram(scram))
    }

    fn cancel_handler(&self) -> Arc<impl CancelHandler> {
        Arc::new(Cancels(self.server.clone()))
    }

    fn error_handler(&self) -> Arc<impl ErrorHandler> {
        Arc::new(pgwire::api::NoopHandler)
    }
}

struct Cancels(Arc<Server>);

#[async_trait::async_trait]
impl CancelHandler for Cancels {
    async fn on_cancel_request(&self, request: CancelRequest) {
        self.0.cancel(&(request.pid, request.secret_key.to_bytes().to_vec()));
    }
}
