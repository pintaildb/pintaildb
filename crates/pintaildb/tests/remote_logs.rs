//! The log beside a database file on a server (`.wal`, and `.wal.checkpoint` of a checkpoint that was interrupted): a
//! server that refuses it has not said that there is none, so the database isn't opened without its newest changes.

use pintaildb::Database;
use pintaildb_httpfs::test_server::TestServer;
use std::path::{Path, PathBuf};

fn with(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_owned();
    path.push(suffix);
    path.into()
}

/// A database file and its logs, by the end of their names, with the rows 1, 2 and 3 in `t`.
type Files = Vec<(&'static str, Vec<u8>)>;

/// A file with row 1, whose log has the others; and one with the rows 1 and 2, the marker of a checkpoint that didn't
/// finish in its log, and row 3 in the second log, as the baseline leaves one that is killed.
fn databases(name: &str) -> (Files, Files) {
    let dir = std::env::temp_dir().join(format!("pintail-remote-logs-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("x.db");
    let read = |suffix: &str| std::fs::read(with(&path, suffix)).unwrap();
    // each from the same file, so that the logs have its identifier
    let run = |start: Option<&[u8]>, sql: &str, last_fails: bool| {
        if let Some(start) = start {
            let _ = std::fs::remove_file(with(&path, ".wal"));
            std::fs::write(&path, start).unwrap();
        }
        let database = Database::open(&path, false).unwrap();
        let mut connection = database.connect().unwrap();
        connection
            .query("SET checkpoint_threshold = '1TB'; PRAGMA disable_checkpoint_on_shutdown")
            .unwrap();
        connection.query(sql).unwrap();
        if last_fails {
            assert!(connection.query("CHECKPOINT").is_err());
        }
    };
    run(
        None,
        "CREATE TABLE t(i INTEGER); INSERT INTO t VALUES (1); CHECKPOINT",
        false,
    );
    let start = read("");
    run(Some(&start), "INSERT INTO t VALUES (2), (3)", false);
    let one = vec![("", start.clone()), (".wal", read(".wal"))];
    let stop = "INSERT INTO t VALUES (2); SET debug_checkpoint_abort = 'before_wal_finish'";
    run(Some(&start), stop, true);
    let (file, marked) = (read(""), read(".wal"));
    run(
        Some(&start),
        "INSERT INTO t VALUES (2); CHECKPOINT; INSERT INTO t VALUES (3)",
        false,
    );
    let two = vec![("", file), (".wal", marked), (".wal.checkpoint", read(".wal"))];
    let _ = std::fs::remove_dir_all(&dir);
    (one, two)
}

/// The rows of `t` in the database at `url`, attached with `options`, or read as a file where those are `None`.
fn rows(settings: &str, url: &str, options: Option<&str>) -> Result<String, String> {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query(settings).unwrap();
    let from = match options {
        Some(options) => {
            let attach = format!("ATTACH '{url}' AS r {options}");
            connection.query(&attach).map_err(|error| error.to_string())?;
            "r.t".to_string()
        }
        None => format!("read_pintaildb('{url}')"),
    };
    let result = connection
        .query(&format!("SELECT string_agg(i, ' ' ORDER BY i) FROM {from}"))
        .map_err(|error| error.to_string())?;
    Ok(result.value(0, 0).try_to_string().unwrap())
}

const REFUSALS: [&str; 6] = [
    "403 Forbidden",
    "401 Unauthorized",
    "429 Too Many Requests",
    "500 Internal Server Error",
    "503 Service Unavailable",
    // no answer
    "",
];

fn check(name: &str, prefix: impl Fn(&TestServer) -> String) {
    let server = TestServer::start();
    let settings = format!(
        "LOAD httpfs; SET http_retries = 0; SET http_timeout = 1; \
         CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'eu-west-1', \
         ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path')",
        server.port
    );
    let (one, two) = databases(name);
    for (file, files, log, without) in [("one", one, ".wal", "1"), ("two", two, ".wal.checkpoint", "1 2")] {
        for (suffix, data) in &files {
            server.put(&format!("bucket/{file}.db{suffix}"), data.clone());
        }
        let url = format!("{}bucket/{file}.db", prefix(&server));
        let path = format!("/bucket/{file}.db{log}");
        let refuse = |status| {
            server
                .behaviour
                .refuse_paths
                .lock()
                .unwrap()
                .insert(path.clone(), status)
        };
        for options in [Some(""), Some("(READ_ONLY)"), None] {
            server.behaviour.refuse_paths.lock().unwrap().clear();
            assert_eq!(rows(&settings, &url, options), Ok("1 2 3".into()), "{url} {options:?}");
            for status in REFUSALS {
                refuse(status);
                let error = rows(&settings, &url, options).expect_err(&format!("{url} {options:?} {status}"));
                let said = format!("Cannot open database \"{url}\": there may be a log \"{url}{log}\" with its newest");
                assert!(error.contains(&said), "{status}: {error}");
                if !status.is_empty() {
                    assert!(error.contains(&format!("(HTTP {} ", &status[..3])), "{status}: {error}");
                }
                assert_eq!(
                    error.contains("s3:ListBucket"),
                    status.starts_with("403"),
                    "{status}: {error}"
                );
            }
            // there is none
            refuse("404 Not Found");
            assert_eq!(rows(&settings, &url, options), Ok(without.into()), "{options:?}");
        }
    }
}

#[test]
fn a_log_that_an_http_server_refuses_is_an_error() {
    check("http", |server| server.url(""));
}

#[test]
fn a_log_that_s3_refuses_is_an_error() {
    check("s3", |_| "s3://".into());
}

#[test]
fn a_log_that_azure_refuses_is_an_error() {
    let server = pintaildb_azure::test_server::TestServer::start();
    let (one, _) = databases("azure");
    for (suffix, data) in &one {
        server.put("private", &format!("x.db{suffix}"), data.clone());
    }
    let settings = format!(
        "LOAD azure; SET http_retries = 0; CREATE SECRET s (TYPE azure, CONNECTION_STRING '{}')",
        server.connection_string()
    );
    let url = "az://private/x.db";
    let read = |refusal: Option<(&'static str, &'static str)>| {
        let refused = refusal.map(|refusal| ("private/x.db.wal".to_string(), refusal));
        server.state.lock().unwrap().refused = refused.into_iter().collect();
        rows(&settings, url, Some("(READ_ONLY)"))
    };
    assert_eq!(read(None), Ok("1 2 3".into()));
    let error = read(Some(("503 The server is busy.", "ServerBusy"))).unwrap_err();
    assert!(
        error.contains("there may be a log \"az://private/x.db.wal\""),
        "{error}"
    );
    assert!(error.contains("ServerBusy"), "{error}");
    let error = read(Some(("403 Forbidden", "AuthorizationFailure"))).unwrap_err();
    assert!(
        error.contains("there may be a log") && error.contains("AuthorizationFailure"),
        "{error}"
    );
    assert_eq!(read(Some(("404 Not Found", "BlobNotFound"))), Ok("1".into()));
}

/// The log of `a.db?token=x` is `a.db.wal?token=x`.
#[test]
fn the_log_of_an_address_with_parameters() {
    let server = TestServer::start();
    let token = "token=x%2Ey&v=1.2";
    *server.behaviour.token.lock().unwrap() = Some(token);
    let settings = "LOAD httpfs; SET http_retries = 0";
    let (one, two) = databases("parameters");
    for (file, files, log, without) in [("one", one, ".wal", "1"), ("two", two, ".wal.checkpoint", "1 2")] {
        for (suffix, data) in &files {
            server.put(&format!("{file}.db{suffix}"), data.clone());
        }
        let name = server.url(&format!("{file}.db"));
        let url = format!("{name}?{token}");
        let path = format!("/{file}.db{log}");
        let answer = |status: Option<&'static str>| {
            *server.behaviour.refuse_paths.lock().unwrap() =
                status.into_iter().map(|status| (path.clone(), status)).collect();
        };
        for options in [Some(""), Some("(READ_ONLY)"), None] {
            answer(None);
            assert_eq!(rows(settings, &url, options), Ok("1 2 3".into()), "{url} {options:?}");
            // there is no log
            answer(Some("404 Not Found"));
            assert_eq!(rows(settings, &url, options), Ok(without.into()), "{options:?}");
            // the signature of a link is for the file alone, so S3 refuses the log; and the token isn't said again
            answer(Some("403 Forbidden"));
            let error = rows(settings, &url, options).unwrap_err();
            let said = format!("Cannot open database \"{name}\": there may be a log \"{name}{log}\" with its newest");
            assert!(error.contains(&said) && error.contains("for a signed link"), "{error}");
        }
    }
}

/// With external access off, the address of the database in `allowed_paths` is enough for its log.
#[test]
fn the_log_of_an_allowed_address() {
    let server = TestServer::start();
    *server.behaviour.token.lock().unwrap() = Some("token=x");
    for (suffix, data) in &databases("allowed").0 {
        server.put(&format!("a.db{suffix}"), data.clone());
    }
    let url = format!("{}?token=x", server.url("a.db"));
    let settings = |allowed: &str| {
        format!(
            "LOAD httpfs; SET http_retries = 0; SET allow_persistent_secrets = false; \
             SET allowed_paths = ['{allowed}']; SET enable_external_access = false"
        )
    };
    let options = Some("(READ_ONLY)");
    assert_eq!(rows(&settings(&url), &url, options), Ok("1 2 3".into()));
    let error = rows(&settings("/none"), &url, options).unwrap_err();
    assert!(error.contains("disabled by configuration"), "{error}");
}

/// In an `s3://` address a question mark is part of the name, unless the setting for parameters is on.
#[test]
fn the_log_of_an_s3_address_with_a_question_mark() {
    let server = TestServer::start();
    let (one, _) = databases("s3-parameters");
    for (suffix, data) in &one {
        server.put(&format!("bucket/x.db{suffix}"), data.clone());
        server.put(&format!("bucket/a?b.db{suffix}"), data.clone());
    }
    let endpoint = format!("127.0.0.1:{}", server.port);
    let settings = format!(
        "LOAD httpfs; SET http_retries = 0; SET s3_endpoint = '{endpoint}'; SET s3_use_ssl = false; \
         SET s3_url_style = 'path'"
    );
    let options = Some("(READ_ONLY)");
    assert_eq!(rows(&settings, "s3://bucket/a?b.db", options), Ok("1 2 3".into()));
    let settings = "LOAD httpfs; SET http_retries = 0; SET s3_enable_deprecated_url_parameters = true";
    let url = format!("s3://bucket/x.db?s3_endpoint={endpoint}&s3_use_ssl=false&s3_url_style=path");
    assert_eq!(rows(settings, &url, options), Ok("1 2 3".into()));
}

/// A question mark in the name of a local file belongs to the name: its log is where it always was.
#[cfg(unix)]
#[test]
fn the_log_of_a_local_file_with_a_question_mark() {
    let dir = std::env::temp_dir().join(format!("pintail-remote-logs-question-mark-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("a?b.db");
    for (suffix, data) in &databases("local").0 {
        std::fs::write(with(&path, suffix), data).unwrap();
    }
    assert_eq!(
        rows("", path.to_str().unwrap(), Some("(READ_ONLY)")),
        Ok("1 2 3".into())
    );
    let _ = std::fs::remove_dir_all(&dir);
}
