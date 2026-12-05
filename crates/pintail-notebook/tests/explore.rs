//! The schema, a cell's plan, and exports.

use pintail::Database;
use pintail_notebook::{App, serve};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const TOKEN: &str = "t0ken";

struct Response {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl Response {
    fn header(&self, name: &str) -> &str {
        self.headers.get(name).map(String::as_str).unwrap_or("")
    }
    fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&self.body)))
    }
}

async fn start() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Arc::new(App::new(Database::open_in_memory().unwrap(), ":memory:", TOKEN).unwrap());
    tokio::spawn(serve(app, listener, std::future::pending()));
    address
}

async fn request(address: SocketAddr, method: &str, path: &str, body: Option<serde_json::Value>) -> Response {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: \
         application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        address.port(),
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(body.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap()[9..12].parse().unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(": "))
        .map(|(k, v)| (k.to_ascii_lowercase(), v.to_string()))
        .collect();
    Response {
        status,
        headers,
        body: raw[split + 4..].to_vec(),
    }
}

async fn run(address: SocketAddr, sql: &str, rows: usize) -> Response {
    request(
        address,
        "POST",
        "/api/run",
        Some(serde_json::json!({ "sql": sql, "rows": rows })),
    )
    .await
}

#[tokio::test]
async fn the_schema_has_tables_views_columns_and_functions() {
    let address = start().await;
    run(address, "CREATE TABLE trips (id INTEGER, fare DECIMAL(9,2), started TIMESTAMP); CREATE VIEW cheap AS SELECT id FROM trips WHERE fare < 5", 10).await;
    let schema = request(address, "GET", "/api/schema", None).await.json();
    let tables = schema["tables"].as_array().unwrap();
    let trips = tables.iter().find(|t| t["name"] == "trips").expect("trips is listed");
    assert_eq!(trips["view"], false);
    assert_eq!(trips["schema"], "main");
    let columns: Vec<(&str, &str)> = trips["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["name"].as_str().unwrap(), c["type"].as_str().unwrap()))
        .collect();
    assert_eq!(
        columns,
        [("id", "INTEGER"), ("fare", "DECIMAL(9,2)"), ("started", "TIMESTAMP")]
    );
    let cheap = tables
        .iter()
        .find(|t| t["name"] == "cheap")
        .expect("the view is listed");
    assert_eq!(cheap["view"], true);
    let functions: Vec<&str> = schema["functions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().unwrap())
        .collect();
    assert!(
        functions.contains(&"sum") && functions.contains(&"strftime"),
        "{functions:?}"
    );
    assert!(!functions.iter().any(|f| f.starts_with("__") || f.starts_with('+')));
}

#[tokio::test]
async fn the_plan_is_of_the_last_statement_in_the_session() {
    let address = start().await;
    let sql = "CREATE TEMP TABLE t AS SELECT range AS x FROM range(1000);\nSELECT sum(x) FROM t WHERE x > 10";
    run(address, sql, 10).await;
    let plan = request(address, "POST", "/api/explain", Some(serde_json::json!({ "sql": sql }))).await;
    assert_eq!(plan.status, 200, "{}", String::from_utf8_lossy(&plan.body));
    let text = plan.json()["plan"].as_str().unwrap().to_string();
    assert!(
        text.to_lowercase().contains("aggregate") && text.contains('│'),
        "{text}"
    );
    let analyzed = request(
        address,
        "POST",
        "/api/explain",
        Some(serde_json::json!({ "sql": sql, "analyze": true })),
    )
    .await
    .json();
    let text = analyzed["plan"].as_str().unwrap();
    assert!(text.contains("Total Time") || text.contains("Rows"), "{text}");
    // a statement that fails says why, as a run does
    let bad = request(
        address,
        "POST",
        "/api/explain",
        Some(serde_json::json!({ "sql": "SELECT nope" })),
    )
    .await;
    assert_eq!(bad.status, 400);
    assert_eq!(bad.header("x-sql-error"), "true");
}

#[tokio::test]
async fn an_export_downloads_once() {
    let address = start().await;
    let sql = "CREATE TEMP TABLE t AS SELECT range AS x, 'it''s' AS s FROM range(3);\nSELECT * FROM t ORDER BY x";
    run(address, sql, 10).await;
    let made = request(
        address,
        "POST",
        "/api/export",
        Some(serde_json::json!({ "sql": sql, "format": "csv", "name": "my nb.pnb" })),
    )
    .await;
    assert_eq!(made.status, 200, "{}", String::from_utf8_lossy(&made.body));
    let url = made.json()["url"].as_str().unwrap().to_string();
    assert!(url.starts_with("/download/"));
    let file = request(address, "GET", &url, None).await;
    assert_eq!(file.status, 200);
    assert_eq!(file.header("content-disposition"), "attachment; filename=\"my_nb.csv\"");
    assert_eq!(String::from_utf8_lossy(&file.body), "x,s\n0,it's\n1,it's\n2,it's\n");
    // once only
    assert_eq!(request(address, "GET", &url, None).await.status, 404);
    // parquet comes back as parquet
    let made = request(
        address,
        "POST",
        "/api/export",
        Some(serde_json::json!({ "sql": sql, "format": "parquet" })),
    )
    .await
    .json();
    let file = request(address, "GET", made["url"].as_str().unwrap(), None).await;
    assert!(file.body.starts_with(b"PAR1") && file.body.ends_with(b"PAR1"));
    assert_eq!(
        file.header("content-disposition"),
        "attachment; filename=\"result.parquet\""
    );
    // an unknown format, a guessed ticket
    let bad = request(
        address,
        "POST",
        "/api/export",
        Some(serde_json::json!({ "sql": sql, "format": "xlsx" })),
    )
    .await;
    assert_eq!(bad.status, 422);
    assert_eq!(request(address, "GET", "/download/0123", None).await.status, 404);
}
