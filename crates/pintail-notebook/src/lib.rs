//! PintailDB Notebook: a local web app in which SQL is written in cells and each cell's result is shown under it.
//!
//! `pintail notebook [FILE]` opens the database, serves the web app (built into the binary, see `build.rs`) on
//! 127.0.0.1, and opens the browser at a URL that carries a random token. The page keeps the token and sends it as
//! `Authorization: Bearer` on every `/api` request; a request without it is refused, and so is one whose `Host` is
//! not this machine's loopback address, which stops other sites from reaching the API through DNS rebinding.
//!
//! The engine is blocking and the server async: a request runs its SQL on a blocking thread
//! ([`tokio::task::spawn_blocking`]), as `pintail-server` does.

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use kernel::{Failure, Kernel, Page};
use serde::Deserialize;
use clap::Parser;
use pintail::Database;
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::net::TcpListener;

pub mod kernel;
mod location;

mod assets {
    include!(concat!(env!("OUT_DIR"), "/assets.rs"));
}

/// The port tried first; when it is taken, the system picks a free one.
pub const DEFAULT_PORT: u16 = 8765;

/// The command line of `pintail notebook`.
#[derive(Parser, Debug)]
#[command(name = "pintail notebook", version, about = "Write SQL in cells and see each result, in the browser")]
pub struct Options {
    /// The database file to open; an in-memory database when left out.
    pub database: Option<PathBuf>,
    /// The port to listen on, on 127.0.0.1.
    #[arg(long, default_value_t = DEFAULT_PORT)]
    pub port: u16,
    /// Print the URL but don't open a browser.
    #[arg(long)]
    pub no_browser: bool,
    /// Open the database read-only.
    #[arg(long)]
    pub read_only: bool,
}

/// What every request shares: the open database, the kernel that runs its SQL, and the token the page must send.
pub struct App {
    database: Arc<Database>,
    kernel: Kernel,
    /// the name the page shows: the file name, or `:memory:`
    name: String,
    token: String,
}

impl App {
    pub fn new(database: Database, name: impl Into<String>, token: impl Into<String>) -> pintail::Result<Self> {
        let kernel = Kernel::start(&database)?;
        Ok(App { database: Arc::new(database), kernel, name: name.into(), token: token.into() })
    }
}

/// Runs `pintail notebook` with `args` (the program name first); returns the exit code.
pub fn main(args: impl IntoIterator<Item = String>) -> i32 {
    let options = match Options::try_parse_from(args) {
        Ok(options) => options,
        Err(error) => {
            let code = if error.use_stderr() { 1 } else { 0 };
            let _ = error.print();
            return code;
        }
    };
    let (database, name) = match &options.database {
        Some(path) => match Database::open(path, options.read_only) {
            Ok(database) => (database, path.display().to_string()),
            Err(error) => {
                eprintln!("pintail notebook: cannot open {}: {error}", path.display());
                return 1;
            }
        },
        None => match Database::open_in_memory() {
            Ok(database) => (database, ":memory:".to_string()),
            Err(error) => {
                eprintln!("pintail notebook: {error}");
                return 1;
            }
        },
    };
    let token = match new_token() {
        Some(token) => token,
        None => {
            eprintln!("pintail notebook: the system's random source failed");
            return 1;
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("pintail notebook: {error}");
            return 1;
        }
    };
    let app = match App::new(database, name, token) {
        Ok(app) => Arc::new(app),
        Err(error) => {
            eprintln!("pintail notebook: {error}");
            return 1;
        }
    };
    match runtime.block_on(run(app, &options)) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("pintail notebook: {error}");
            1
        }
    }
}

async fn run(app: Arc<App>, options: &Options) -> std::io::Result<()> {
    let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, options.port)).await {
        Ok(listener) => listener,
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
            eprintln!("Port {} is in use; using a free one.", options.port);
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?
        }
        Err(error) => return Err(error),
    };
    let address = listener.local_addr()?;
    let url = format!("http://{address}/?token={}", app.token);
    if !assets::BUILT {
        eprintln!("The web app isn't built into this binary; see crates/pintail-notebook/README.md.");
    }
    println!("PintailDB Notebook on {}\n\n    {url}\n\nPress Ctrl+C to stop.", app.name);
    if !options.no_browser && open_browser(&url).is_err() {
        eprintln!("Couldn't open a browser; open the URL above.");
    }
    serve(app, listener, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
}

/// Serves the notebook on `listener` until `shutdown` completes.
pub async fn serve(app: Arc<App>, listener: TcpListener, shutdown: impl Future<Output = ()> + Send + 'static) -> std::io::Result<()> {
    let address = listener.local_addr()?;
    axum::serve(listener, router(app, address)).with_graceful_shutdown(shutdown).await
}

/// The routes: `/api/*` behind the token, everything else the web app's files.
pub fn router(app: Arc<App>, address: SocketAddr) -> Router {
    let api = Router::new()
        .route("/info", get(info))
        .route("/run", post(run_sql))
        .route("/results/{id}", get(next_page))
        .route("/results/{id}", delete(close_result))
        .route("/cancel", post(cancel))
        .fallback(|| async { error(StatusCode::NOT_FOUND, "no such API route") })
        .route_layer(middleware::from_fn_with_state(app.clone(), require_token));
    Router::new()
        .nest("/api", api)
        .fallback(asset)
        .layer(middleware::from_fn_with_state(Arc::new(allowed_hosts(address)), check_host))
        .with_state(app)
}

/// The `Host` values a browser on this machine sends for `address`.
fn allowed_hosts(address: SocketAddr) -> Vec<String> {
    let port = address.port();
    vec![format!("127.0.0.1:{port}"), format!("localhost:{port}"), format!("[::1]:{port}")]
}

async fn check_host(State(allowed): State<Arc<Vec<String>>>, request: Request, next: Next) -> Response {
    let host = request.headers().get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
    if !allowed.iter().any(|a| a.eq_ignore_ascii_case(host)) {
        return error(StatusCode::FORBIDDEN, "this server answers only on 127.0.0.1 and localhost");
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
    response
}

async fn require_token(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    if !has_token(request.headers(), &app.token) {
        return error(StatusCode::UNAUTHORIZED, "open the link printed in the terminal; it carries the token");
    }
    next.run(request).await
}

fn has_token(headers: &HeaderMap, token: &str) -> bool {
    let given = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .unwrap_or("");
    // compared in full whatever the first difference, so the time taken doesn't tell how much of a guess was right
    given.len() == token.len() && given.bytes().zip(token.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

/// `GET /api/info`: the database the notebook has open, and the engine's version, asked of the engine itself.
async fn info(State(app): State<Arc<App>>) -> Response {
    let database = app.database.clone();
    let version = tokio::task::spawn_blocking(move || -> pintail::Result<String> {
        let mut connection = database.connect()?;
        let result = connection.query("SELECT version()")?;
        Ok(result.value(0, 0).try_to_string().unwrap_or_default())
    })
    .await;
    match version {
        Ok(Ok(version)) => Json(serde_json::json!({
            "database": app.name,
            "read_only": app.database.is_read_only(),
            "version": version,
        }))
        .into_response(),
        Ok(Err(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "the query thread failed"),
    }
}

/// The rows of a page when the request doesn't say.
const PAGE_ROWS: usize = 2_000;

#[derive(Deserialize)]
struct RunRequest {
    sql: String,
    rows: Option<usize>,
}

/// `POST /api/run` with `{"sql": ..., "rows": n}`: runs the SQL and answers with the first rows of the last
/// statement's result as an Arrow IPC stream ([`arrow_response`]), or the error as JSON ([`sql_error`]).
async fn run_sql(State(app): State<Arc<App>>, Json(request): Json<RunRequest>) -> Response {
    if request.sql.trim().is_empty() {
        return error(StatusCode::BAD_REQUEST, "there is no SQL to run");
    }
    let rows = request.rows.unwrap_or(PAGE_ROWS);
    let sql = request.sql;
    let worker = app.clone();
    let ran = {
        let sql = sql.clone();
        tokio::task::spawn_blocking(move || worker.kernel.run(&sql, rows)).await
    };
    page_response(ran, &sql)
}

#[derive(Deserialize)]
struct PageRequest {
    rows: Option<usize>,
}

/// `GET /api/results/{id}?rows=n`: the next rows of an open result.
async fn next_page(State(app): State<Arc<App>>, Path(id): Path<u64>, Query(request): Query<PageRequest>) -> Response {
    let rows = request.rows.unwrap_or(PAGE_ROWS);
    let read = tokio::task::spawn_blocking(move || app.kernel.page(id, rows)).await;
    page_response(read, "")
}

/// `DELETE /api/results/{id}`: closes a result the page no longer reads; its query stops.
async fn close_result(State(app): State<Arc<App>>, Path(id): Path<u64>) -> StatusCode {
    let _ = tokio::task::spawn_blocking(move || app.kernel.close(id)).await;
    StatusCode::NO_CONTENT
}

/// `POST /api/cancel`: stops the running query; its run answers with an `INTERRUPT` error.
async fn cancel(State(app): State<Arc<App>>) -> StatusCode {
    app.kernel.cancel();
    StatusCode::NO_CONTENT
}

fn page_response(read: Result<Result<Page, Failure>, tokio::task::JoinError>, sql: &str) -> Response {
    match read {
        Ok(Ok(page)) => arrow_response(&page),
        Ok(Err(Failure::Sql(e))) => sql_error(&e, sql),
        Ok(Err(Failure::Gone)) => error(StatusCode::GONE, "this result was closed when another cell ran; run it again"),
        Ok(Err(Failure::Stopped)) | Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "the kernel thread stopped"),
    }
}

/// A page as an Arrow IPC stream, with its id, whether it is the last, its row count and the time taken in headers.
fn arrow_response(page: &Page) -> Response {
    let mut body = Vec::new();
    let written = (|| -> Result<(), pintail::arrow::error::ArrowError> {
        let mut writer = arrow_ipc::writer::StreamWriter::try_new(&mut body, &page.schema)?;
        for batch in &page.batches {
            writer.write(batch)?;
        }
        writer.finish()
    })();
    if let Err(e) = written {
        return error(StatusCode::INTERNAL_SERVER_ERROR, &format!("cannot write the result as Arrow: {e}"));
    }
    let rows: usize = page.batches.iter().map(|b| b.num_rows()).sum();
    let mut response = (StatusCode::OK, body).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/vnd.apache.arrow.stream"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert("x-result-id", HeaderValue::from(page.id));
    headers.insert("x-done", HeaderValue::from_static(if page.done { "true" } else { "false" }));
    headers.insert("x-rows", HeaderValue::from(rows));
    headers.insert("x-elapsed-ms", HeaderValue::from(page.elapsed.as_millis() as u64));
    response
}

/// An engine error as JSON: its kind and message, and where in `sql` it is when the engine says (line and column
/// from 1, and the offset and length in UTF-16 units, as the editor counts); the message then leaves out the `LINE`
/// lines the shell shows, as the editor marks the place instead.
fn sql_error(e: &pintail::Error, sql: &str) -> Response {
    let located = location::locate(&e.message, sql);
    let message = located.as_ref().map_or(e.message.as_str(), |l| l.message.as_str());
    let mut body = serde_json::json!({
        "error": format!("{} Error: {message}", e.kind.name()),
        "kind": e.kind.name(),
        "message": message,
    });
    if let Some(l) = &located {
        body["line"] = l.line.into();
        body["column"] = l.column.into();
        body["position"] = l.offset.into();
        body["length"] = l.length.into();
    }
    let status = if e.kind == pintail::ErrorKind::Interrupt { StatusCode::OK } else { StatusCode::BAD_REQUEST };
    let mut response = (status, Json(body)).into_response();
    // an interrupted query is an answer, not a failure of the request: the page tells them apart by this header
    response.headers_mut().insert("x-sql-error", HeaderValue::from_static("true"));
    response
}

/// A file of the web app; a path with no file extension is a page of the app and gets `index.html`.
async fn asset(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    let found = assets::ASSETS.iter().find(|(name, _, _)| *name == path).or_else(|| {
        let last = path.rsplit('/').next().unwrap_or("");
        if last.contains('.') { None } else { assets::ASSETS.iter().find(|(name, _, _)| *name == "index.html") }
    });
    let Some((name, mime, bytes)) = found else {
        return error(StatusCode::NOT_FOUND, "no such file");
    };
    // Vite names the files under assets/ by their content hash, so they never change; the page itself may
    let cache = if name.starts_with("assets/") { "public, max-age=31536000, immutable" } else { "no-cache" };
    ([(header::CONTENT_TYPE, *mime), (header::CACHE_CONTROL, cache)], *bytes).into_response()
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(serde_json::json!({ "error": message }))).into_response()
}

/// 24 random bytes as hex.
fn new_token() -> Option<String> {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 24];
    ring::rand::SystemRandom::new().fill(&mut bytes).ok()?;
    Some(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn open_browser(url: &str) -> std::io::Result<()> {
    let mut command = if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else if cfg!(target_os = "windows") {
        let mut command = std::process::Command::new("cmd");
        command.args(["/C", "start", ""]);
        command
    } else {
        std::process::Command::new("xdg-open")
    };
    command.arg(url).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_48_hex_digits_and_differ() {
        let (a, b) = (new_token().unwrap(), new_token().unwrap());
        assert_eq!(a.len(), 48);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn only_the_exact_bearer_token_passes() {
        let mut headers = HeaderMap::new();
        assert!(!has_token(&headers, "abc"));
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer abd"));
        assert!(!has_token(&headers, "abc"));
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer abcd"));
        assert!(!has_token(&headers, "abc"));
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("abc"));
        assert!(!has_token(&headers, "abc"));
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer abc"));
        assert!(has_token(&headers, "abc"));
    }
}
