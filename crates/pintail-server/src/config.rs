//! The server's configuration: where it listens, where the databases live, and who may log in to which.

use serde::Deserialize;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

/// SCRAM-SHA-256 iterations of a stored password (PostgreSQL's default).
pub const SCRAM_ITERATIONS: usize = 4096;

/// What `pintail-server.toml` holds.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Address to listen on, as `host:port`.
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
    /// Directory of the database files: database `sales` is `<data_dir>/sales.db`. Without one, each database is in
    /// memory and gone when the server stops.
    #[serde(default)]
    pub data_dir: Option<PathBuf>,
    /// Whether SQL may read and write files and URLs on the server (`enable_external_access`). Off by default: a
    /// client must not reach the server's files.
    #[serde(default)]
    pub external_access: bool,
    /// The certificate and key clients get TLS with. A server without one must say `plaintext = true`.
    #[serde(default)]
    pub tls: Option<Tls>,
    /// Whether clients may connect without TLS: for local use, where the network is the machine. Off by default.
    #[serde(default)]
    pub plaintext: bool,
    /// What one client, and all of them, may use of the server.
    #[serde(default)]
    pub limits: Limits,
    /// How long a stopping server waits for its sessions to end on their own, in milliseconds, before it interrupts
    /// their queries and closes them. Under the 10 s a container gets to stop by default.
    #[serde(default = "default_shutdown_grace_ms")]
    pub shutdown_grace_ms: u64,
    /// The HTTP listener of health checks and metrics; none without the section.
    #[serde(default)]
    pub http: Option<Http>,
    /// What the server logs, and how.
    #[serde(default)]
    pub log: Log,
    /// The Arrow Flight SQL listener; none without the section.
    #[serde(default)]
    pub flight: Option<Flight>,
    /// Backups of the database files on a schedule; none without the section.
    #[serde(default)]
    pub backup: Option<Backup>,
    /// The audit log of logins, sessions and statements; none without the section.
    #[serde(default)]
    pub audit: Option<Audit>,
    /// Token logins with JWTs of an OpenID Connect provider; none without the section.
    #[serde(default)]
    pub oidc: Option<Oidc>,
    /// Quotas of a database (a tenant), by its name: `[tenants.sales]`. What one leaves out is `[limits]`'s.
    #[serde(default)]
    pub tenants: std::collections::BTreeMap<String, Tenant>,
    /// Who may log in.
    #[serde(default)]
    pub users: Vec<User>,
}

fn default_shutdown_grace_ms() -> u64 {
    5_000
}

fn default_listen() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 5433))
}

/// The server's TLS certificate chain and private key, as PEM files.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tls {
    pub cert: PathBuf,
    pub key: PathBuf,
}

/// The `[http]` section: where `/healthz`, `/readyz` and `/metrics` are served. They need no login, so the address
/// is best one only the operators' network reaches.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Http {
    #[serde(default = "default_http_listen")]
    pub listen: SocketAddr,
}

fn default_http_listen() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 9187))
}

/// The `[flight]` section: where Arrow Flight SQL clients connect, with the TLS of `[tls]` when there is one, and how
/// long a session may go unused before it is closed.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Flight {
    #[serde(default = "default_flight_listen")]
    pub listen: SocketAddr,
    #[serde(default = "default_session_idle_secs")]
    pub session_idle_secs: u64,
    /// The largest message a client may send, in MiB: gRPC's usual 4 MiB is less than a batch Arrow C++'s Flight
    /// client sends as one message (C++'s Flight server takes any size).
    #[serde(default = "default_max_message_mb")]
    pub max_message_mb: usize,
    /// How query results are compressed, buffer by buffer, as Arrow IPC compresses them.
    #[serde(default)]
    pub compression: Compression,
}

/// The compression of the Arrow IPC buffers of query results: what a client must be able to read. Every Arrow
/// implementation that reads IPC compression reads both codecs (pyarrow, Arrow C++'s ADBC driver, arrow-rs with
/// `ipc_compression`); a client that reads none needs `none`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Compression {
    /// uncompressed: fastest on a local network, and what every client reads
    #[default]
    None,
    /// LZ4 frames: cheap to compress, about half the bytes of typical results
    Lz4,
    /// Zstandard: fewer bytes than LZ4 for more CPU, for slow links
    Zstd,
}

fn default_flight_listen() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 31337))
}

fn default_session_idle_secs() -> u64 {
    600
}

fn default_max_message_mb() -> usize {
    256
}

/// The `[backup]` section: every `interval_minutes`, each database file changed since its last backup is copied,
/// consistently, to `<dir>/<name>/<name>-<UTC time>.db`, and the newest `keep` of them are kept.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Backup {
    pub dir: PathBuf,
    #[serde(default = "default_backup_interval")]
    pub interval_minutes: u64,
    #[serde(default = "default_backup_keep")]
    pub keep: usize,
}

fn default_backup_interval() -> u64 {
    60
}

fn default_backup_keep() -> usize {
    24
}

/// The `[audit]` section: a file of JSON lines, one per login (or client refused), session closed and statement,
/// with the statement's SQL text. Apart from `[log]`, which never has the text.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Audit {
    /// the file, created readable by its owner only if it is not there, and appended to
    pub path: PathBuf,
    #[serde(default)]
    pub statements: AuditStatements,
}

/// Which statements the audit log has.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuditStatements {
    /// every statement
    #[default]
    All,
    /// all but those that only read (`SELECT`, `SHOW`, `EXPLAIN`, ...)
    Changes,
    /// none: logins and sessions only
    None,
}

/// The `[log]` section. The server logs to standard error: its start and stop, sessions, refused clients and failed
/// logins, and one line per statement with its session, user, database, command, rows, duration and outcome. Never
/// the SQL text or its parameter values, which can hold personal data.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Log {
    pub format: LogFormat,
    pub level: LogLevel,
}

/// How a log line looks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    /// one line of text per event, for people
    #[default]
    Text,
    /// one JSON object per line, for log collectors
    Json,
}

/// The least severe events logged: `info` has the statements, `warn` only refusals and failures.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Error,
    Warn,
    #[default]
    Info,
    Debug,
}

/// The `[oidc]` section: a client may log in with a JWT that `issuer` signed for `audience`, checked with the
/// provider's public keys, from `jwks_uri` or the file `jwks_path`. Its `user_claim` names one of `[[users]]`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Oidc {
    /// the `iss` a token must have, exactly
    pub issuer: String,
    /// an `aud` a token must have
    pub audience: String,
    /// the provider's JWKS document as a file: this or `jwks_uri`
    #[serde(default)]
    pub jwks_path: Option<PathBuf>,
    /// the provider's JWKS document (its discovery document's `jwks_uri`), an `https://` URL fetched every
    /// `jwks_refresh_secs`: this or `jwks_path`
    #[serde(default)]
    pub jwks_uri: Option<String>,
    /// the CA certificates (PEM) `jwks_uri`'s server is checked with, in place of the Mozilla roots
    #[serde(default)]
    pub jwks_ca_path: Option<PathBuf>,
    /// how often the keys of `jwks_uri` are fetched again, in seconds
    #[serde(default = "default_jwks_refresh")]
    pub jwks_refresh_secs: u64,
    /// the claim that names the user (`sub` by default; `email` or `preferred_username` are common)
    #[serde(default = "default_user_claim")]
    pub user_claim: String,
    /// how far past `exp` (or before `nbf`) a token is still taken, in seconds, for clocks apart
    #[serde(default = "default_leeway")]
    pub leeway_secs: u64,
    /// the claim that lists the databases a token's user may open, for users that are not in `[[users]]`: a JSON
    /// array of names, or one string of names apart by spaces or commas. Without it, a token's user must be one of
    /// `[[users]]`; a user that is keeps its `databases`, whatever its token says.
    #[serde(default)]
    pub databases_claim: Option<String>,
    /// How a Postgres client logs in with a token: as its password (the default; any client), or with SASL
    /// `OAUTHBEARER` (libpq 18's `oauth_issuer` and `oauth_client_id`, which run the provider's device flow).
    #[serde(default)]
    pub postgres_auth: PostgresAuth,
    /// The scopes an `OAUTHBEARER` client asks the provider for, apart by spaces.
    #[serde(default = "default_scope")]
    pub scope: String,
}

/// How a Postgres client of a user without a password logs in with a token (`[oidc] postgres_auth`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PostgresAuth {
    /// the token is sent as the password, in cleartext password authentication (inside TLS)
    #[default]
    Password,
    /// SASL `OAUTHBEARER` (RFC 7628), as PostgreSQL 18's `oauth` method: the server tells the client its issuer,
    /// and the client gets a token there
    Oauthbearer,
}

fn default_scope() -> String {
    "openid".into()
}

fn default_user_claim() -> String {
    "sub".into()
}

fn default_leeway() -> u64 {
    60
}

fn default_jwks_refresh() -> u64 {
    300
}

/// The quotas of one database, its tenant (`[tenants.<database>]`), each in place of `[limits]`'s for it. The
/// server-wide `max_connections` and `max_running_queries` still hold too: a tenant's are at most a share of them.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tenant {
    /// Sessions of the database at once; a client past them is refused (`53300`).
    pub max_connections: Option<usize>,
    /// Queries of the database running at once; one past them waits its turn, as for `[limits]`.
    pub max_running_queries: Option<usize>,
    /// How long one of its statements may run, in milliseconds; 0 is no limit.
    pub statement_timeout_ms: Option<u64>,
    /// The memory its queries may hold (`memory_limit`).
    pub memory_limit: Option<String>,
    /// The threads one of its queries runs on.
    pub threads: Option<usize>,
    /// The space its file may use (`"10GB"`): past it, statements that could grow it are refused (`53100`).
    pub max_database_size: Option<String>,
}

/// The limits of the `[limits]` section.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    /// Client sessions at once; a client past them is refused (`53300`).
    pub max_connections: usize,
    /// Queries running at once over all sessions; one past them waits for a running one to end.
    pub max_running_queries: usize,
    /// How long a query waits for its turn, in milliseconds, before it fails (`53000`).
    pub queue_timeout_ms: u64,
    /// How long a statement may run, in milliseconds (`max_execution_time`); 0 is no limit.
    pub statement_timeout_ms: u64,
    /// The memory the queries of one database may hold before they spill (`memory_limit`, as `"4GB"`); by default
    /// what PintailDB takes, most of the machine's.
    pub memory_limit: Option<String>,
    /// The threads one query of a database runs on (`threads`); by default all the machine has.
    pub threads: Option<usize>,
    /// Failed logins from one client address, over both protocols, within `failed_login_window_secs`, past which
    /// its logins are refused until the oldest leaves the window; 0 is no limit.
    pub max_failed_logins: u32,
    /// The window of `max_failed_logins`, in seconds.
    pub failed_login_window_secs: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_connections: 100,
            max_running_queries: std::thread::available_parallelism().map_or(4, usize::from),
            queue_timeout_ms: 30_000,
            statement_timeout_ms: 0,
            memory_limit: None,
            threads: None,
            max_failed_logins: 20,
            failed_login_window_secs: 60,
        }
    }
}

/// A user, with the SCRAM-SHA-256 salted password `pintail-server hash-password` prints. The server never sees the
/// password itself.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct User {
    pub name: String,
    /// The salt, in hex. Left out, with `salted_password`, for a user who logs in with a token only (`[oidc]`).
    #[serde(default)]
    pub salt: String,
    /// `SaltedPassword` of RFC 5802 (PBKDF2-HMAC-SHA-256 over the password and salt), in hex.
    #[serde(default)]
    pub salted_password: String,
    /// The databases the user may open; `"*"` is all of them.
    pub databases: Vec<String>,
}

impl User {
    /// Whether the user may log in with a password: a user without one logs in with a token only.
    pub fn has_password(&self) -> bool {
        !self.salted_password.is_empty()
    }

    pub fn may_open(&self, database: &str) -> bool {
        self.databases
            .iter()
            .any(|allowed| allowed == "*" || allowed == database)
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
        let config: Config = toml::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
        config.check()?;
        Ok(config)
    }

    /// Checks what parsing can't: that clients get TLS unless plain connections are asked for, that the limits allow
    /// a query, and that user names are unique and their keys are hex.
    pub fn check(&self) -> Result<(), String> {
        if self.tls.is_none() && !self.plaintext {
            return Err("no [tls] certificate: give one, or set plaintext = true for connections without TLS".into());
        }
        if self.limits.max_connections == 0 || self.limits.max_running_queries == 0 {
            return Err("limits.max_connections and limits.max_running_queries must be at least 1".into());
        }
        if self.flight.as_ref().is_some_and(|flight| flight.max_message_mb == 0) {
            return Err("flight.max_message_mb must be at least 1".into());
        }
        if self.limits.threads == Some(0) {
            return Err("limits.threads must be at least 1".into());
        }
        if let Some(limit) = &self.limits.memory_limit
            && !is_size(limit)
        {
            return Err(format!("limits.memory_limit {limit:?} is not a size such as \"4GB\""));
        }
        if let Some(oidc) = &self.oidc {
            match (&oidc.jwks_path, &oidc.jwks_uri) {
                (Some(_), None) if oidc.jwks_ca_path.is_some() => {
                    return Err("oidc.jwks_ca_path is for jwks_uri".into());
                }
                (None, Some(uri)) if !uri.starts_with("https://") => {
                    return Err(format!("oidc.jwks_uri {uri:?} is not an https:// URL"));
                }
                (None, Some(_)) if oidc.jwks_refresh_secs == 0 => {
                    return Err("oidc.jwks_refresh_secs must be at least 1".into());
                }
                (Some(_), None) | (None, Some(_)) => {}
                _ => return Err("[oidc] takes one of jwks_path and jwks_uri".into()),
            }
        }
        for (name, tenant) in &self.tenants {
            if !valid_database_name(name) {
                return Err(format!("[tenants.{name}]: {name:?} is not a database name"));
            }
            if tenant.max_connections == Some(0) || tenant.max_running_queries == Some(0) || tenant.threads == Some(0) {
                return Err(format!(
                    "tenants.{name}: max_connections, max_running_queries and threads must be at least 1"
                ));
            }
            if let Some(limit) = &tenant.memory_limit
                && !is_size(limit)
            {
                return Err(format!(
                    "tenants.{name}.memory_limit {limit:?} is not a size such as \"4GB\""
                ));
            }
            if let Some(size) = &tenant.max_database_size {
                if crate::quota::parse_size(size).is_none() {
                    return Err(format!(
                        "tenants.{name}.max_database_size {size:?} is not a size such as \"10GB\""
                    ));
                }
                if self.data_dir.is_none() {
                    return Err(format!(
                        "tenants.{name}.max_database_size needs data_dir: databases in memory have no file"
                    ));
                }
            }
        }
        if let Some(backup) = &self.backup {
            let Some(data_dir) = &self.data_dir else {
                return Err("[backup] needs data_dir: databases in memory have no file to back up".into());
            };
            if backup.interval_minutes == 0 || backup.keep == 0 {
                return Err("backup.interval_minutes and backup.keep must be at least 1".into());
            }
            // a backup inside data_dir could be opened as a database of its own
            if backup.dir.starts_with(data_dir) || data_dir.starts_with(&backup.dir) {
                return Err("backup.dir must be outside data_dir, and data_dir outside it".into());
            }
        }
        for (index, user) in self.users.iter().enumerate() {
            if self.users[..index].iter().any(|other| other.name == user.name) {
                return Err(format!("user {:?} is listed twice", user.name));
            }
            for (field, value) in [("salt", &user.salt), ("salted_password", &user.salted_password)] {
                if from_hex(value).is_none() {
                    return Err(format!("user {:?}: {field} is not hex", user.name));
                }
            }
            if user.salt.is_empty() != user.salted_password.is_empty() {
                return Err(format!(
                    "user {:?}: give both salt and salted_password, or neither",
                    user.name
                ));
            }
            if !user.has_password() && self.oidc.is_none() {
                return Err(format!(
                    "user {:?} has no password, and without [oidc] no token logs it in",
                    user.name
                ));
            }
        }
        Ok(())
    }

    pub fn user(&self, name: &str) -> Option<&User> {
        self.users.iter().find(|user| user.name == name)
    }
}

/// Whether `limit` looks like a size (`"4GB"`, `"1.5 GiB"`): it is put in a `SET`, so it holds only letters, digits,
/// dots and spaces.
fn is_size(limit: &str) -> bool {
    !limit.is_empty() && limit.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == ' ')
}

/// Whether `name` can be a database name: it becomes a file name, so it can't hold a path.
pub fn valid_database_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && !name.starts_with('-')
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn database_names_hold_no_paths() {
        for name in ["sales", "a_b-1", "X"] {
            assert!(valid_database_name(name), "{name}");
        }
        for name in ["", "../etc", "a/b", "a.db", "-x", "a b", &"x".repeat(64)] {
            assert!(!valid_database_name(name), "{name}");
        }
    }

    #[test]
    fn hex_round_trips() {
        assert_eq!(from_hex(&to_hex(&[0, 1, 254, 255])), Some(vec![0, 1, 254, 255]));
        assert_eq!(from_hex("abc"), None);
        assert_eq!(from_hex("zz"), None);
    }

    #[test]
    fn config_parses_and_rejects_duplicates() {
        let text = r#"
            listen = "0.0.0.0:6000"
            plaintext = true
            [[users]]
            name = "alice"
            salt = "00ff"
            salted_password = "abcd"
            databases = ["sales"]
        "#;
        let config: Config = toml::from_str(text).unwrap();
        config.check().unwrap();
        assert_eq!(config.listen.port(), 6000);
        assert!(config.user("alice").unwrap().may_open("sales"));
        assert!(!config.user("alice").unwrap().may_open("hr"));
        assert!(!config.external_access);
        assert_eq!(config.limits.max_connections, 100);
        assert!(config.http.is_none());
        let config: Config = toml::from_str("plaintext = true\n[http]").unwrap();
        assert_eq!(config.http.unwrap().listen.port(), 9187);
        assert_eq!(config.limits.statement_timeout_ms, 0);
        let twice =
            format!("{text}\n[[users]]\nname = \"alice\"\nsalt = \"00\"\nsalted_password = \"00\"\ndatabases = []");
        let config: Config = toml::from_str(&twice).unwrap();
        assert!(config.check().is_err());
    }

    #[test]
    fn a_server_needs_tls_unless_plaintext_is_asked_for() {
        let config: Config = toml::from_str("").unwrap();
        assert!(config.check().unwrap_err().contains("plaintext"));
        let config: Config = toml::from_str("[tls]\ncert = \"a.crt\"\nkey = \"a.key\"").unwrap();
        config.check().unwrap();
        assert!(!config.plaintext);
    }

    #[test]
    fn the_example_configurations_parse() {
        for example in [
            include_str!("../pintail-server.example.toml"),
            include_str!("../docker/pintail-server.toml"),
        ] {
            let config: Config = toml::from_str(example).unwrap();
            // the placeholders of `[[users]]` are no hex; everything else passes
            assert!(config.check().unwrap_err().contains("is not hex"));
            assert!(config.tls.is_some() && config.http.is_some());
        }
    }

    #[test]
    fn a_user_without_a_password_needs_oidc() {
        let user = "[[users]]\nname = \"carol\"\ndatabases = [\"sales\"]";
        let config: Config = toml::from_str(&format!("plaintext = true\n{user}")).unwrap();
        assert!(config.check().unwrap_err().contains("no password"));
        let oidc = "[oidc]\nissuer = \"https://id.example\"\naudience = \"pintail\"\njwks_path = \"jwks.json\"";
        let config: Config = toml::from_str(&format!("plaintext = true\n{oidc}\n{user}")).unwrap();
        config.check().unwrap();
        let oidc = config.oidc.unwrap();
        assert_eq!((oidc.user_claim.as_str(), oidc.leeway_secs), ("sub", 60));
        assert!(!config.users[0].has_password());
        let half = "plaintext = true\n[[users]]\nname = \"x\"\nsalt = \"00\"\ndatabases = []";
        assert!(
            toml::from_str::<Config>(half)
                .unwrap()
                .check()
                .unwrap_err()
                .contains("or neither")
        );
    }

    #[test]
    fn oidc_takes_one_source_of_keys() {
        let base = "plaintext = true\n[oidc]\nissuer = \"i\"\naudience = \"a\"\n";
        let check = |rest: &str| toml::from_str::<Config>(&format!("{base}{rest}")).unwrap().check();
        check("jwks_path = \"k.json\"").unwrap();
        check("jwks_uri = \"https://id.example/keys\"\njwks_ca_path = \"ca.crt\"").unwrap();
        for (rest, wrong) in [
            ("", "one of jwks_path and jwks_uri"),
            (
                "jwks_path = \"k\"\njwks_uri = \"https://x/k\"",
                "one of jwks_path and jwks_uri",
            ),
            ("jwks_uri = \"http://id.example/keys\"", "not an https://"),
            ("jwks_path = \"k\"\njwks_ca_path = \"ca.crt\"", "is for jwks_uri"),
            ("jwks_uri = \"https://x/k\"\njwks_refresh_secs = 0", "at least 1"),
        ] {
            assert!(check(rest).unwrap_err().contains(wrong), "{rest}");
        }
    }

    #[test]
    fn tenants_parse_and_are_checked() {
        let text = "plaintext = true\n[tenants.sales]\nmax_connections = 5\nmemory_limit = \"1GB\"\nthreads = 2";
        let config: Config = toml::from_str(text).unwrap();
        config.check().unwrap();
        let sales = &config.tenants["sales"];
        assert_eq!(
            (sales.max_connections, sales.max_running_queries, sales.threads),
            (Some(5), None, Some(2))
        );
        for (text, wrong) in [
            ("[tenants.\"../x\"]\nthreads = 1", "not a database name"),
            ("[tenants.sales]\nmax_running_queries = 0", "at least 1"),
            ("[tenants.sales]\nmemory_limit = \"1GB'; SET x = 1; --\"", "not a size"),
        ] {
            let config: Config = toml::from_str(&format!("plaintext = true\n{text}")).unwrap();
            assert!(config.check().unwrap_err().contains(wrong), "{text}");
        }
        assert!(toml::from_str::<Config>("[tenants.sales]\nmax_sessions = 1").is_err());
    }

    #[test]
    fn the_audit_section_parses() {
        let config: Config = toml::from_str("plaintext = true\n[audit]\npath = \"a.jsonl\"").unwrap();
        let audit = config.audit.unwrap();
        assert_eq!(
            (audit.path, audit.statements),
            (PathBuf::from("a.jsonl"), AuditStatements::All)
        );
        for (text, statements) in [("changes", AuditStatements::Changes), ("none", AuditStatements::None)] {
            let toml = format!("[audit]\npath = \"a\"\nstatements = \"{text}\"");
            assert_eq!(
                toml::from_str::<Config>(&toml).unwrap().audit.unwrap().statements,
                statements
            );
        }
        assert!(toml::from_str::<Config>("[audit]\npath = \"a\"\nstatements = \"reads\"").is_err());
        assert!(
            toml::from_str::<Config>("[audit]\nstatements = \"all\"").is_err(),
            "path is needed"
        );
    }

    #[test]
    fn limits_parse_and_are_checked() {
        let text =
            "plaintext = true\n[limits]\nmax_running_queries = 2\nstatement_timeout_ms = 500\nmemory_limit = \"1GB\"";
        let config: Config = toml::from_str(text).unwrap();
        config.check().unwrap();
        assert_eq!(config.limits.max_running_queries, 2);
        assert_eq!(config.limits.queue_timeout_ms, 30_000);
        for bad in [
            "max_running_queries = 0",
            "threads = 0",
            "memory_limit = \"1GB'; SET x = 1\"",
        ] {
            let config: Config = toml::from_str(&format!("plaintext = true\n[limits]\n{bad}")).unwrap();
            assert!(config.check().is_err(), "{bad}");
        }
    }
}
