//! Running SQL through the notebook's API: pages of rows as Arrow, errors with their place, one open result at a time,
//! and cancel.

use pintail::Database;
use pintail::arrow::array::{Array, Int64Array, RecordBatch};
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
    fn batches(&self) -> Vec<RecordBatch> {
        assert_eq!(self.status, 200, "{}", String::from_utf8_lossy(&self.body));
        let reader = arrow_ipc::reader::StreamReader::try_new(std::io::Cursor::new(&self.body), None).unwrap();
        reader.map(Result::unwrap).collect()
    }
    fn first_column(&self) -> Vec<i64> {
        let mut values = Vec::new();
        for batch in self.batches() {
            let column = batch.column(0).as_any().downcast_ref::<Int64Array>().unwrap();
            values.extend((0..column.len()).map(|i| column.value(i)));
        }
        values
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
async fn a_result_comes_a_page_at_a_time() {
    let address = start().await;
    let first = run(address, "SELECT range AS i FROM range(10000)", 3000).await;
    assert_eq!(first.header("x-done"), "false");
    let id = first.header("x-result-id").to_string();
    let schema = first.batches()[0].schema();
    assert_eq!(schema.field(0).name(), "i");
    assert_eq!(schema.field(0).metadata()["pintail.type"], "BIGINT");
    let mut values = first.first_column();
    assert!(values.len() >= 3000 && values.len() < 10000, "{}", values.len());
    let rest = request(address, "GET", &format!("/api/results/{id}?rows=100000"), None).await;
    assert_eq!(rest.header("x-done"), "true");
    values.extend(rest.first_column());
    assert_eq!(values, (0..10000).collect::<Vec<i64>>());
    // read to its end, the result is closed
    assert_eq!(
        request(address, "GET", &format!("/api/results/{id}"), None)
            .await
            .status,
        410
    );
}

#[tokio::test]
async fn cells_share_one_session() {
    let address = start().await;
    let created = run(address, "CREATE TEMP TABLE t AS SELECT 42::BIGINT AS x; SELECT 1", 10).await;
    assert_eq!(created.header("x-done"), "true");
    assert_eq!(run(address, "SELECT x FROM t", 10).await.first_column(), vec![42]);
}

#[tokio::test]
async fn errors_say_where_they_are() {
    let address = start().await;
    let failed = run(address, "SELECT 1;\nSELECT nope FROM range(1)", 10).await;
    assert_eq!(failed.status, 400);
    assert_eq!(failed.header("x-sql-error"), "true");
    let body = failed.json();
    assert_eq!(body["kind"], "Binder", "{body}");
    assert!(body["error"].as_str().unwrap().starts_with("Binder Error: "), "{body}");
    assert_eq!(body["line"], 2, "{body}");
    assert_eq!(body["column"], 8, "{body}");
    assert_eq!(body["position"], 17, "{body}");
    // the session goes on after an error
    assert_eq!(run(address, "SELECT 7::BIGINT", 10).await.first_column(), vec![7]);
}

#[tokio::test]
async fn running_a_cell_closes_the_open_result() {
    let address = start().await;
    let first = run(address, "SELECT range FROM range(1000000)", 100).await;
    assert_eq!(first.header("x-done"), "false");
    let id = first.header("x-result-id").to_string();
    assert_eq!(run(address, "SELECT 5::BIGINT", 10).await.first_column(), vec![5]);
    assert_eq!(
        request(address, "GET", &format!("/api/results/{id}"), None)
            .await
            .status,
        410
    );
    // and closing one by hand
    let second = run(address, "SELECT range FROM range(1000000)", 100).await;
    let id = second.header("x-result-id").to_string();
    assert_eq!(
        request(address, "DELETE", &format!("/api/results/{id}"), None)
            .await
            .status,
        204
    );
    assert_eq!(
        request(address, "GET", &format!("/api/results/{id}"), None)
            .await
            .status,
        410
    );
    assert_eq!(run(address, "SELECT 6::BIGINT", 10).await.first_column(), vec![6]);
}

#[tokio::test]
async fn cancel_stops_a_running_query() {
    let address = start().await;
    let slow = tokio::spawn(async move { run(address, "SELECT count(*) FROM range(1000000000000)", 10).await });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(request(address, "POST", "/api/cancel", None).await.status, 204);
    let answer = tokio::time::timeout(std::time::Duration::from_secs(20), slow)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer.header("x-sql-error"), "true");
    assert_eq!(answer.json()["kind"], "INTERRUPT");
    assert_eq!(run(address, "SELECT 8::BIGINT", 10).await.first_column(), vec![8]);
}

#[tokio::test]
async fn empty_sql_is_refused() {
    let address = start().await;
    assert_eq!(run(address, "  \n ", 10).await.status, 400);
}
