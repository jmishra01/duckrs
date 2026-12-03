//! A real Arrow Flight SQL client (`arrow-flight`'s `FlightSqlServiceClient`) against an in-process `pintail-server`:
//! login, updates, queries streamed as record batches, errors, sessions, TLS and the metrics.

use arrow_flight::sql::client::FlightSqlServiceClient;
use futures::TryStreamExt;
use pintail::arrow::array::{Array, Date32Array, Decimal128Array, Int64Array, StringArray};
use pintail::arrow::datatypes::DataType;
use pintail::arrow::record_batch::RecordBatch;
use pintail_server::config::{Config, Flight, Limits, Tls, User, to_hex};
use pintail_server::{Server, hash_password};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint};

const PASSWORD: &str = "correct horse";

fn config() -> Config {
    let (salt, salted) = hash_password(PASSWORD);
    Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        data_dir: None,
        external_access: false,
        tls: None,
        plaintext: true,
        limits: Limits::default(),
        http: None,
        shutdown_grace_ms: 5_000,
        log: Default::default(),
        backup: None,
        flight: Some(Flight {
            listen: "127.0.0.1:0".parse().unwrap(),
            session_idle_secs: 600,
        }),
        users: vec![
            User {
                name: "alice".into(),
                salt: to_hex(&salt),
                salted_password: to_hex(&salted),
                databases: vec!["sales".into()],
            },
            User {
                name: "bob".into(),
                salt: to_hex(&salt),
                salted_password: to_hex(&salted),
                databases: vec!["sales".into(), "hr".into()],
            },
        ],
    }
}

/// The server of `config` with its Flight SQL listener on a free port, and that port's address.
async fn start(config: Config) -> (Arc<Server>, SocketAddr) {
    config.check().unwrap();
    let server = Server::new(config).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(pintail_server::flight::serve(server.clone(), listener));
    (server, address)
}

async fn client(address: SocketAddr) -> FlightSqlServiceClient<Channel> {
    let channel = Endpoint::from_shared(format!("http://{address}"))
        .unwrap()
        .connect()
        .await
        .unwrap();
    FlightSqlServiceClient::new(channel)
}

async fn logged_in(address: SocketAddr) -> FlightSqlServiceClient<Channel> {
    let mut client = client(address).await;
    client.handshake("alice", PASSWORD).await.unwrap();
    client
}

/// The batches of `sql`, and the schema its FlightInfo announced.
async fn query(
    client: &mut FlightSqlServiceClient<Channel>,
    sql: &str,
) -> Result<(pintail::arrow::datatypes::Schema, Vec<RecordBatch>), String> {
    let info = client.execute(sql.into(), None).await.map_err(|e| e.to_string())?;
    let schema = info.clone().try_decode_schema().map_err(|e| e.to_string())?;
    let mut batches = Vec::new();
    for endpoint in info.endpoint {
        let ticket = endpoint.ticket.unwrap();
        let stream = client.do_get(ticket).await.map_err(|e| e.to_string())?;
        batches.extend(stream.try_collect::<Vec<_>>().await.map_err(|e| e.to_string())?);
    }
    Ok((schema, batches))
}

fn column<T: 'static>(batch: &RecordBatch, index: usize) -> &T {
    batch.column(index).as_any().downcast_ref::<T>().unwrap()
}

#[tokio::test]
async fn queries_stream_record_batches_and_updates_count_rows() {
    let (server, address) = start(config()).await;
    let mut client = logged_in(address).await;
    client
        .execute_update(
            "CREATE TABLE t (i BIGINT, s VARCHAR, d DATE, m DECIMAL(9, 2))".into(),
            None,
        )
        .await
        .unwrap();
    let inserted = client
        .execute_update(
            "INSERT INTO t SELECT range, CASE WHEN range % 10 = 0 THEN NULL ELSE 'row ' || range END, \
             DATE '2026-01-01' + (range % 30)::INTEGER, range / 4 FROM range(10000)"
                .into(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(inserted, 10000);
    assert_eq!(
        client
            .execute_update("DELETE FROM t WHERE i >= 9000".into(), None)
            .await
            .unwrap(),
        1000
    );

    let (schema, batches) = query(&mut client, "SELECT i, s, d, m FROM t ORDER BY i").await.unwrap();
    let types: Vec<&DataType> = schema.fields().iter().map(|field| field.data_type()).collect();
    assert_eq!(
        types,
        [
            &DataType::Int64,
            &DataType::Utf8,
            &DataType::Date32,
            &DataType::Decimal128(9, 2)
        ]
    );
    assert!(batches.len() > 1, "a batch per chunk, not one for everything");
    assert_eq!(batches.iter().map(RecordBatch::num_rows).sum::<usize>(), 9000);
    let first = &batches[0];
    assert_eq!(first.schema().as_ref(), &schema);
    assert_eq!(column::<Int64Array>(first, 0).value(3), 3);
    assert!(column::<StringArray>(first, 1).is_null(0));
    assert_eq!(column::<StringArray>(first, 1).value(3), "row 3");
    assert_eq!(column::<Date32Array>(first, 2).value(1), 20454 + 1);
    assert_eq!(column::<Decimal128Array>(first, 3).value(3), 75);
    let sum: i64 = batches
        .iter()
        .map(|batch| column::<Int64Array>(batch, 0).values().iter().sum::<i64>())
        .sum();
    assert_eq!(sum, 8999 * 9000 / 2);

    // an empty result still has its schema
    let (schema, batches) = query(&mut client, "SELECT s FROM t WHERE false").await.unwrap();
    assert_eq!(schema.field(0).name(), "s");
    assert_eq!(batches.iter().map(RecordBatch::num_rows).sum::<usize>(), 0);

    let error = query(&mut client, "SELECT * FROM nope").await.unwrap_err();
    assert!(error.contains("nope"), "{error}");
    let error = client
        .execute_update("INSERT INTO t VALUES ('x')".into(), None)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("Conversion") || error.to_string().contains("column"),
        "{error}"
    );

    let metrics = server.render_metrics();
    assert!(
        metrics.contains("pintail_queries_total{outcome=\"ok\"} 5\n"),
        "{metrics}"
    );
    assert!(
        metrics.contains("pintail_queries_total{outcome=\"error\"} 1\n"),
        "{metrics}"
    );
    assert!(metrics.contains("pintail_result_rows_total 9000\n"), "{metrics}");
    assert!(metrics.contains("pintail_sessions 1\n"), "{metrics}");
}

#[tokio::test]
async fn logins_are_checked_and_sessions_are_their_own() {
    let mut config = config();
    config.flight.as_mut().unwrap().session_idle_secs = 1;
    let (_server, address) = start(config).await;

    let mut stranger = client(address).await;
    assert!(stranger.handshake("alice", "wrong").await.is_err());
    assert!(stranger.handshake("mallory", PASSWORD).await.is_err());
    let error = query(&mut stranger, "SELECT 1").await.unwrap_err();
    assert!(error.contains("log in"), "{error}");

    // bob may open two databases, so he must say which; never one he may not open
    let mut bob = client(address).await;
    assert!(bob.handshake("bob", PASSWORD).await.is_err());
    bob.set_header("database", "payroll");
    assert!(bob.handshake("bob", PASSWORD).await.is_err());
    bob.set_header("database", "hr");
    bob.handshake("bob", PASSWORD).await.unwrap();
    bob.execute_update("CREATE TABLE salaries AS SELECT 1 AS x".into(), None)
        .await
        .unwrap();

    // a session keeps its own state; the database is shared
    let mut alice = logged_in(address).await;
    alice
        .execute_update("CREATE TEMP TABLE mine AS SELECT 1 AS x".into(), None)
        .await
        .unwrap();
    alice
        .execute_update("CREATE TABLE shared AS SELECT 2 AS y".into(), None)
        .await
        .unwrap();
    let mut alice_too = logged_in(address).await;
    assert!(query(&mut alice_too, "SELECT x FROM mine").await.is_err());
    assert!(query(&mut alice_too, "SELECT y FROM shared").await.is_ok());
    // bob's table is in hr, not in sales
    assert!(query(&mut alice_too, "SELECT x FROM salaries").await.is_err());
    assert!(query(&mut bob, "SELECT x FROM salaries").await.is_ok());

    // unused past session_idle_secs, a session is closed
    tokio::time::sleep(Duration::from_millis(1300)).await;
    let error = query(&mut alice, "SELECT 1").await.unwrap_err();
    assert!(error.contains("log in again"), "{error}");
}

#[tokio::test]
async fn sessions_count_against_max_connections() {
    let mut config = config();
    config.limits.max_connections = 1;
    let (_server, address) = start(config).await;
    let _first = logged_in(address).await;
    let error = client(address).await.handshake("alice", PASSWORD).await.unwrap_err();
    assert!(error.to_string().contains("max_connections"), "{error}");
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/tls").join(name)
}

#[tokio::test]
async fn flight_takes_the_tls_of_the_server() {
    let mut config = config();
    config.plaintext = false;
    config.tls = Some(Tls {
        cert: fixture("server.crt"),
        key: fixture("server.key"),
    });
    let (_server, address) = start(config).await;
    let ca = Certificate::from_pem(std::fs::read(fixture("ca.crt")).unwrap());
    let channel = Endpoint::from_shared(format!("https://localhost:{}", address.port()))
        .unwrap()
        .tls_config(ClientTlsConfig::new().ca_certificate(ca).domain_name("localhost"))
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut client = FlightSqlServiceClient::new(channel);
    client.handshake("alice", PASSWORD).await.unwrap();
    let (_, batches) = query(&mut client, "SELECT 42 AS answer").await.unwrap();
    assert_eq!(batches[0].num_rows(), 1);
    // without TLS, nothing gets through
    let plain = Endpoint::from_shared(format!("http://127.0.0.1:{}", address.port()))
        .unwrap()
        .connect()
        .await;
    if let Ok(channel) = plain {
        assert!(
            FlightSqlServiceClient::new(channel)
                .handshake("alice", PASSWORD)
                .await
                .is_err()
        );
    }
}

/// A client that stops reading a result stops its query: the session is free for the next one at once.
#[tokio::test]
async fn a_result_left_unread_stops_its_query() {
    let (server, address) = start(config()).await;
    let mut client = logged_in(address).await;
    let info = client
        .execute("SELECT range AS i FROM range(1000000000000)".into(), None)
        .await
        .unwrap();
    let ticket = info.endpoint[0].ticket.clone().unwrap();
    let mut stream = client.do_get(ticket).await.unwrap();
    assert!(stream.try_next().await.unwrap().is_some());
    drop(stream);
    let started = std::time::Instant::now();
    let (_, batches) = tokio::time::timeout(Duration::from_secs(20), query(&mut client, "SELECT 7 AS x"))
        .await
        .expect("the session was let go")
        .unwrap();
    assert_eq!(column::<pintail::arrow::array::Int32Array>(&batches[0], 0).value(0), 7);
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    assert!(
        server
            .render_metrics()
            .contains("pintail_queries_total{outcome=\"interrupted\"} 1\n")
    );
}
