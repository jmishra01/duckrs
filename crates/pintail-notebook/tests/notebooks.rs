//! Notebook files through the API and the command line: list, read, save with versions, and opening a notebook with
//! the database it was saved with.

use clap::Parser;
use pintail::Database;
use pintail_notebook::{App, Options, serve};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const TOKEN: &str = "t0ken";

fn temp_dir() -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "pintail-notebook-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(dir).unwrap()
}

async fn start(dir: &Path, database: Database) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = App::new(database, "db", TOKEN)
        .unwrap()
        .with_notebooks(dir, None)
        .unwrap();
    tokio::spawn(serve(Arc::new(app), listener, std::future::pending()));
    address
}

async fn request(
    address: SocketAddr,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> (u16, serde_json::Value) {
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
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.unwrap();
    let status = raw[9..12].parse().unwrap();
    let body = raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    (status, serde_json::from_str(body).unwrap_or(serde_json::Value::Null))
}

fn notebook(sql: &str) -> serde_json::Value {
    serde_json::json!({
        "format": "pintail-notebook/1",
        "cells": [
            { "id": "m1", "kind": "markdown", "source": "# Checks" },
            { "id": "s1", "kind": "sql", "source": sql },
        ],
    })
}

#[tokio::test]
async fn notebooks_are_saved_listed_and_read() {
    let dir = temp_dir();
    let database_file = dir.join("data").join("t.pintail");
    std::fs::create_dir_all(database_file.parent().unwrap()).unwrap();
    let address = start(&dir, Database::open(&database_file, false).unwrap()).await;

    let (status, body) = request(address, "GET", "/api/notebooks/a.pnb", None).await;
    assert_eq!(status, 404, "{body}");
    let (status, saved) = request(
        address,
        "PUT",
        "/api/notebooks/a.pnb",
        Some(serde_json::json!({ "notebook": notebook("SELECT 1"), "base_version": null })),
    )
    .await;
    assert_eq!(status, 200, "{saved}");
    let v1 = saved["version"].as_str().unwrap().to_string();

    // the file names the database from its own folder
    let (_, read) = request(address, "GET", "/api/notebooks/a.pnb", None).await;
    assert_eq!(read["version"], v1.as_str());
    assert_eq!(read["notebook"]["database"], "data/t.pintail");
    assert_eq!(read["notebook"]["cells"][1]["source"], "SELECT 1");

    // a save from an old version is refused, with the version the file is at
    let (status, _) = request(
        address,
        "PUT",
        "/api/notebooks/a.pnb",
        Some(serde_json::json!({ "notebook": notebook("SELECT 2"), "base_version": v1 })),
    )
    .await;
    assert_eq!(status, 200);
    let (status, conflict) = request(
        address,
        "PUT",
        "/api/notebooks/a.pnb",
        Some(serde_json::json!({ "notebook": notebook("SELECT 3"), "base_version": v1 })),
    )
    .await;
    assert_eq!(status, 409);
    assert_ne!(conflict["version"], v1.as_str());

    let (_, listed) = request(address, "GET", "/api/notebooks", None).await;
    assert_eq!(listed["notebooks"][0]["path"], "a.pnb", "{listed}");

    for bad in [
        "/api/notebooks/..%2Fx.pnb",
        "/api/notebooks/x.txt",
        "/api/notebooks/.hidden.pnb",
    ] {
        let (status, body) = request(
            address,
            "PUT",
            bad,
            Some(serde_json::json!({ "notebook": notebook("x"), "base_version": null })),
        )
        .await;
        assert_eq!(status, 400, "{bad} {body}");
    }
    let (status, _) = request(
        address,
        "PUT",
        "/api/notebooks/b.pnb",
        Some(serde_json::json!({ "notebook": { "format": "other/2", "cells": [] }, "base_version": null })),
    )
    .await;
    assert_eq!(status, 422);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_notebook_alone_opens_the_database_it_was_saved_with() {
    let dir = temp_dir();
    std::fs::create_dir_all(dir.join("data")).unwrap();
    std::fs::write(dir.join("data/t.pintail"), b"").unwrap();
    let saved = serde_json::json!({ "format": "pintail-notebook/1", "database": "data/t.pintail", "cells": [] });
    std::fs::write(dir.join("a.pnb"), saved.to_string()).unwrap();

    let options = Options::try_parse_from(["pintail notebook".into(), dir.join("a.pnb")]).unwrap();
    let startup = options.startup().unwrap();
    assert_eq!(startup.database, Some(dir.join("data/t.pintail")));
    assert_eq!(startup.folder, dir);
    assert_eq!(startup.notebook.as_deref(), Some("a.pnb"));

    // a database given with it wins; a notebook not made yet opens in memory
    let other = dir.join("other.pintail");
    let options = Options::try_parse_from(["pintail notebook".into(), other.clone(), dir.join("new.pnb")]).unwrap();
    assert_eq!(options.startup().unwrap().database, Some(other));
    let options = Options::try_parse_from(["pintail notebook".into(), dir.join("new.pnb")]).unwrap();
    assert_eq!(options.startup().unwrap().database, None);

    // a notebook whose database is gone says so
    std::fs::remove_file(dir.join("data/t.pintail")).unwrap();
    let options = Options::try_parse_from(["pintail notebook".into(), dir.join("a.pnb")]).unwrap();
    assert!(options.startup().unwrap_err().contains("isn't there"));
    let options = Options::try_parse_from(["pintail notebook".into(), dir.join("a.pnb"), dir.join("b.pnb")]).unwrap();
    assert!(options.startup().is_err());
    let _ = std::fs::remove_dir_all(dir);
}
