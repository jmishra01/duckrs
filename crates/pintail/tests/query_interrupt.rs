//! `Connection::Interrupt`: another thread stops the query a connection runs, through its interrupt handle.

use pintail::{Database, ErrorKind, InterruptHandle};
use std::sync::mpsc;
use std::time::Duration;

/// A query that runs for minutes unless something stops it. The engine's own deadline stops it after 30 seconds, so a
/// broken interrupt fails the test with the deadline's message instead of hanging it.
const LONG_QUERY: &str = "SELECT count(*) FROM range(1000000000000) t(i) WHERE i % 7 = 3";

fn scalar(connection: &mut pintail::Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    result.value(0, 0).try_to_string().unwrap()
}

/// Interrupts through `handle` until the query on the other thread reports back. Interrupting more than once covers
/// an interrupt that lands before the query starts, which the start of its auto-commit transaction clears.
fn interrupt_until_done<T>(handle: &InterruptHandle, done: &mpsc::Receiver<T>) -> T {
    loop {
        handle.interrupt();
        match done.recv_timeout(Duration::from_millis(20)) {
            Ok(value) => return value,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => panic!("the query thread panicked"),
        }
    }
}

#[test]
fn interrupt_stops_a_running_query_and_the_connection_runs_the_next() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("SET max_execution_time = 30000").unwrap();
    let handle = connection.interrupt_handle();
    let (send, done) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let result = connection.query(LONG_QUERY).map(|_| ());
        send.send(result).unwrap();
        connection
    });
    let error = interrupt_until_done(&handle, &done).expect_err("the query was interrupted");
    let mut connection = worker.join().unwrap();
    assert_eq!(error.kind, ErrorKind::Interrupt);
    assert!(error.to_string().contains("Interrupted!"), "{error}");
    // the failed statement cleared the flag
    assert!(!handle.is_interrupted());
    assert_eq!(scalar(&mut connection, "SELECT 42"), "42");
}

#[test]
fn interrupt_while_idle_does_not_stop_the_next_auto_commit_statement() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.interrupt_handle().interrupt();
    assert_eq!(scalar(&mut connection, "SELECT 1 + 1"), "2");
}

#[test]
fn interrupt_while_idle_in_a_transaction_stops_its_next_statement() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("BEGIN").unwrap();
    connection
        .query("CREATE TABLE t AS SELECT * FROM range(10) r(i)")
        .unwrap();
    connection.interrupt_handle().interrupt();
    let error = connection
        .query("SELECT sum(i) FROM t")
        .expect_err("the pending interrupt stops the statement");
    assert_eq!(error.kind, ErrorKind::Interrupt);
    connection.query("ROLLBACK").unwrap();
    assert_eq!(scalar(&mut connection, "SELECT 3"), "3");
}

#[test]
fn interrupt_stops_only_its_own_connection() {
    let database = Database::open_in_memory().unwrap();
    let mut first = database.connect().unwrap();
    let mut second = database.connect().unwrap();
    first.query("BEGIN").unwrap();
    first.interrupt_handle().interrupt();
    assert_eq!(scalar(&mut second, "SELECT count(*) FROM range(100000)"), "100000");
    assert!(first.query("SELECT 1").is_err());
}
