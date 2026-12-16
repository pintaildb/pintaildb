//! A run cell: one notebook runs another's cells on its connection (`POST /api/run-notebook`), with the inputs saved
//! in it or given, and the views its named cells make left for the cells after.

use pintaildb::Database;
use pintaildb_notebook::{App, serve};
use serde_json::{Value, json};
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
        "pintail-notebook-chain-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(dir).unwrap()
}

async fn start(dir: &Path) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = App::new(Database::open_in_memory().unwrap(), ":memory:", TOKEN)
        .unwrap()
        .with_notebooks(dir, None)
        .unwrap();
    tokio::spawn(serve(Arc::new(app), listener, std::future::pending()));
    address
}

async fn run_notebook(address: SocketAddr, body: Value) -> (u16, Value) {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let body = body.to_string();
    let head = format!(
        "POST /api/run-notebook HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: \
         application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        address.port(),
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(body.as_bytes()).await.unwrap();
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await.unwrap();
    let raw = String::from_utf8_lossy(&bytes);
    let status = raw[9..12].parse().unwrap();
    let body = raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

/// Writes notebook `name` with `cells` into `dir`.
fn write(dir: &Path, name: &str, cells: Value) {
    let notebook = json!({ "format": "pintaildb-notebook/1", "cells": cells });
    std::fs::write(dir.join(name), notebook.to_string()).unwrap();
}

/// A notebook whose one cell fails unless `sql`, a query of one value, gives `expected`.
fn check(dir: &Path, sql: &str, expected: &str) {
    write(
        dir,
        "check.pnb",
        json!([{ "id": "c", "kind": "sql",
                 "source": format!("SELECT CAST(CASE WHEN ({sql}) = '{expected}' THEN '1' ELSE 'wrong' END AS INTEGER)") }]),
    );
}

/// prep.pnb: an input $region (north), a table, and a named cell `sales` of the table's rows in $region.
fn prep(dir: &Path) {
    write(
        dir,
        "prep.pnb",
        json!([
            { "id": "m", "kind": "markdown", "source": "# Prep" },
            { "id": "i", "kind": "input", "name": "region", "source": "north", "input": { "type": "text" } },
            { "id": "t", "kind": "sql",
              "source": "CREATE OR REPLACE TABLE t AS SELECT * FROM (VALUES ('north', 1), ('south', 2), ('south', 3)) v(r, n)" },
            { "id": "s", "kind": "sql", "name": "sales", "source": "SELECT * FROM t WHERE r = $region" },
        ]),
    );
}

#[tokio::test]
async fn a_notebook_runs_and_its_views_stay() {
    let dir = temp_dir();
    prep(&dir);
    let address = start(&dir).await;
    let (status, body) = run_notebook(address, json!({ "path": "prep.pnb" })).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.get("error").is_none(), "{body}");
    let steps = body["steps"].as_array().unwrap();
    // the markdown and the input are not run
    assert_eq!(steps.len(), 2, "{body}");
    assert_eq!(steps[0]["cell"], 3);
    assert_eq!(steps[0]["kind"], "statement");
    assert_eq!(steps[1]["kind"], "query");
    assert_eq!(steps[1]["view"], "sales");

    // the view is there for what runs next, with the saved value
    check(&dir, "SELECT string_agg(r, ',') FROM sales", "north");
    let (_, body) = run_notebook(address, json!({ "path": "check.pnb" })).await;
    assert!(body.get("error").is_none(), "{body}");
}

#[tokio::test]
async fn args_give_the_inputs_their_values() {
    let dir = temp_dir();
    prep(&dir);
    check(&dir, "SELECT CAST(sum(n) AS VARCHAR) FROM sales", "5");
    let address = start(&dir).await;

    let (_, body) = run_notebook(address, json!({ "path": "prep.pnb", "args": { "region": "south" } })).await;
    assert!(body.get("error").is_none(), "{body}");
    let (_, body) = run_notebook(address, json!({ "path": "check.pnb" })).await;
    assert!(body.get("error").is_none(), "{body}");

    // `$name` is the value of the running notebook's input
    let (_, body) = run_notebook(
        address,
        json!({ "path": "prep.pnb", "args": { "region": "$where" },
                "params": [{ "name": "where", "type": "text", "value": "south" }] }),
    )
    .await;
    assert!(body.get("error").is_none(), "{body}");
    let (_, body) = run_notebook(address, json!({ "path": "check.pnb" })).await;
    assert!(body.get("error").is_none(), "{body}");

    // a value for no input of it is refused before anything runs
    let (_, body) = run_notebook(address, json!({ "path": "prep.pnb", "args": { "nope": "1" } })).await;
    assert!(
        body["error"]["message"].as_str().unwrap().contains("no input $nope"),
        "{body}"
    );
    assert_eq!(body["steps"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn a_run_cell_runs_its_notebook_in_turn() {
    let dir = temp_dir();
    prep(&dir);
    write(
        &dir,
        "outer.pnb",
        json!([
            { "id": "i", "kind": "input", "name": "where", "source": "south", "input": { "type": "text" } },
            { "id": "r", "kind": "run", "source": "prep.pnb", "args": { "region": "$where" } },
            { "id": "s", "kind": "sql", "name": "total", "source": "SELECT sum(n) AS n FROM sales" },
        ]),
    );
    check(&dir, "SELECT CAST(n AS VARCHAR) FROM total", "5");
    let address = start(&dir).await;
    let (_, body) = run_notebook(address, json!({ "path": "outer.pnb" })).await;
    assert!(body.get("error").is_none(), "{body}");
    let depths: Vec<(u64, &str)> = body["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["depth"].as_u64().unwrap(), s["kind"].as_str().unwrap()))
        .collect();
    assert_eq!(
        depths,
        [(0, "notebook"), (1, "statement"), (1, "query"), (0, "query")],
        "{body}"
    );
    let (_, body) = run_notebook(address, json!({ "path": "check.pnb" })).await;
    assert!(body.get("error").is_none(), "{body}");
}

#[tokio::test]
async fn a_loop_and_a_missing_notebook_are_refused() {
    let dir = temp_dir();
    write(&dir, "a.pnb", json!([{ "id": "r", "kind": "run", "source": "b.pnb" }]));
    write(&dir, "b.pnb", json!([{ "id": "r", "kind": "run", "source": "a.pnb" }]));
    let address = start(&dir).await;

    let (_, body) = run_notebook(address, json!({ "path": "a.pnb" })).await;
    let error = &body["error"];
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("loop: a.pnb → b.pnb → a.pnb"),
        "{body}"
    );
    // the cell that tried: b.pnb's run cell
    assert_eq!(error["path"], "b.pnb", "{body}");
    assert_eq!(error["cell"], 1, "{body}");

    // a notebook may not run the notebook running it
    let (_, body) = run_notebook(address, json!({ "path": "a.pnb", "from": "b.pnb" })).await;
    assert!(body["error"]["message"].as_str().unwrap().contains("loop"), "{body}");

    let (_, body) = run_notebook(address, json!({ "path": "gone.pnb" })).await;
    assert_eq!(body["error"]["message"], "there is no notebook gone.pnb", "{body}");
    let (_, body) = run_notebook(address, json!({ "path": "../up.pnb" })).await;
    assert!(body["error"].is_object(), "{body}");
}

#[tokio::test]
async fn the_first_cell_that_fails_stops_the_run_and_says_where() {
    let dir = temp_dir();
    write(
        &dir,
        "bad.pnb",
        json!([
            { "id": "a", "kind": "sql", "source": "SELECT 1" },
            { "id": "b", "kind": "sql", "source": "SELECT 1,\n  nope" },
            { "id": "c", "kind": "sql", "source": "SELECT 3" },
        ]),
    );
    let address = start(&dir).await;
    let (_, body) = run_notebook(address, json!({ "path": "bad.pnb" })).await;
    assert_eq!(body["steps"].as_array().unwrap().len(), 1, "{body}");
    let error = &body["error"];
    assert_eq!(error["path"], "bad.pnb");
    assert_eq!(error["cell"], 2);
    assert_eq!(error["line"], 2, "{body}");
    assert_eq!(error["kind"], "Binder", "{body}");
    assert!(!error["message"].as_str().unwrap().contains("LINE"), "{body}");
}
