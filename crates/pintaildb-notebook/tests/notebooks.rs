//! Notebook files through the API and the command line: list, read, save with versions, and opening a notebook with
//! the database it was saved with.

use clap::Parser;
use pintaildb::Database;
use pintaildb_notebook::{App, Options, serve};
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
    // rows come as Arrow, not text
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await.unwrap();
    let raw = String::from_utf8_lossy(&bytes);
    let status = raw[9..12].parse().unwrap();
    let body = raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    (status, serde_json::from_str(body).unwrap_or(serde_json::Value::Null))
}

fn notebook(sql: &str) -> serde_json::Value {
    serde_json::json!({
        "format": "pintaildb-notebook/1",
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
    let saved = serde_json::json!({ "format": "pintaildb-notebook/1", "database": "data/t.pintail", "cells": [] });
    std::fs::write(dir.join("a.pnb"), saved.to_string()).unwrap();

    let options = Options::try_parse_from(["pintaildb notebook".into(), dir.join("a.pnb")]).unwrap();
    let startup = options.startup().unwrap();
    assert_eq!(startup.database, Some(dir.join("data/t.pintail")));
    assert_eq!(startup.folder, dir);
    assert_eq!(startup.notebook.as_deref(), Some("a.pnb"));

    // a database given with it wins; a notebook not made yet opens in memory
    let other = dir.join("other.pintail");
    let options = Options::try_parse_from(["pintaildb notebook".into(), other.clone(), dir.join("new.pnb")]).unwrap();
    assert_eq!(options.startup().unwrap().database, Some(other));
    let options = Options::try_parse_from(["pintaildb notebook".into(), dir.join("new.pnb")]).unwrap();
    assert_eq!(options.startup().unwrap().database, None);

    // a notebook whose database is gone says so
    std::fs::remove_file(dir.join("data/t.pintail")).unwrap();
    let options = Options::try_parse_from(["pintaildb notebook".into(), dir.join("a.pnb")]).unwrap();
    assert!(options.startup().unwrap_err().contains("isn't there"));
    let options = Options::try_parse_from(["pintaildb notebook".into(), dir.join("a.pnb"), dir.join("b.pnb")]).unwrap();
    assert!(options.startup().is_err());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_database_alone_keeps_its_notebooks_next_to_it() {
    let dir = temp_dir();
    std::fs::create_dir_all(dir.join("data")).unwrap();
    let database = dir.join("data/shop.pintail");
    std::fs::write(&database, b"").unwrap();
    let options = Options::try_parse_from(["pintaildb notebook".into(), database.clone()]).unwrap();
    let startup = options.startup().unwrap();
    assert_eq!(startup.folder, dir.join("data"));
    assert_eq!(startup.database, Some(database.clone()));

    // --dir wins, and so does the notebook's folder
    let options = Options::try_parse_from([
        "pintaildb notebook".into(),
        database.clone(),
        "--dir".into(),
        dir.clone(),
    ])
    .unwrap();
    assert_eq!(options.startup().unwrap().folder, dir);
    let options = Options::try_parse_from(["pintaildb notebook".into(), database.clone(), dir.join("q.pnb")]).unwrap();
    assert_eq!(options.startup().unwrap().folder, dir);

    // a data file is often read from elsewhere: the notebooks stay in the current folder
    let csv = dir.join("data/trips.csv");
    std::fs::write(&csv, "a,b\n1,2\n").unwrap();
    let options = Options::try_parse_from(["pintaildb notebook".into(), csv]).unwrap();
    assert_eq!(options.startup().unwrap().folder, std::fs::canonicalize(".").unwrap());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn notebooks_are_renamed_copied_and_deleted() {
    let dir = temp_dir();
    let address = start(&dir, Database::open_in_memory().unwrap()).await;
    let save = |path: &'static str, base: Option<String>| {
        request(
            address,
            "PUT",
            path,
            Some(serde_json::json!({ "notebook": notebook("SELECT 1"), "base_version": base })),
        )
    };
    // a folder that isn't there yet is made
    let (status, saved) = save("/api/notebooks/reports/q1.pnb", None).await;
    assert_eq!(status, 200, "{saved}");
    let v1 = saved["version"].as_str().unwrap().to_string();
    let rename = |from: &str, to: &str, base: &str, copy: bool| {
        request(
            address,
            "POST",
            "/api/rename",
            Some(serde_json::json!({ "from": from, "to": to, "base_version": base, "copy": copy })),
        )
    };
    // from an old version: refused
    let (status, _) = rename("reports/q1.pnb", "q2.pnb", "stale", false).await;
    assert_eq!(status, 409);
    let (status, moved) = rename("reports/q1.pnb", "q2.pnb", &v1, false).await;
    assert_eq!(status, 200, "{moved}");
    let v2 = moved["version"].as_str().unwrap().to_string();
    assert_eq!(
        request(address, "GET", "/api/notebooks/reports/q1.pnb", None).await.0,
        404
    );
    // a copy leaves the first; onto a name that is taken: refused
    let (status, _) = rename("q2.pnb", "q3.pnb", &v2, true).await;
    assert_eq!(status, 200);
    let (status, taken) = rename("q2.pnb", "q3.pnb", &v2, true).await;
    assert_eq!(status, 409, "{taken}");
    assert!(taken.get("version").is_none(), "{taken}");
    // delete: only the version it was read at
    let (status, _) = request(address, "DELETE", "/api/notebooks/q2.pnb?version=stale", None).await;
    assert_eq!(status, 409);
    let (status, deleted) = request(address, "DELETE", &format!("/api/notebooks/q2.pnb?version={v2}"), None).await;
    assert_eq!(status, 200);
    let (_, listed) = request(address, "GET", "/api/notebooks", None).await;
    let paths: Vec<_> = listed["notebooks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["path"].clone())
        .collect();
    assert_eq!(paths, vec![serde_json::json!("q3.pnb")], "{listed}");
    // it is in the trash, and comes back once
    let (_, trash) = request(address, "GET", "/api/trash", None).await;
    assert_eq!(trash["trash"][0]["path"], "q2.pnb", "{trash}");
    assert_eq!(trash["trash"][0]["id"], deleted["id"]);
    assert_eq!(trash["days"], 30);
    let restore = format!("/api/trash/{}/restore", deleted["id"]);
    let (status, back) = request(address, "POST", &restore, None).await;
    assert_eq!((status, &back["path"]), (200, &serde_json::json!("q2.pnb")));
    assert_eq!(request(address, "POST", &restore, None).await.0, 404);
    assert_eq!(request(address, "GET", "/api/notebooks/q2.pnb", None).await.0, 200);
    // deleted again, and for good
    let (_, deleted) = request(address, "DELETE", &format!("/api/notebooks/q2.pnb?version={v2}"), None).await;
    let forever = format!("/api/trash/{}", deleted["id"]);
    assert_eq!(request(address, "DELETE", &forever, None).await.0, 200);
    assert_eq!(request(address, "DELETE", &forever, None).await.0, 404);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_save_keeps_the_database_the_notebook_was_saved_with() {
    let dir = temp_dir();
    let address = start(&dir, Database::open_in_memory().unwrap()).await;
    let mut file = notebook("SELECT 1");
    file["database"] = serde_json::json!("sales.pintail");
    let (status, _) = request(
        address,
        "PUT",
        "/api/notebooks/r.pnb",
        Some(serde_json::json!({ "notebook": file, "base_version": null })),
    )
    .await;
    assert_eq!(status, 200);
    let (_, read) = request(address, "GET", "/api/notebooks/r.pnb", None).await;
    assert_eq!(read["notebook"]["database"], "sales.pintail");
    // the session has another database open: the page is told, to say so
    assert!(
        read["other_database"].as_str().unwrap().ends_with("sales.pintail"),
        "{read}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn cells_without_an_id_or_with_the_same_one_get_their_own() {
    let dir = temp_dir();
    std::fs::write(
        dir.join("d.pnb"),
        r#"{"format":"pintaildb-notebook/1","cells":[
            {"id":"a","kind":"sql","source":"SELECT 1"},
            {"id":"a","kind":"sql","source":"SELECT 2"},
            {"kind":"markdown","source":"x"}]}"#,
    )
    .unwrap();
    let address = start(&dir, Database::open_in_memory().unwrap()).await;
    let (status, read) = request(address, "GET", "/api/notebooks/d.pnb", None).await;
    assert_eq!(status, 200, "{read}");
    let ids: Vec<_> = read["notebook"]["cells"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids.len(), 3);
    assert_eq!(ids[0], "a");
    assert!(ids.iter().all(|id| !id.is_empty()));
    assert_eq!(ids.iter().collect::<std::collections::HashSet<_>>().len(), 3, "{ids:?}");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn saves_at_the_same_time_from_one_version_let_one_through() {
    let dir = temp_dir();
    let address = start(&dir, Database::open_in_memory().unwrap()).await;
    let (_, saved) = request(
        address,
        "PUT",
        "/api/notebooks/c.pnb",
        Some(serde_json::json!({ "notebook": notebook("SELECT 0"), "base_version": null })),
    )
    .await;
    let base = saved["version"].as_str().unwrap().to_string();
    for round in 0..20 {
        let (_, read) = request(address, "GET", "/api/notebooks/c.pnb", None).await;
        let base = if round == 0 {
            base.clone()
        } else {
            read["version"].as_str().unwrap().to_string()
        };
        let saves: Vec<_> = (0..4)
            .map(|i| {
                let base = base.clone();
                tokio::spawn(async move {
                    request(
                        address,
                        "PUT",
                        "/api/notebooks/c.pnb",
                        // no two saves write the same bytes, which would have the same version
                        Some(serde_json::json!({ "notebook": notebook(&format!("SELECT {round}{i}")), "base_version": base })),
                    )
                    .await
                    .0
                })
            })
            .collect();
        let mut statuses = Vec::new();
        for save in saves {
            statuses.push(save.await.unwrap());
        }
        statuses.sort();
        assert_eq!(statuses, vec![200, 409, 409, 409], "round {round}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn untitled_is_kept_for_every_notebook() {
    let dir = temp_dir();
    let data = dir.join("data-folder");
    let serve_one = |database: Database| {
        let data = data.clone();
        let dir = dir.clone();
        async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let app = App::new(database, "db", TOKEN)
                .unwrap()
                .with_notebooks(&dir, None)
                .unwrap()
                .with_state(Some(data));
            tokio::spawn(serve(Arc::new(app), listener, std::future::pending()));
            address
        }
    };
    let one = serve_one(Database::open_in_memory().unwrap()).await;
    let (_, info) = request(one, "GET", "/api/info", None).await;
    assert_eq!(info["keeps_state"], true);
    let (status, none) = request(one, "GET", "/api/untitled", None).await;
    assert_eq!(status, 200);
    assert!(none["untitled"].is_null());
    // there is no History
    let (status, _) = request(one, "GET", "/api/history", None).await;
    assert_eq!(status, 404);

    let (status, _) = request(
        one,
        "PUT",
        "/api/untitled",
        Some(serde_json::json!({ "untitled": { "cells": [{ "id": "a", "kind": "sql", "source": "SELECT 9" }], "at": 5 } })),
    )
    .await;
    assert_eq!(status, 204);

    // another notebook (another port) sees it
    let two = serve_one(Database::open_in_memory().unwrap()).await;
    let (_, untitled) = request(two, "GET", "/api/untitled", None).await;
    assert_eq!(untitled["untitled"]["cells"][0]["source"], "SELECT 9");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(data.join("untitled.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "the cells are the user's alone");
    }

    // saved to a file: forgotten
    let (status, _) = request(
        two,
        "PUT",
        "/api/untitled",
        Some(serde_json::json!({ "untitled": null })),
    )
    .await;
    assert_eq!(status, 204);
    let (_, untitled) = request(one, "GET", "/api/untitled", None).await;
    assert!(untitled["untitled"].is_null());
    let (status, _) = request(
        one,
        "PUT",
        "/api/untitled",
        Some(serde_json::json!({ "untitled": { "x": 1 } })),
    )
    .await;
    assert_eq!(status, 400);

    // without a data folder the page keeps it, and the route says so
    let three = start(&dir, Database::open_in_memory().unwrap()).await;
    let (_, info) = request(three, "GET", "/api/info", None).await;
    assert_eq!(info["keeps_state"], false);
    let (status, _) = request(three, "GET", "/api/untitled", None).await;
    assert_eq!(status, 404);
    let _ = std::fs::remove_dir_all(dir);
}

/// Sends `body` as a file to `PUT /api/files/{name}`.
async fn put_file(address: SocketAddr, name: &str, body: &[u8]) -> (u16, serde_json::Value) {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let head = format!(
        "PUT /api/files/{name} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: \
         application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        address.port(),
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(body).await.unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.unwrap();
    let status = raw[9..12].parse().unwrap();
    let body = raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    (status, serde_json::from_str(body).unwrap_or(serde_json::Value::Null))
}

#[tokio::test]
async fn a_dropped_file_is_kept_in_the_folder_and_read_by_its_name() {
    let dir = temp_dir();
    let address = start(&dir, Database::open_in_memory().unwrap()).await;
    // larger than a notebook may be, which this route allows
    let mut csv = String::from("n,word\n");
    for i in 0..2_000_000 {
        csv.push_str(&format!("{i},w{}\n", i % 7));
    }
    assert!(csv.len() > 16 * 1024 * 1024);
    let (status, answer) = put_file(address, "big.csv", csv.as_bytes()).await;
    assert_eq!((status, answer["name"].as_str()), (200, Some("big.csv")), "{answer}");
    assert_eq!(std::fs::read_to_string(dir.join("big.csv")).unwrap(), csv);
    // the same bytes again: the same file; others: the next name
    let (_, again) = put_file(address, "big.csv", csv.as_bytes()).await;
    assert_eq!(again["name"], "big.csv");
    let (_, other) = put_file(address, "big.csv", b"n\n1\n").await;
    assert_eq!(other["name"], "big-2.csv");
    // a cell reads it by its name, from the notebook folder
    let (status, _) = request(
        address,
        "POST",
        "/api/run",
        Some(serde_json::json!({ "sql": "SELECT count(*) FROM 'big-2.csv'", "rows": 10, "run": "r1" })),
    )
    .await;
    assert_eq!(status, 200);
    // only plain names of data files; no temporary file is left behind
    for bad in ["notes.txt", ".hidden.csv", "..%2Fup.csv", "it's.csv"] {
        let (status, _) = put_file(address, bad, b"x").await;
        assert_eq!(status, 400, "{bad}");
    }
    let names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(!names.iter().any(|n| n.ends_with(".part")), "{names:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A refused file is read to its end: closing the connection while the browser still sends would reset it, and the
/// browser would not get to see why the file is refused.
#[tokio::test]
async fn a_refused_file_gets_its_answer_however_large_it_is() {
    let dir = temp_dir();
    let address = start(&dir, Database::open_in_memory().unwrap()).await;
    let body = vec![b'x'; 8 << 20];
    for _ in 0..5 {
        let (status, answer) = put_file(address, "notes.txt", &body).await;
        assert_eq!(status, 400);
        assert!(
            answer["error"].as_str().is_some_and(|e| e.contains("files are taken")),
            "{answer}"
        );
    }
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A saved notebook diffs well: format /2, each cell's source a list of its lines, keys in one order; the page still
/// gets each source as one string, and a page of the version before (format /1) still saves.
#[tokio::test]
async fn a_saved_notebook_keeps_each_source_as_lines() {
    let dir = temp_dir();
    let address = start(&dir, Database::open_in_memory().unwrap()).await;
    let (status, saved) = request(
        address,
        "PUT",
        "/api/notebooks/lines.pnb",
        Some(serde_json::json!({ "notebook": notebook("SELECT region,\n  sum(amount)\nFROM sales"), "base_version": null })),
    )
    .await;
    assert_eq!(status, 200, "{saved}");
    let text = std::fs::read_to_string(dir.join("lines.pnb")).unwrap();
    assert!(
        text.starts_with("{\n  \"format\": \"pintaildb-notebook/2\",\n  \"database\": "),
        "{text}"
    );
    assert!(
        text.contains(
            "\"source\": [\n        \"SELECT region,\",\n        \"  sum(amount)\",\n        \"FROM sales\"\n      ]"
        ),
        "{text}"
    );
    assert!(text.ends_with("}\n"), "{text}");
    let (_, read) = request(address, "GET", "/api/notebooks/lines.pnb", None).await;
    assert_eq!(read["notebook"]["format"], "pintaildb-notebook/2");
    assert_eq!(
        read["notebook"]["cells"][1]["source"],
        "SELECT region,\n  sum(amount)\nFROM sales"
    );
    // saved again unchanged, the file is the same to the byte
    let mut again = read["notebook"].clone();
    again["format"] = "pintaildb-notebook/2".into();
    let (status, resaved) = request(
        address,
        "PUT",
        "/api/notebooks/lines.pnb",
        Some(serde_json::json!({ "notebook": again, "base_version": read["version"] })),
    )
    .await;
    assert_eq!(status, 200, "{resaved}");
    assert_eq!(resaved["version"], read["version"]);
    assert_eq!(std::fs::read_to_string(dir.join("lines.pnb")).unwrap(), text);
}

#[tokio::test]
async fn an_earlier_version_is_compared_and_restored() {
    let dir = temp_dir();
    let address = start(&dir, Database::open_in_memory().unwrap()).await;
    let save = |sql: &'static str, base: serde_json::Value| {
        request(
            address,
            "PUT",
            "/api/notebooks/a.pnb",
            Some(serde_json::json!({ "notebook": notebook(sql), "base_version": base })),
        )
    };
    let (_, first) = save("SELECT 1", serde_json::Value::Null).await;
    let (_, second) = save("SELECT 2", first["version"].clone()).await;
    let (status, listed) = request(address, "GET", "/api/versions?path=a.pnb", None).await;
    assert_eq!(status, 200, "{listed}");
    let id = listed["versions"][0].as_u64().unwrap();
    let (status, changes) = request(
        address,
        "GET",
        &format!("/api/versions/changes?path=a.pnb&id={id}"),
        None,
    )
    .await;
    assert_eq!(status, 200, "{changes}");
    let changes = changes["changes"].as_array().unwrap();
    assert!(
        changes.contains(&serde_json::json!({ "kind": "removed", "text": "  -SELECT 1" })),
        "{changes:?}"
    );
    assert!(
        changes.contains(&serde_json::json!({ "kind": "added", "text": "  +SELECT 2" })),
        "{changes:?}"
    );
    let restore = |base: serde_json::Value| {
        request(
            address,
            "POST",
            "/api/versions/restore",
            Some(serde_json::json!({ "path": "a.pnb", "id": id, "base_version": base })),
        )
    };
    // from a version the file has no more: refused, with the one it has
    let (status, refused) = restore(first["version"].clone()).await;
    assert_eq!((status, &refused["version"]), (409, &second["version"]));
    let (status, restored) = restore(second["version"].clone()).await;
    assert_eq!((status, &restored["version"]), (200, &first["version"]));
    let (_, listed) = request(address, "GET", "/api/versions?path=a.pnb", None).await;
    assert_eq!(listed["versions"].as_array().unwrap().len(), 2);
    for bad in ["path=../a.pnb", "path=a.txt"] {
        assert_eq!(
            request(address, "GET", &format!("/api/versions?{bad}"), None).await.0,
            400
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}
