//! A real Postgres driver (`tokio-postgres`) against an in-process `pintail-server`: login, the simple and extended
//! query protocols, streamed results, cancel requests, the file sandbox, TLS and the limits.

use pintail_server::config::{Config, Limits, Tls, User, to_hex};
use pintail_server::{Server, hash_password};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_postgres::{Client, NoTls, SimpleQueryMessage};
use tokio_postgres_rustls::MakeRustlsConnect;
use tokio_rustls::rustls;

const PASSWORD: &str = "correct horse";

/// The configuration of a test server on a free port without TLS, with user `alice`, who may open database `sales`.
fn test_config() -> Config {
    let (salt, salted) = hash_password(PASSWORD);
    Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        data_dir: None,
        external_access: false,
        tls: None,
        plaintext: true,
        limits: Limits::default(),
        users: vec![User {
            name: "alice".into(),
            salt: to_hex(&salt),
            salted_password: to_hex(&salted),
            databases: vec!["sales".into()],
        }],
    }
}

/// A server of `config`, and the address it listens on.
async fn start_with(config: Config) -> SocketAddr {
    config.check().unwrap();
    let listener = tokio::net::TcpListener::bind(config.listen).await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(Server::new(config).unwrap().serve(listener));
    address
}

async fn start() -> SocketAddr {
    start_with(test_config()).await
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/tls").join(name)
}

fn test_tls() -> Tls {
    Tls {
        cert: fixture("server.crt"),
        key: fixture("server.key"),
    }
}

/// A client TLS connector that trusts the test CA.
fn tls_connector() -> MakeRustlsConnect {
    let mut roots = rustls::RootCertStore::empty();
    let pem = std::fs::read(fixture("ca.crt")).unwrap();
    for certificate in rustls_pki_types::pem::PemObject::pem_slice_iter(&pem) {
        roots.add(certificate.unwrap()).unwrap();
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    MakeRustlsConnect::new(config)
}

async fn connect_tls(address: SocketAddr, sslmode: &str) -> Result<Client, String> {
    let config = format!(
        "host={} port={} user=alice password='{PASSWORD}' dbname=sales sslmode={sslmode}",
        address.ip(),
        address.port()
    );
    let (client, connection) = tokio_postgres::connect(&config, tls_connector())
        .await
        .map_err(|error| {
            error
                .as_db_error()
                .map_or_else(|| error.to_string(), |db| db.message().to_string())
        })?;
    tokio::spawn(connection);
    Ok(client)
}

async fn connect_as(address: SocketAddr, user: &str, password: &str, database: &str) -> Result<Client, String> {
    let config = format!(
        "host={} port={} user={user} password='{password}' dbname={database}",
        address.ip(),
        address.port()
    );
    let (client, connection) = tokio_postgres::connect(&config, NoTls).await.map_err(|error| {
        error
            .as_db_error()
            .map_or_else(|| error.to_string(), |db| db.message().to_string())
    })?;
    tokio::spawn(connection);
    Ok(client)
}

async fn connect(address: SocketAddr) -> Client {
    connect_as(address, "alice", PASSWORD, "sales").await.unwrap()
}

/// The text of the rows of the last result of a simple query.
async fn simple_rows(client: &Client, sql: &str) -> Vec<Vec<Option<String>>> {
    let messages = client.simple_query(sql).await.unwrap_or_else(|error| {
        panic!(
            "{sql}: {}",
            error
                .as_db_error()
                .map_or_else(|| error.to_string(), |db| db.message().to_string())
        )
    });
    let mut rows = Vec::new();
    for message in messages {
        match message {
            SimpleQueryMessage::RowDescription(_) => rows.clear(),
            SimpleQueryMessage::Row(row) => {
                rows.push((0..row.len()).map(|i| row.get(i).map(str::to_string)).collect());
            }
            _ => {}
        }
    }
    rows
}

fn sqlstate(error: &tokio_postgres::Error) -> String {
    error.code().map(|code| code.code().to_string()).unwrap_or_default()
}

#[tokio::test]
async fn login_needs_the_password_and_a_database_the_user_may_open() {
    let address = start().await;
    assert!(connect_as(address, "alice", PASSWORD, "sales").await.is_ok());
    let wrong = connect_as(address, "alice", "nope", "sales").await.unwrap_err();
    // pgwire words a wrong password itself
    assert!(
        wrong.to_lowercase().contains("password authentication failed"),
        "{wrong}"
    );
    let stranger = connect_as(address, "mallory", PASSWORD, "sales").await.unwrap_err();
    assert!(stranger.contains("password authentication failed"), "{stranger}");
    let other = connect_as(address, "alice", PASSWORD, "hr").await.unwrap_err();
    assert!(other.contains("permission denied for database"), "{other}");
    let path = connect_as(address, "alice", PASSWORD, "..").await.unwrap_err();
    assert!(path.contains("not a valid name"), "{path}");
}

#[tokio::test]
async fn simple_queries_run_each_statement_with_postgres_tags() {
    let address = start().await;
    let client = connect(address).await;
    let messages = client
        .simple_query(
            "CREATE TABLE t (i INTEGER, name VARCHAR); INSERT INTO t VALUES (1, 'one'), (2, NULL); \
             UPDATE t SET name = 'two' WHERE i = 2; SELECT * FROM t ORDER BY i",
        )
        .await
        .unwrap();
    let counts: Vec<u64> = messages
        .iter()
        .filter_map(|message| match message {
            SimpleQueryMessage::CommandComplete(rows) => Some(*rows),
            _ => None,
        })
        .collect();
    // CREATE TABLE, INSERT 0 2, UPDATE 1, SELECT 2
    assert_eq!(counts, [0, 2, 1, 2]);
    assert_eq!(
        simple_rows(&client, "SELECT * FROM t ORDER BY i").await,
        [
            [Some("1".to_string()), Some("one".to_string())],
            [Some("2".to_string()), Some("two".to_string())]
        ]
    );
}

#[tokio::test]
async fn an_error_reports_its_sqlstate_and_stops_the_statements_after_it() {
    let address = start().await;
    let client = connect(address).await;
    let error = client
        .simple_query("CREATE TABLE a (x INTEGER); SELECT * FROM missing; CREATE TABLE b (x INTEGER)")
        .await
        .unwrap_err();
    assert_eq!(sqlstate(&error), "42P01");
    assert!(error.to_string().contains("missing") || format!("{error:?}").contains("missing"));
    assert_eq!(
        simple_rows(&client, "SELECT count(*) FROM a").await,
        [[Some("0".to_string())]]
    );
    assert!(client.simple_query("SELECT * FROM b").await.is_err());
    // the session goes on
    assert_eq!(simple_rows(&client, "SELECT 1 + 1").await, [[Some("2".to_string())]]);
}

#[tokio::test]
async fn prepared_statements_bind_parameters_and_return_binary_values() {
    let address = start().await;
    let client = connect(address).await;
    client
        .batch_execute(
            "CREATE TABLE items (id BIGINT, label VARCHAR, price DOUBLE, ok BOOLEAN, small SMALLINT, \
             data BLOB, day DATE); \
             INSERT INTO items SELECT i, 'item ' || i, i * 1.5, i % 2 = 0, i::SMALLINT, \
             'ab'::BLOB, DATE '2024-01-01' + i::INTEGER FROM range(10) r(i)",
        )
        .await
        .unwrap();
    let statement = client
        .prepare("SELECT id, label, price, ok, small, data, day FROM items WHERE id >= $1 AND label <> $2 ORDER BY id")
        .await
        .unwrap();
    let rows = client.query(&statement, &[&7i64, &"item 8"]).await.unwrap();
    assert_eq!(rows.len(), 2);
    let row = &rows[0];
    assert_eq!(row.get::<_, i64>(0), 7);
    assert_eq!(row.get::<_, &str>(1), "item 7");
    assert_eq!(row.get::<_, f64>(2), 10.5);
    assert!(!row.get::<_, bool>(3));
    assert_eq!(row.get::<_, i16>(4), 7);
    assert_eq!(row.get::<_, &[u8]>(5), b"ab");
    // types without their own Postgres type yet come as their text
    assert_eq!(row.get::<_, &str>(6), "2024-01-08");
    assert_eq!(rows[1].get::<_, i64>(0), 9);

    let changed = client
        .execute("UPDATE items SET label = $1 WHERE id < $2", &[&"cheap", &3i64])
        .await
        .unwrap();
    assert_eq!(changed, 3);
    let nulls = client
        .query_one("SELECT NULL::INTEGER AS n, $1::VARCHAR AS s", &[&None::<&str>])
        .await
        .unwrap();
    assert_eq!(nulls.get::<_, Option<i32>>(0), None);
    assert_eq!(nulls.get::<_, Option<&str>>(1), None);
}

#[tokio::test]
async fn a_large_result_streams_to_the_client() {
    let address = start().await;
    let client = connect(address).await;
    let rows = client
        .query("SELECT i, i * 2 FROM range(1000000) t(i)", &[])
        .await
        .unwrap();
    assert_eq!(rows.len(), 1_000_000);
    assert_eq!(rows[999_999].get::<_, i64>(1), 1_999_998);
    // rows come in order, also when threads produce them
    assert!(
        rows.windows(2)
            .all(|pair| pair[0].get::<_, i64>(0) < pair[1].get::<_, i64>(0))
    );
}

#[tokio::test]
async fn a_cancel_request_stops_the_running_query() {
    let address = start().await;
    let client = connect(address).await;
    let cancel = client.cancel_token();
    let started = Instant::now();
    let canceller = tokio::spawn(async move {
        // cancelling more than once covers a request that comes before the query starts
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if cancel.cancel_query(NoTls).await.is_err() {
                break;
            }
        }
    });
    let error = client
        .simple_query("SELECT count(*) FROM range(1000000000000) t(i) WHERE i % 7 = 3")
        .await
        .unwrap_err();
    canceller.abort();
    assert_eq!(sqlstate(&error), "57014", "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(30));
    assert_eq!(simple_rows(&client, "SELECT 42").await, [[Some("42".to_string())]]);
}

#[tokio::test]
async fn clients_cannot_reach_the_servers_files() {
    let address = start().await;
    let client = connect(address).await;
    for sql in [
        "SELECT * FROM read_csv('/etc/passwd')",
        "ATTACH '/tmp/pintail-server-test.db' AS other",
        "COPY (SELECT 1) TO '/tmp/pintail-server-test.csv'",
        "SET enable_external_access = true",
        "SET lock_configuration = false",
    ] {
        assert!(client.simple_query(sql).await.is_err(), "{sql} should fail");
    }
    // a client's own session settings still change
    client.simple_query("SET default_order = 'DESC'").await.unwrap();
    assert!(client.simple_query("SET threads = 1").await.is_err());
}

#[tokio::test]
async fn sessions_of_one_database_share_its_tables_and_transactions_isolate() {
    let address = start().await;
    let first = connect(address).await;
    let second = connect(address).await;
    first.batch_execute("CREATE TABLE shared (x INTEGER)").await.unwrap();
    first
        .batch_execute("BEGIN; INSERT INTO shared VALUES (1)")
        .await
        .unwrap();
    assert_eq!(
        simple_rows(&second, "SELECT count(*) FROM shared").await,
        [[Some("0".to_string())]]
    );
    first.batch_execute("COMMIT").await.unwrap();
    assert_eq!(
        simple_rows(&second, "SELECT count(*) FROM shared").await,
        [[Some("1".to_string())]]
    );
    first
        .batch_execute("BEGIN; INSERT INTO shared VALUES (2); ROLLBACK")
        .await
        .unwrap();
    assert_eq!(
        simple_rows(&first, "SELECT count(*) FROM shared").await,
        [[Some("1".to_string())]]
    );
}

#[tokio::test]
async fn clients_need_tls_unless_plaintext_is_allowed() {
    let mut config = test_config();
    config.tls = Some(test_tls());
    config.plaintext = false;
    let address = start_with(config).await;
    let client = connect_tls(address, "require").await.unwrap();
    assert_eq!(simple_rows(&client, "SELECT 40 + 2").await, [[Some("42".to_string())]]);
    // the extended protocol and a streamed result over TLS
    let rows = client.query("SELECT i FROM range(100000) t(i)", &[]).await.unwrap();
    assert_eq!(rows.len(), 100_000);
    let plain = connect_as(address, "alice", PASSWORD, "sales").await.unwrap_err();
    assert!(plain.contains("only connections with TLS"), "{plain}");
    let disabled = connect_tls(address, "disable").await.unwrap_err();
    assert!(disabled.contains("only connections with TLS"), "{disabled}");
    // TLS doesn't let a wrong password in
    let config = format!(
        "host={} port={} user=alice password=nope dbname=sales sslmode=require",
        address.ip(),
        address.port()
    );
    assert!(tokio_postgres::connect(&config, tls_connector()).await.is_err());

    let mut config = test_config();
    config.tls = Some(test_tls());
    let both = start_with(config).await;
    connect_tls(both, "require").await.unwrap();
    connect(both).await;
}

#[test]
fn a_server_without_its_certificate_does_not_start() {
    let mut config = test_config();
    config.tls = Some(Tls {
        cert: fixture("missing.crt"),
        key: fixture("server.key"),
    });
    assert!(Server::new(config).unwrap_err().contains("missing.crt"));
    let mut config = test_config();
    // a certificate is no key
    config.tls = Some(Tls {
        cert: fixture("server.crt"),
        key: fixture("server.crt"),
    });
    assert!(Server::new(config).is_err());
}

#[tokio::test]
async fn a_statement_past_its_timeout_is_stopped() {
    let mut config = test_config();
    config.limits.statement_timeout_ms = 300;
    let address = start_with(config).await;
    let client = connect(address).await;
    let started = Instant::now();
    let error = client
        .simple_query("SELECT count(*) FROM range(1000000000000) t(i) WHERE i % 7 = 3")
        .await
        .unwrap_err();
    assert_eq!(sqlstate(&error), "57014", "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(20));
    // the client can't lift the limit, and the session goes on
    assert!(client.simple_query("SET max_execution_time = 0").await.is_err());
    assert_eq!(simple_rows(&client, "SELECT 7").await, [[Some("7".to_string())]]);
}

#[tokio::test]
async fn a_query_past_max_running_queries_waits_its_turn() {
    let mut config = test_config();
    config.limits.max_running_queries = 1;
    config.limits.queue_timeout_ms = 500;
    let address = start_with(config).await;
    let busy = connect(address).await;
    let other = connect(address).await;
    let cancel = busy.cancel_token();
    let long = tokio::spawn(async move {
        busy.simple_query("SELECT count(*) FROM range(1000000000000) t(i) WHERE i % 7 = 3")
            .await
            .map(|_| ())
            .map_err(|error| sqlstate(&error))
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    let error = other.simple_query("SELECT 1").await.unwrap_err();
    assert_eq!(sqlstate(&error), "53000", "{error:?}");
    assert!(started.elapsed() >= Duration::from_millis(400));
    // once the running query ends, the next one runs
    cancel.cancel_query(NoTls).await.unwrap();
    assert_eq!(long.await.unwrap(), Err("57014".to_string()));
    assert_eq!(simple_rows(&other, "SELECT 1").await, [[Some("1".to_string())]]);

    // a query that waits less than the timeout runs once the other ends
    let first = connect(address).await;
    let held = tokio::spawn(async move {
        first
            .simple_query("SELECT count(*) FROM range(1000000) t(i)")
            .await
            .is_ok()
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(simple_rows(&other, "SELECT 2").await, [[Some("2".to_string())]]);
    assert!(held.await.unwrap());
}

#[tokio::test]
async fn a_client_past_max_connections_is_refused() {
    let mut config = test_config();
    config.limits.max_connections = 2;
    let address = start_with(config).await;
    let first = connect(address).await;
    let _second = connect(address).await;
    let third = connect_as(address, "alice", PASSWORD, "sales").await.unwrap_err();
    assert!(third.contains("too many clients"), "{third}");
    // a client that goes gives its place back
    drop(first);
    let started = Instant::now();
    loop {
        match connect_as(address, "alice", PASSWORD, "sales").await {
            Ok(_) => break,
            Err(error) if started.elapsed() < Duration::from_secs(5) => {
                assert!(error.contains("too many clients"), "{error}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(error) => panic!("the place was not given back: {error}"),
        }
    }
}

#[tokio::test]
async fn database_limits_become_its_settings() {
    let mut config = test_config();
    config.limits.threads = Some(2);
    config.limits.memory_limit = Some("1GB".into());
    let address = start_with(config).await;
    let client = connect(address).await;
    assert_eq!(
        simple_rows(&client, "SELECT current_setting('threads')").await,
        [[Some("2".to_string())]]
    );
    let memory = simple_rows(&client, "SELECT current_setting('memory_limit')").await;
    assert!(
        memory[0][0]
            .as_deref()
            .is_some_and(|text| text.contains("GiB") || text.contains("GB") || text.contains("MiB")),
        "{memory:?}"
    );
    assert!(client.simple_query("SET threads = 8").await.is_err());
}
