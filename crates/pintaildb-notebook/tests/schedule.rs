//! Runs recorded (`--run --history`), the webhook a failed run calls, and `pintaildb notebook schedule` running the
//! notebooks due at a minute.

use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;

fn temp_dir() -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "pintail-notebook-schedule-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(dir).unwrap()
}

fn write(dir: &Path, name: &str, notebook: Value) -> String {
    let path = dir.join(name);
    std::fs::write(&path, notebook.to_string()).unwrap();
    path.display().to_string()
}

fn main(args: &[&str]) -> i32 {
    pintaildb_notebook::main(args.iter().map(|s| s.to_string()))
}

/// A notebook of `n` rows, `n` an input.
fn counting(dir: &Path, name: &str, schedule: Option<&str>) -> String {
    let mut notebook = json!({
        "format": "pintaildb-notebook/2",
        "database": ":memory:",
        "cells": [
            { "id": "i", "kind": "input", "source": ["3"], "name": "n", "input": { "type": "number" } },
            { "id": "a", "kind": "sql", "source": ["SELECT range AS x FROM range($n::INTEGER)"] },
            { "id": "b", "kind": "sql", "source": ["SELECT 'same' AS s"] },
        ],
    });
    if let Some(schedule) = schedule {
        notebook["schedule"] = schedule.into();
    }
    write(dir, name, notebook)
}

/// The folders of a notebook's runs, oldest first.
fn runs(history: &Path, name: &str) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(history.join(name))
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    found.sort();
    found
}

fn run_json(folder: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(folder.join("run.json")).unwrap()).unwrap()
}

#[test]
fn a_run_is_recorded_and_compared_with_the_one_before() {
    let dir = temp_dir();
    let notebook = counting(&dir, "count.pnb", None);
    let history = dir.join("runs");
    let history_arg = history.display().to_string();
    let run = |n: &str, keep: &str| {
        main(&[
            "pintaildb-notebook",
            &notebook,
            "--run",
            "--set",
            n,
            "--history",
            &history_arg,
            "--keep",
            keep,
        ])
    };
    assert_eq!(run("n=3", "5"), 0);
    let first = runs(&history, "count");
    assert_eq!(first.len(), 1);
    let record = run_json(&first[0]);
    assert_eq!(record["status"], "ok");
    assert_eq!(record["notebook"], "count.pnb");
    assert_eq!(record["inputs"]["n"], "3");
    assert_eq!(record["cells"][0]["rows"], 3);
    assert_eq!(record["cells"][0]["snapshot"], "cell-2.csv");
    assert_eq!(
        std::fs::read_to_string(first[0].join("cell-2.csv")).unwrap(),
        "x\n0\n1\n2\n"
    );
    assert!(
        std::fs::read_to_string(first[0].join("report.html"))
            .unwrap()
            .contains("<title>count</title>")
    );
    assert!(record.get("before").is_none());

    // one more row: cell 2 changed, cell 3 did not
    assert_eq!(run("n=4", "5"), 0);
    let second = runs(&history, "count");
    assert_eq!(second.len(), 2);
    let record = run_json(&second[1]);
    assert_eq!(record["before"], first[0].file_name().unwrap().to_str().unwrap());
    assert_eq!(record["cells"][0]["changed"], true);
    assert!(record["cells"][1].get("changed").is_none());

    // only the newest run is kept
    assert_eq!(run("n=4", "1"), 0);
    let kept = runs(&history, "count");
    assert_eq!(kept.len(), 1);
    assert!(kept[0] > second[1]);
}

/// Answers each request with 200, and sends its body on.
fn listen() -> (String, mpsc::Receiver<Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut bytes = Vec::new();
            let mut buffer = [0u8; 4096];
            // the head, then as many bytes of body as it says
            let body = loop {
                let n = stream.read(&mut buffer).unwrap_or(0);
                if n == 0 {
                    break None;
                }
                bytes.extend_from_slice(&buffer[..n]);
                let text = String::from_utf8_lossy(&bytes).into_owned();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length: usize = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse().unwrap())
                        })
                        .unwrap_or(0);
                    if body.len() >= length {
                        assert!(head.starts_with("POST /hook HTTP/1.1"), "{head}");
                        break Some(body[..length].to_string());
                    }
                }
            };
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
            if let Some(body) = body {
                let _ = send.send(serde_json::from_str(&body).unwrap());
            }
        }
    });
    (url, receive)
}

#[test]
fn a_failed_run_calls_the_webhook_and_so_does_the_next_good_one() {
    let dir = temp_dir();
    let (url, calls) = listen();
    let history = dir.join("runs").display().to_string();
    let bad = json!({
        "format": "pintaildb-notebook/2",
        "database": ":memory:",
        "cells": [{ "id": "a", "kind": "sql", "source": ["SELECT 1"] }, { "id": "b", "kind": "sql", "source": ["SELECT nope"] }],
    });
    let notebook = write(&dir, "checks.pnb", bad.clone());
    let run = || {
        main(&[
            "pintaildb-notebook",
            &notebook,
            "--run",
            "--history",
            &history,
            "--webhook",
            &url,
        ])
    };
    assert_eq!(run(), 1);
    let call = calls.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
    assert_eq!(call["status"], "failed");
    assert_eq!(call["notebook"], "checks.pnb");
    assert_eq!(call["cell"], 2);
    assert!(
        call["text"]
            .as_str()
            .unwrap()
            .starts_with("PintailDB notebook checks.pnb failed at cell 2: "),
        "{call}"
    );
    assert!(call["error"].as_str().unwrap().contains("nope"), "{call}");
    assert!(call["run"].as_str().unwrap().contains("checks"), "{call}");

    // fixed: the run after a failed one says so
    let mut good = bad;
    good["cells"][1]["source"] = json!(["SELECT 2"]);
    write(&dir, "checks.pnb", good);
    assert_eq!(run(), 0);
    let call = calls.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
    assert_eq!(call["status"], "recovered");
    // and the one after that calls nothing
    assert_eq!(run(), 0);
    assert!(calls.recv_timeout(std::time::Duration::from_millis(500)).is_err());

    // a webhook that is no URL is refused before anything runs
    assert_eq!(
        main(&["pintaildb-notebook", &notebook, "--run", "--webhook", "ftp://x"]),
        1
    );
}

#[test]
fn schedule_runs_the_notebooks_due_at_a_minute() {
    let dir = temp_dir();
    counting(&dir, "six.pnb", Some("0 6 * * *"));
    counting(&dir, "seven.pnb", Some("0 7 * * *"));
    std::fs::create_dir_all(dir.join("team")).unwrap();
    counting(&dir.join("team"), "weekdays.pnb", Some("0 6 * * mon-fri"));
    counting(&dir, "none.pnb", None);
    counting(&dir, "wrong.pnb", Some("0 25 * * *"));
    let folder = dir.display().to_string();
    let tick = |at: &str| main(&["pintaildb-notebook", "schedule", &folder, "--tick", at]);
    // 2026-12-13 is a Sunday
    assert_eq!(tick("2026-12-13T06:00"), 0);
    let history = dir.join(".pintaildb-runs");
    assert_eq!(runs(&history, "six").len(), 1);
    assert_eq!(runs(&history, "seven").len(), 0);
    assert_eq!(runs(&history.join("team"), "weekdays").len(), 0);
    assert_eq!(tick("2026-12-14T06:00"), 0);
    assert_eq!(runs(&history, "six").len(), 2);
    assert_eq!(runs(&history.join("team"), "weekdays").len(), 1);
    // nothing is due at 06:01
    assert_eq!(tick("2026-12-14T06:01"), 0);
    assert_eq!(runs(&history, "six").len(), 2);
    assert!(!history.join("none").exists() && !history.join("wrong").exists());
    // the history is hidden from the notebook list
    assert_eq!(main(&["pintaildb-notebook", "schedule", &folder, "--list"]), 0);
    assert_eq!(
        main(&["pintaildb-notebook", "schedule", &folder, "--tick", "tomorrow"]),
        1
    );
}
