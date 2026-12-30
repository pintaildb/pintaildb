//! `http://` files read with SQL (docs/OBJECT_STORAGE_DESIGN.md, 4c): Parquet with range requests, CSV and JSON
//! whole, from a server of the test's own (`pintaildb_httpfs::test_server`); the `http_*` settings, which load httpfs as C++ autoloads it;
//! C++'s errors for a missing file and for a `*` in a URL; over TLS, the certificate checks (`ca_cert_file`,
//! `enable_curl_server_cert_verification`, a secret's `verify_ssl`).

use pintaildb::Database;
use pintaildb_httpfs::test_server::TestServer;
use std::sync::atomic::Ordering;

fn text(connection: &mut pintaildb::Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.value(0, 0).try_to_string().unwrap()
}

#[test]
fn reads_parquet_csv_and_json_over_http() {
    let dir = std::env::temp_dir().join(format!("pintail-httpfs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let local = dir.to_str().unwrap();
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "SET threads = 4; \
             COPY (SELECT range AS i, range % 7 AS g, repeat('x', 50) AS pad FROM range(200000)) \
                 TO '{local}/t.parquet' (ROW_GROUP_SIZE 20000); \
             COPY (SELECT range AS i FROM range(1000)) TO '{local}/t.csv'; \
             COPY (SELECT range AS i FROM range(1000)) TO '{local}/t.json'"
        ))
        .unwrap();
    let server = TestServer::start();
    for name in ["t.parquet", "t.csv", "t.json"] {
        server.put(name, std::fs::read(dir.join(name)).unwrap());
    }
    let parquet = server.url("t.parquet");
    let size = std::fs::metadata(dir.join("t.parquet")).unwrap().len() as usize;

    assert_eq!(
        text(&mut connection, &format!("SELECT sum(i) FROM '{parquet}'")),
        "19999900000"
    );
    // the parts of the file a query needs, not all of it: the footer (read ahead up to 256 KiB, as C++ does) and the
    // columns of the one row group the filter keeps
    server.behaviour.body_bytes.store(0, Ordering::SeqCst);
    assert_eq!(
        text(
            &mut connection,
            &format!("SELECT max(g) FROM read_parquet('{parquet}') WHERE i < 100")
        ),
        "6"
    );
    let read = server.behaviour.body_bytes.load(Ordering::SeqCst);
    assert!(read < size / 3, "read {read} bytes of {size}");
    assert_eq!(
        text(
            &mut connection,
            &format!("SELECT count(*) FROM parquet_metadata('{parquet}')")
        ),
        "30"
    );
    assert_eq!(
        text(
            &mut connection,
            &format!("SELECT sum(i) FROM '{}'", server.url("t.csv"))
        ),
        "499500"
    );
    assert_eq!(
        text(
            &mut connection,
            &format!("SELECT sum(i) FROM read_json('{}')", server.url("t.json"))
        ),
        "499500"
    );

    // C++'s errors
    let missing = server.url("missing.parquet");
    let error = connection
        .query(&format!("SELECT * FROM read_parquet('{missing}')"))
        .err()
        .unwrap();
    assert!(
        error
            .to_string()
            .contains(&format!("HTTP HEAD error on '{missing}' (HTTP 404 Not Found)")),
        "{error}"
    );
    let error = connection
        .query(&format!("SELECT * FROM read_parquet('{}')", server.url("*.parquet")))
        .err()
        .unwrap();
    assert!(
        error
            .to_string()
            .contains("Globs (`*`) for generic HTTP file is are not supported"),
        "{error}"
    );

    // the settings, once the extension is loaded, reach the requests: a failing server is tried http_retries times
    connection
        .query("LOAD httpfs; SET http_retries = 0; SET http_retry_wait_ms = 1")
        .unwrap();
    assert_eq!(text(&mut connection, "SELECT current_setting('http_retries')"), "0");
    // without retries, a few failures (the size probe, the HEAD and the ranged GET it falls back to) fail the query
    server.behaviour.fail_next.store(4, Ordering::SeqCst);
    let error = connection
        .query(&format!("SELECT count(*) FROM '{}'", server.url("t.csv")))
        .err()
        .unwrap();
    assert!(error.to_string().contains("HTTP 503 Service Unavailable"), "{error}");
    server.behaviour.fail_next.store(0, Ordering::SeqCst);
    connection.query("SET http_retries = 3").unwrap();
    server.behaviour.fail_next.store(2, Ordering::SeqCst);
    assert_eq!(
        text(
            &mut connection,
            &format!("SELECT count(*) FROM '{}'", server.url("t.csv"))
        ),
        "1000"
    );

    // a disabled HTTP file system reads nothing
    connection.query("SET disabled_filesystems = 'HTTPFileSystem'").unwrap();
    let error = connection
        .query(&format!("SELECT count(*) FROM '{parquet}'"))
        .err()
        .unwrap();
    assert!(
        error
            .to_string()
            .contains("File system HTTPFileSystem has been disabled by configuration"),
        "{error}"
    );
    drop((connection, database));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_http_setting_loads_httpfs() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("SET http_timeout = 5").unwrap();
    assert_eq!(text(&mut connection, "SELECT current_setting('http_timeout')"), "5");
    connection.query("RESET http_retries").unwrap();
    assert_eq!(text(&mut connection, "SELECT current_setting('http_retries')"), "3");
}

fn error(connection: &mut pintaildb::Connection, sql: &str) -> String {
    connection
        .query(sql)
        .err()
        .unwrap_or_else(|| panic!("{sql} ran"))
        .to_string()
}

#[test]
fn https_checks_certificates_as_the_settings_and_secrets_say() {
    let server = TestServer::start_tls();
    server.put("t.csv", b"i\n1\n2\n3\n".to_vec());
    let url = server.url("t.csv");
    let query = format!("SELECT sum(i) FROM '{url}'");
    let dir = std::env::temp_dir().join(format!("pintail-https-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ca = dir.join("ca.pem");
    std::fs::write(&ca, pintaildb_httpfs::test_server::TEST_CA_PEM).unwrap();
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // an unknown issuer is an IO error that names SSL
    let message = error(&mut connection, &query);
    assert!(message.contains("IO Error") && message.contains("SSL"), "{message}");
    // `ca_cert_file`: not NULL, made absolute, and trusted in place of the default roots
    let message = error(&mut connection, "SET ca_cert_file = NULL");
    assert!(
        message.contains("NULL is not a valid option for ca_cert_file"),
        "{message}"
    );
    connection.query("SET ca_cert_file = 'README.md'").unwrap();
    let current = text(&mut connection, "SELECT current_setting('ca_cert_file')");
    assert!(
        std::path::Path::new(&current).is_absolute() && current.ends_with("/README.md"),
        "{current}"
    );
    connection.query("SET ca_cert_file = ''").unwrap();
    assert_eq!(text(&mut connection, "SELECT current_setting('ca_cert_file')"), "");
    connection
        .query(&format!("SET ca_cert_file = '{}'", ca.display()))
        .unwrap();
    assert_eq!(text(&mut connection, &query), "6");
    connection.query("RESET ca_cert_file").unwrap();
    assert!(connection.query(&query).is_err());
    // `enable_curl_server_cert_verification = false`: any certificate
    connection
        .query("SET enable_curl_server_cert_verification = false")
        .unwrap();
    assert_eq!(text(&mut connection, &query), "6");
    connection.query("RESET enable_curl_server_cert_verification").unwrap();
    // an HTTP secret's `verify_ssl` overrides the setting, for the URLs in its scope
    connection
        .query(&format!(
            "CREATE SECRET h (TYPE http, VERIFY_SSL false, SCOPE 'https://127.0.0.1:{}')",
            server.port
        ))
        .unwrap();
    assert_eq!(text(&mut connection, &query), "6");
    connection
        .query("SET enable_curl_server_cert_verification = false")
        .unwrap();
    connection
        .query(&format!(
            "CREATE OR REPLACE SECRET h (TYPE http, VERIFY_SSL true, SCOPE 'https://127.0.0.1:{}')",
            server.port
        ))
        .unwrap();
    assert!(connection.query(&query).is_err());
    connection.query("DROP SECRET h").unwrap();
    assert_eq!(text(&mut connection, &query), "6");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_s3_secret_s_verify_ssl_reaches_its_requests() {
    let server = TestServer::start_tls();
    *server.behaviour.credentials.lock().unwrap() = Some(pintaildb_httpfs::test_server::S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "eu-west-1".into(),
    });
    server.put("bucket/t.csv", b"i\n4\n5\n".to_vec());
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let secret = |verify: bool| {
        format!(
            "CREATE OR REPLACE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'eu-west-1', \
             ENDPOINT '127.0.0.1:{}', URL_STYLE 'path', VERIFY_SSL {verify})",
            server.port
        )
    };
    let query = "SELECT sum(i) FROM 's3://bucket/t.csv'";
    connection.query(&secret(true)).unwrap();
    let message = error(&mut connection, query);
    assert!(message.contains("SSL"), "{message}");
    connection.query(&secret(false)).unwrap();
    assert_eq!(text(&mut connection, query), "9");
}

/// The headers of the requests `server` got since the last call with `method`, as the server saw them.
fn take_requests(server: &TestServer, method: &str) -> Vec<Vec<(String, String)>> {
    let mut requests = server.behaviour.requests.lock().unwrap();
    let taken = requests
        .iter()
        .filter(|(m, _)| m == method)
        .map(|(_, headers)| headers.clone())
        .collect();
    requests.clear();
    taken
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

#[test]
fn extra_http_headers_go_with_every_request() {
    let server = TestServer::start();
    server.put("t.csv", b"i\n1\n2\n".to_vec());
    let url = server.url("t.csv");
    let query = format!("SELECT sum(i) FROM '{url}'");
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("LOAD httpfs").unwrap();
    // every query reads the file from the server, not from the external file cache
    connection.query("SET enable_external_file_cache = false").unwrap();
    assert_eq!(
        text(&mut connection, "SELECT current_setting('extra_http_headers')::VARCHAR"),
        "{}"
    );
    connection
        .query("SET extra_http_headers = MAP {'X-Setting-One': 'one', 'X-Setting-Two': 'two'}")
        .unwrap();
    assert_eq!(text(&mut connection, &query), "3");
    let heads = take_requests(&server, "HEAD");
    assert!(!heads.is_empty());
    for head in &heads {
        assert_eq!(header(head, "x-setting-one"), Some("one"));
    }
    // the setting is the database's: another connection sends it too
    let mut other = database.connect().unwrap();
    connection
        .query("SET extra_http_headers = MAP {'X-Setting-One': 'one', 'X-Setting-Two': 'two'}")
        .unwrap();
    assert_eq!(text(&mut other, &query), "3");
    let gets = take_requests(&server, "GET");
    assert!(!gets.is_empty());
    for get in &gets {
        assert_eq!(header(get, "x-setting-one"), Some("one"));
        assert_eq!(header(get, "x-setting-two"), Some("two"));
    }
    // an HTTP secret's headers go over the setting's, a header at a time
    connection
        .query("CREATE SECRET h (TYPE http, EXTRA_HTTP_HEADERS MAP {'X-Setting-One': 'secret'})")
        .unwrap();
    assert_eq!(text(&mut connection, &query), "3");
    for get in &take_requests(&server, "GET") {
        assert_eq!(header(get, "x-setting-one"), Some("secret"));
        assert_eq!(header(get, "x-setting-two"), Some("two"));
    }
    connection.query("DROP SECRET h").unwrap();
    // SET replaces the map; map_concat adds to it
    connection
        .query("SET extra_http_headers = map_concat(current_setting('extra_http_headers'), MAP {'X-Setting-Three': 'three'})")
        .unwrap();
    assert_eq!(
        text(
            &mut connection,
            "SELECT current_setting('extra_http_headers')['X-Setting-One'] || current_setting('extra_http_headers')['X-Setting-Three']"
        ),
        "onethree"
    );
    // NULL is refused, as a whole and as a value, and a secret's NULL value fails its reads
    let message = error(&mut connection, "SET extra_http_headers = NULL");
    assert!(
        message.contains("NULL is not a valid option for extra_http_headers"),
        "{message}"
    );
    let message = error(&mut connection, "SET extra_http_headers = MAP {'X-Setting-Null': NULL}");
    assert!(
        message.contains("extra_http_headers value for \"X-Setting-Null\" must not be NULL"),
        "{message}"
    );
    connection
        .query("CREATE SECRET n (TYPE http, EXTRA_HTTP_HEADERS MAP {'X-Secret-Null': NULL})")
        .unwrap();
    let message = error(&mut connection, &query);
    assert!(
        message.contains("extra_http_headers value for \"X-Secret-Null\" must not be NULL"),
        "{message}"
    );
}

/// The `Authorization` of every request `server` got since the last call; there must be some, with a HEAD and a GET.
fn take_authorizations(server: &TestServer) -> Vec<Option<String>> {
    let requests = std::mem::take(&mut *server.behaviour.requests.lock().unwrap());
    for method in ["HEAD", "GET"] {
        assert!(requests.iter().any(|(m, _)| m == method), "no {method}: {requests:?}");
    }
    for (_, headers) in &requests {
        let sent = headers.iter().filter(|(name, _)| name == "authorization");
        assert!(sent.count() <= 1, "more than one: {headers:?}");
    }
    let mut seen: Vec<_> = requests
        .iter()
        .map(|(_, headers)| header(headers, "authorization").map(str::to_string))
        .collect();
    seen.dedup();
    seen
}

/// A connection that asks the server for a file in every query.
fn uncached(database: &Database) -> pintaildb::Connection {
    let mut connection = database.connect().unwrap();
    connection
        .query("LOAD httpfs; SET enable_external_file_cache = false; SET enable_http_metadata_cache = false")
        .unwrap();
    connection
}

#[test]
fn a_bearer_token_goes_with_every_request_of_its_scope() {
    let (server, other) = (TestServer::start(), TestServer::start());
    let database = Database::open_in_memory().unwrap();
    let mut connection = uncached(&database);
    let folder = std::env::temp_dir().join(format!("pintail-bearer-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("t.parquet");
    connection
        .query(&format!(
            "COPY (SELECT range AS i, repeat('x', 50) || range AS pad FROM range(100000)) TO '{}' (ROW_GROUP_SIZE 20000)",
            file.display()
        ))
        .unwrap();
    for server in [&server, &other] {
        server.put("t.csv", b"i\n1\n2\n".to_vec());
        server.put("t.parquet", std::fs::read(&file).unwrap());
    }
    std::fs::remove_dir_all(&folder).unwrap();
    let csv = |server: &TestServer| format!("SELECT sum(i) FROM '{}'", server.url("t.csv"));
    let token = |token: &str| Some(format!("Bearer {token}"));
    for provider in ["config", "env"] {
        connection
            .query(&format!(
                "CREATE OR REPLACE SECRET h (TYPE http, PROVIDER {provider}, BEARER_TOKEN 'token-{provider}', \
                 SCOPE 'http://127.0.0.1:{}')",
                server.port
            ))
            .unwrap();
        assert_eq!(text(&mut connection, &csv(&server)), "3");
        assert_eq!(take_authorizations(&server), [token(&format!("token-{provider}"))]);
    }
    // ranges, and a file downloaded whole
    let parquet = format!("SELECT sum(i) FROM '{}'", server.url("t.parquet"));
    assert_eq!(text(&mut connection, &parquet), "4999950000");
    assert_eq!(take_authorizations(&server), [token("token-env")]);
    connection.query("SET force_download = true").unwrap();
    assert_eq!(text(&mut connection, &parquet), "4999950000");
    for get in take_requests(&server, "GET") {
        assert_eq!(header(&get, "authorization"), Some("Bearer token-env"));
        assert_eq!(header(&get, "range"), None);
    }
    connection.query("RESET force_download").unwrap();
    // a server that refuses HEAD is asked with a GET instead
    server.behaviour.refuse_head.store(true, Ordering::SeqCst);
    assert_eq!(text(&mut connection, &csv(&server)), "3");
    assert_eq!(take_authorizations(&server), [token("token-env")]);
    server.behaviour.refuse_head.store(false, Ordering::SeqCst);
    // a server the scope does not cover
    assert_eq!(text(&mut connection, &csv(&other)), "3");
    assert_eq!(take_authorizations(&other), [None]);
    // nor one whose address starts with the text of the scope
    let disguised = format!(
        "SELECT sum(i) FROM 'http://127.0.0.1:{}@127.0.0.1:{}/t.csv'",
        server.port, other.port
    );
    assert_eq!(text(&mut connection, &disguised), "3");
    assert_eq!(take_authorizations(&other), [None]);
    // a folder of the server
    server.put("private/t.csv", b"i\n1\n2\n".to_vec());
    connection
        .query(&format!(
            "CREATE OR REPLACE SECRET h (TYPE http, BEARER_TOKEN 'folder', SCOPE 'http://127.0.0.1:{}/private/')",
            server.port
        ))
        .unwrap();
    let private = format!("SELECT sum(i) FROM '{}'", server.url("private/t.csv"));
    assert_eq!(text(&mut connection, &private), "3");
    assert_eq!(take_authorizations(&server), [token("folder")]);
    assert_eq!(text(&mut connection, &csv(&server)), "3");
    assert_eq!(take_authorizations(&server), [None]);
    // other secrets do not send one: an empty token, and a secret without
    for options in ["BEARER_TOKEN ''", "VERIFY_SSL true"] {
        connection
            .query(&format!("CREATE OR REPLACE SECRET h (TYPE http, {options})"))
            .unwrap();
        assert_eq!(text(&mut connection, &csv(&server)), "3");
        assert_eq!(take_authorizations(&server), [None], "{options}");
    }
}

#[test]
fn a_configured_authorization_goes_over_a_bearer_token() {
    let server = TestServer::start();
    server.put("t.csv", b"i\n1\n2\n".to_vec());
    let query = format!("SELECT sum(i) FROM '{}'", server.url("t.csv"));
    let database = Database::open_in_memory().unwrap();
    let mut connection = uncached(&database);
    let secret = |more: &str| format!("CREATE OR REPLACE SECRET h (TYPE http, BEARER_TOKEN 'token'{more})");
    connection
        .query(&secret(
            ", EXTRA_HTTP_HEADERS MAP {'authorization': 'Basic abc', 'X-One': '1'}",
        ))
        .unwrap();
    assert_eq!(text(&mut connection, &query), "3");
    assert_eq!(take_authorizations(&server), [Some("Basic abc".to_string())]);
    connection
        .query(&secret(", EXTRA_HTTP_HEADERS MAP {'X-One': '1'}"))
        .unwrap();
    assert_eq!(text(&mut connection, &query), "3");
    assert_eq!(take_authorizations(&server), [Some("Bearer token".to_string())]);
    // the setting's, too
    connection
        .query("SET extra_http_headers = MAP {'Authorization': 'Basic def'}")
        .unwrap();
    assert_eq!(text(&mut connection, &query), "3");
    assert_eq!(take_authorizations(&server), [Some("Basic def".to_string())]);
}

#[test]
fn a_redirect_to_another_server_takes_no_token_along() {
    let (server, other) = (TestServer::start(), TestServer::start());
    for server in [&server, &other] {
        server.put("t.csv", b"i\n1\n2\n".to_vec());
    }
    {
        let mut redirects = server.behaviour.redirects.lock().unwrap();
        redirects.insert("/here.csv".into(), "/t.csv".into());
        redirects.insert("/there.csv".into(), other.url("t.csv"));
        redirects.insert("/bare.csv".into(), format!("//127.0.0.1:{}/t.csv", other.port));
    }
    let database = Database::open_in_memory().unwrap();
    let mut connection = uncached(&database);
    // for every server, the one it is redirected to too
    connection
        .query("CREATE SECRET h (TYPE http, BEARER_TOKEN 'token')")
        .unwrap();
    for (name, there) in [("here.csv", false), ("there.csv", true), ("bare.csv", true)] {
        let sql = format!("SELECT sum(i) FROM '{}'", server.url(name));
        assert_eq!(text(&mut connection, &sql), "3", "{name}");
        assert_eq!(
            take_authorizations(&server),
            [Some("Bearer token".to_string())],
            "{name}"
        );
        if there {
            assert_eq!(take_authorizations(&other), [None]);
        }
    }
}

#[test]
fn a_redirect_from_https_to_http_takes_no_token_along() {
    let (secure, plain) = (TestServer::start_tls(), TestServer::start());
    plain.put("t.csv", b"i\n1\n2\n".to_vec());
    let mut redirects = secure.behaviour.redirects.lock().unwrap();
    redirects.insert("/t.csv".into(), plain.url("t.csv"));
    drop(redirects);
    let database = Database::open_in_memory().unwrap();
    let mut connection = uncached(&database);
    // for every server, the one it is redirected to too
    connection
        .query("CREATE SECRET h (TYPE http, BEARER_TOKEN 'token', VERIFY_SSL false)")
        .unwrap();
    let query = format!("SELECT sum(i) FROM '{}'", secure.url("t.csv"));
    assert_eq!(text(&mut connection, &query), "3");
    assert_eq!(take_authorizations(&secure), [Some("Bearer token".to_string())]);
    assert_eq!(take_authorizations(&plain), [None]);
}

/// Every value of the result of `sql`, a line each; there must be some.
fn everything(connection: &mut pintaildb::Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut shown = String::new();
    for row in 0..result.row_count() {
        for column in 0..result.column_count() {
            let value = result
                .try_value(column, row)
                .unwrap_or_else(|e| panic!("{sql}: row {row}, column {column}: {e}"));
            if !value.is_null() {
                shown += &value.try_to_string().unwrap_or_else(|e| panic!("{sql}: {e}"));
                shown.push('\n');
            }
        }
    }
    assert!(!shown.is_empty(), "{sql}: nothing");
    shown
}

#[test]
fn a_bearer_token_is_not_shown() {
    const TOKEN: &str = "hidden-token";
    let server = TestServer::start();
    server.put("t.csv", b"i\n1\n2\n".to_vec());
    let url = server.url("t.csv");
    let query = format!("SELECT sum(i) FROM '{url}'");
    let logs = "SELECT message FROM pintaildb_logs WHERE type = 'HTTP'";
    let database = Database::open_in_memory().unwrap();
    let mut connection = uncached(&database);
    connection
        .query("CALL enable_logging('HTTP'); SET redact_http_logs = false; SET allow_unredacted_secrets = true")
        .unwrap();
    // the same text where it may be seen, a header of the setting: the search of the log finds it
    connection
        .query(&format!(
            "SET extra_http_headers = MAP {{'Authorization': 'Bearer {TOKEN}'}}"
        ))
        .unwrap();
    assert_eq!(text(&mut connection, &query), "3");
    let shown = everything(&mut connection, logs);
    assert!(shown.contains(TOKEN), "{shown}");
    connection
        .query("RESET extra_http_headers; CALL truncate_pintaildb_logs()")
        .unwrap();
    take_authorizations(&server);
    // as the token of a secret
    connection
        .query(&format!("CREATE SECRET h (TYPE http, BEARER_TOKEN '{TOKEN}')"))
        .unwrap();
    assert_eq!(text(&mut connection, &query), "3");
    assert_eq!(take_authorizations(&server), [Some(format!("Bearer {TOKEN}"))]);
    // who may see secrets and asks to does, which shows that the search of them finds it
    let shown = everything(&mut connection, "FROM pintaildb_secrets(redact=false)");
    assert!(shown.contains(TOKEN), "{shown}");
    for (sql, has) in [
        (logs.to_string(), "Authorization=redacted"),
        ("FROM pintaildb_secrets()".to_string(), "bearer_token=redacted"),
        (format!("EXPLAIN {query}"), "READ_CSV"),
        (format!("EXPLAIN ANALYZE {query}"), "READ_CSV"),
    ] {
        let shown = everything(&mut connection, &sql);
        assert!(shown.contains(has), "{sql}: {shown}");
        assert!(!shown.contains(TOKEN), "{sql}: {shown}");
    }
    // a refused request, and a token that cannot be a header
    connection.query("SET http_retries = 0").unwrap();
    let paths = &server.behaviour.refuse_paths;
    paths.lock().unwrap().insert("/t.csv".into(), "401 Unauthorized");
    let refused = error(&mut connection, &query);
    assert!(refused.contains("401") && !refused.contains(TOKEN), "{refused}");
    connection
        .query(&format!(
            "CREATE OR REPLACE SECRET h (TYPE http, BEARER_TOKEN '{TOKEN}' || chr(10))"
        ))
        .unwrap();
    let invalid = error(&mut connection, &query);
    assert!(
        invalid.contains("failed to parse header value") && !invalid.contains(TOKEN),
        "{invalid}"
    );
}

#[test]
fn extra_http_headers_on_s3_are_signed_and_may_not_take_httpfs_s_own() {
    let server = TestServer::start();
    *server.behaviour.credentials.lock().unwrap() = Some(pintaildb_httpfs::test_server::S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "eu-west-1".into(),
    });
    server.put("bucket/t.csv", b"i\n4\n5\n".to_vec());
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let secret = |headers: &str| {
        format!(
            "CREATE OR REPLACE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'eu-west-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path'{headers})",
            server.port
        )
    };
    let query = "SELECT sum(i) FROM 's3://bucket/t.csv'";
    connection.query(&secret("")).unwrap();
    connection
        .query("SET extra_http_headers = MAP {'X-Amz-Meta-Layer': 'a  setting', 'X-Trace': 't'}")
        .unwrap();
    // the server checks the signature, which covers x-amz-meta-layer
    assert_eq!(text(&mut connection, query), "9");
    let gets = take_requests(&server, "GET");
    assert!(!gets.is_empty());
    for get in &gets {
        assert_eq!(header(get, "x-amz-meta-layer"), Some("a  setting"));
        assert_eq!(header(get, "x-trace"), Some("t"));
        let authorization = header(get, "authorization").unwrap();
        assert!(authorization.contains(";x-amz-meta-layer,"), "{authorization}");
    }
    // a secret's header of the same name but another case is two headers that differ only by case
    connection
        .query(&secret(", EXTRA_HTTP_HEADERS MAP {'x-amz-meta-layer': 'secret'}"))
        .unwrap();
    let message = error(&mut connection, query);
    assert!(
        message.contains("Configured S3 headers \"X-Amz-Meta-Layer\" and \"x-amz-meta-layer\" differ only by case"),
        "{message}"
    );
    connection.query(&secret("")).unwrap();
    // a header HTTPFS sets itself is refused, before any request
    take_requests(&server, "GET");
    connection
        .query("SET extra_http_headers = MAP {'authorization': 'mine'}")
        .unwrap();
    let message = error(&mut connection, query);
    assert!(
        message.contains("Configured S3 header \"authorization\" conflicts with HTTPFS-owned header \"Authorization\""),
        "{message}"
    );
    assert!(server.behaviour.requests.lock().unwrap().is_empty());
}

#[test]
fn requests_go_through_the_http_proxy() {
    use pintaildb_httpfs::test_server::TestProxy;
    let server = TestServer::start();
    server.put("t.csv", b"i\n1\n2\n".to_vec());
    let url = server.url("t.csv");
    let query = format!("SELECT sum(i) FROM '{url}'");
    let proxy = TestProxy::start();
    let seen = |proxy: &TestProxy| std::mem::take(&mut *proxy.requests.lock().unwrap());
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // a connection a request at a time, for the proxy to see each
    connection
        .query("SET http_retries = 0; SET http_keep_alive = false")
        .unwrap();
    // plain HTTP: to the proxy, in absolute form
    connection
        .query(&format!("SET http_proxy = '{}'", proxy.address()))
        .unwrap();
    assert_eq!(text(&mut connection, &query), "3");
    let heads = seen(&proxy);
    assert!(
        heads
            .iter()
            .any(|head| head.starts_with(&format!("HEAD {url} HTTP/1.1"))),
        "{heads:?}"
    );
    // a proxy that wants credentials: refused without them, with the setting's, Basic
    *proxy.credentials.lock().unwrap() = Some("user:pass".to_string());
    let message = error(&mut connection, &query);
    assert!(message.contains("407"), "{message}");
    connection
        .query("SET http_proxy_username = 'user'; SET http_proxy_password = 'pass'")
        .unwrap();
    assert_eq!(text(&mut connection, &query), "3");
    // HTTPS: a CONNECT tunnel, the TLS inside it
    let tls = TestServer::start_tls();
    tls.put("t.csv", b"i\n4\n".to_vec());
    connection
        .query("SET enable_curl_server_cert_verification = false")
        .unwrap();
    seen(&proxy);
    assert_eq!(
        text(&mut connection, &format!("SELECT sum(i) FROM '{}'", tls.url("t.csv"))),
        "4"
    );
    let heads = seen(&proxy);
    assert!(
        heads
            .iter()
            .any(|head| head.starts_with(&format!("CONNECT 127.0.0.1:{} HTTP/1.1", tls.port))),
        "{heads:?}"
    );
    assert!(
        heads.iter().all(|head| head.contains("Proxy-Authorization: Basic")),
        "{heads:?}"
    );
    // a secret's proxy and credentials, in place of the settings'
    connection
        .query("RESET http_proxy; RESET http_proxy_username; RESET http_proxy_password")
        .unwrap();
    let other = TestProxy::start();
    *other.credentials.lock().unwrap() = Some("s:t".to_string());
    connection
        .query(&format!(
            "CREATE SECRET p (TYPE http, HTTP_PROXY 'http://{}', HTTP_PROXY_USERNAME 's', HTTP_PROXY_PASSWORD 't')",
            other.address()
        ))
        .unwrap();
    assert_eq!(text(&mut connection, &query), "3");
    assert!(!seen(&other).is_empty());
    connection.query("DROP SECRET p").unwrap();
    // no proxy now: straight to the server
    assert_eq!(text(&mut connection, &query), "3");
    assert!(seen(&other).is_empty() && seen(&proxy).is_empty());
    // a proxy that does not parse
    connection.query("SET http_proxy = 'a:b:c'").unwrap();
    let message = error(&mut connection, &query);
    assert!(
        message.contains("Failed to parse http_proxy 'a:b:c' into a host and port"),
        "{message}"
    );
}

#[test]
fn s3_requests_go_through_a_secret_s_proxy() {
    use pintaildb_httpfs::test_server::TestProxy;
    let server = TestServer::start();
    *server.behaviour.credentials.lock().unwrap() = Some(pintaildb_httpfs::test_server::S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "eu-west-1".into(),
    });
    server.put("bucket/t.csv", b"i\n4\n5\n".to_vec());
    let proxy = TestProxy::start();
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'eu-west-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path', HTTP_PROXY '{}')",
            server.port,
            proxy.address()
        ))
        .unwrap();
    assert_eq!(text(&mut connection, "SELECT sum(i) FROM 's3://bucket/t.csv'"), "9");
    let heads = proxy.requests.lock().unwrap().clone();
    assert!(
        heads
            .iter()
            .any(|head| head.contains(&format!("http://127.0.0.1:{}/bucket/t.csv", server.port))),
        "{heads:?}"
    );
}

#[test]
fn requests_are_logged_with_their_headers_redacted() {
    let server = TestServer::start();
    server.put("t.csv", b"i\n1\n2\n".to_vec());
    let url = server.url("t.csv");
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(
            "CALL enable_logging('HTTP'); SET enable_http_metadata_cache = false; \
             SET extra_http_headers = MAP {'Authorization': 'Bearer secret', 'Accept': 'text/csv'}",
        )
        .unwrap();
    assert_eq!(
        text(&mut connection, &format!("SELECT sum(i) FROM read_csv('{url}?sig=x')")),
        "3"
    );
    let rows = |connection: &mut pintaildb::Connection, sql: &str| text(connection, sql);
    // every attempt is logged, a HEAD and the GETs, with their timings and the statuses' names
    assert_eq!(
        rows(
            &mut connection,
            "SELECT bool_and(request.duration_us // 1000 = request.duration_ms AND request.start_time IS NOT NULL) \
             AND bool_or(request.type = 'HEAD') AND bool_or(response.status = 'OK_200') \
             FROM pintaildb_logs_parsed('HTTP')"
        ),
        "true"
    );
    let header = "SELECT DISTINCT entry.value FROM pintaildb_logs_parsed('HTTP'), \
                  UNNEST(map_entries(request.headers)) AS headers(entry) WHERE entry.key = ";
    assert_eq!(rows(&mut connection, &format!("{header}'Authorization'")), "redacted");
    assert_eq!(rows(&mut connection, &format!("{header}'Accept'")), "text/csv");
    assert_eq!(
        rows(
            &mut connection,
            "SELECT DISTINCT request.url FROM pintaildb_logs_parsed('HTTP')"
        ),
        format!("{url}?redacted")
    );
    // without redaction, as sent
    connection
        .query("SET redact_http_logs = false; CALL truncate_pintaildb_logs()")
        .unwrap();
    assert_eq!(
        text(&mut connection, &format!("SELECT sum(i) FROM read_csv('{url}?sig=x')")),
        "3"
    );
    assert_eq!(
        rows(&mut connection, &format!("{header}'Authorization'")),
        "Bearer secret"
    );
    // a request that gets no answer: `INVALID`, once per attempt
    connection
        .query("CALL truncate_pintaildb_logs(); SET http_retries = 2; SET http_retry_wait_ms = 1")
        .unwrap();
    error(&mut connection, "FROM 'http://127.0.0.1:1/none.csv'");
    assert_eq!(
        rows(
            &mut connection,
            "SELECT count(*) || ' ' || bool_and(response.status = 'INVALID' AND response.reason IS NOT NULL) \
             FROM pintaildb_logs_parsed('HTTP') WHERE request.type = 'HEAD'"
        ),
        "3 true"
    );
}

#[test]
fn a_csv_file_is_asked_for_once() {
    let server = TestServer::start();
    server.put("t.csv", b"i\n1\n2\n".to_vec());
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query("SET enable_http_metadata_cache = false; SET http_retries = 0")
        .unwrap();
    let heads = |server: &TestServer| server.behaviour.heads.swap(0, Ordering::SeqCst);
    // a missing file: one HEAD, and the error of opening it
    heads(&server);
    let message = error(&mut connection, &format!("FROM '{}'", server.url("none.csv")));
    assert!(message.contains("404"), "{message}");
    assert_eq!(heads(&server), 1);
    // a file that is there: one HEAD too
    assert_eq!(
        text(
            &mut connection,
            &format!("SELECT sum(i) FROM '{}'", server.url("t.csv"))
        ),
        "3"
    );
    assert_eq!(heads(&server), 1);
}

#[test]
fn a_parquet_footer_is_asked_for_once() {
    let dir = std::env::temp_dir().join(format!("pintaildb-footer-requests-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let local = dir.display().to_string();
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // a small file, and one whose footer is longer than what is read ahead of it (16 KiB)
    let columns: Vec<String> = (0..400).map(|n| format!("i + {n} AS column_{n}")).collect();
    connection
        .query(&format!(
            "COPY (SELECT i FROM range(6000) t(i)) TO '{local}/small.parquet'; \
             COPY (SELECT {} FROM range(100) t(i)) TO '{local}/wide.parquet'",
            columns.join(", ")
        ))
        .unwrap();
    let server = TestServer::start();
    for name in ["small.parquet", "wide.parquet"] {
        server.put(name, std::fs::read(dir.join(name)).unwrap());
    }
    server.put("other.parquet", std::fs::read(dir.join("small.parquet")).unwrap());
    std::fs::remove_dir_all(&dir).unwrap();

    for (name, query, expected) in [
        ("small.parquet", "SELECT sum(i)", "17997000"),
        ("wide.parquet", "SELECT sum(column_399)", "44850"),
    ] {
        take_requests(&server, "GET");
        assert_eq!(
            text(&mut connection, &format!("{query} FROM '{}'", server.url(name))),
            expected
        );
        // the external file cache reads a file this small whole: nothing after asks for a part of it again
        let gets = take_requests(&server, "GET");
        let ranges: Vec<_> = gets.iter().map(|headers| header(headers, "range")).collect();
        assert_eq!(ranges.len(), 1, "{name}: {ranges:?}");
    }

    // without the cache, the read heads of the open file hold the small file's footer
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("SET enable_external_file_cache = false").unwrap();
    take_requests(&server, "GET");
    let url = server.url("other.parquet");
    assert_eq!(
        text(&mut connection, &format!("SELECT sum(i) FROM '{url}'")),
        "17997000"
    );
    let gets = take_requests(&server, "GET");
    let footers = gets
        .iter()
        .filter(|headers| {
            // a read of the last 8 bytes alone
            header(headers, "range").is_some_and(|range| {
                let (from, to) = range.trim_start_matches("bytes=").split_once('-').unwrap();
                to.parse::<u64>().unwrap() - from.parse::<u64>().unwrap() == 7
            })
        })
        .count();
    assert_eq!(footers, 0, "{gets:?}");
}

/// What is read of a remote Parquet file beside its columns (bloom filters, the page index, the footer for `strlen` and
/// the functions of its metadata) is read once, through the open file and the external file cache.
#[test]
fn parts_of_a_parquet_file_are_asked_for_once() {
    let dir = std::env::temp_dir().join(format!("pintaildb-parquet-requests-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let local = dir.display().to_string();
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "SET threads = 1; \
             COPY (SELECT (i * 7 % 2000) * 10 AS k, 'name' || (i * 13 % 500) AS s, hash(i) AS h \
                   FROM range(500000) t(i)) TO '{local}/bloom.parquet' (ROW_GROUP_SIZE 50000); \
             COPY (SELECT i AS a, hash(i)::VARCHAR AS b FROM range(200000) t(i)) \
                   TO '{local}/pages.parquet' (ROW_GROUP_SIZE 200000, WRITE_PAGE_INDEX true, DATA_PAGE_SIZE_LIMIT 20000); \
             COPY (SELECT {} FROM range(10000) t(i)) TO '{local}/wide.parquet' (ROW_GROUP_SIZE 2048)",
            (0..200).map(|c| format!("i + {c} AS c{c}")).collect::<Vec<_>>().join(", ")
        ))
        .unwrap();
    let server = TestServer::start();
    for name in ["bloom.parquet", "pages.parquet", "wide.parquet"] {
        server.put(name, std::fs::read(dir.join(name)).unwrap());
    }
    let groups = 10;
    assert_eq!(
        text(
            &mut connection,
            &format!(
                "SELECT count(*) FROM parquet_metadata('{local}/bloom.parquet') \
                 WHERE path_in_schema = 'k' AND bloom_filter_offset IS NOT NULL"
            )
        ),
        groups.to_string()
    );
    let pages: usize = text(
        &mut connection,
        &format!("SELECT count(*) FROM parquet_page_index('{local}/pages.parquet')"),
    )
    .parse()
    .unwrap();
    assert!(pages > 40, "{pages}");
    std::fs::remove_dir_all(&dir).unwrap();

    let (bloom, paged) = (server.url("bloom.parquet"), server.url("pages.parquet"));
    // the GETs of a query on a database that has cached nothing: no range of the file twice
    let requests = |sql: &str, cached: bool, expected: Option<&str>| {
        let database = Database::open_in_memory().unwrap();
        let mut connection = database.connect().unwrap();
        connection
            .query(&format!("SET threads = 1; SET enable_external_file_cache = {cached}"))
            .unwrap();
        take_requests(&server, "GET");
        match expected {
            Some(expected) => assert_eq!(text(&mut connection, sql), expected, "{sql}"),
            None => {
                connection.query(sql).unwrap();
            }
        }
        let gets = take_requests(&server, "GET");
        let ranges: Vec<String> = gets
            .iter()
            .map(|headers| header(headers, "range").unwrap_or("whole").to_string())
            .collect();
        let distinct: std::collections::HashSet<_> = ranges.iter().collect();
        assert_eq!(distinct.len(), ranges.len(), "{sql}: {ranges:?}");
        ranges.len()
    };
    // the bloom filters of a column are next to each other: one read, however many values are looked up in them, and the
    // footer another
    for cached in [true, false] {
        for filter in ["k = 12345", "k IN (12345, 777, 33)", "s = 'name1x'"] {
            let sql = format!("SELECT count(*) FROM '{bloom}' WHERE {filter}");
            let sent = requests(&sql, cached, Some("0"));
            assert!(sent <= 2, "{filter}, cached: {cached}: {sent}");
        }
    }
    // the profiler asks which row groups were read, of filters that were read already
    let sql = format!("EXPLAIN ANALYZE SELECT count(*) FROM '{bloom}' WHERE k = 12345");
    for cached in [true, false] {
        let sent = requests(&sql, cached, None);
        assert!(sent <= 2, "cached: {cached}: {sent}");
    }
    // a footer longer than the end of the file read ahead is read once, and so is the file that EXPLAIN ANALYZE plans
    let wide = server.url("wide.parquet");
    for cached in [true, false] {
        for explain in ["", "EXPLAIN ANALYZE "] {
            let sql = format!("{explain}SELECT count(*) FROM '{wide}' WHERE c0 > 99999999");
            assert_eq!(requests(&sql, cached, None), 2, "{sql}, cached: {cached}");
        }
    }
    let sql = format!("SELECT count(*) FROM parquet_page_index('{paged}')");
    assert!(requests(&sql, true, Some(&pages.to_string())) <= 2);
    let sql = format!("SELECT count(*) FROM parquet_bloom_probe('{bloom}', 'k', 12345)");
    assert!(requests(&sql, true, Some("10")) <= groups + 1);
    // `strlen` reads the footer the bind parsed: as many requests as the column takes
    let column = requests(&format!("SELECT count(DISTINCT s) FROM '{bloom}'"), true, Some("500"));
    assert_eq!(
        requests(&format!("SELECT sum(strlen(s)) FROM '{bloom}'"), true, None),
        column
    );
    // the functions of a file's metadata read its end once
    for function in ["parquet_metadata", "parquet_schema", "parquet_file_metadata"] {
        let sent = requests(&format!("SELECT count(*) FROM {function}('{bloom}')"), true, None);
        assert_eq!(sent, 1, "{function}");
    }
    // the pages the page index leaves are checked against it as they are read, not with a request for each
    for cached in [true, false] {
        let sql = format!("SELECT count(b) FROM '{paged}' WHERE a BETWEEN 50000 AND 149999");
        let sent = requests(&sql, cached, Some("100000"));
        assert!(sent <= 8, "cached: {cached}: {sent} requests, {pages} pages");
    }
}

/// Parquet over HTTP whose first row group is served, while the store throttles reads of the others (`Retry-After` of
/// 20 seconds): its server, its URL, and a database
/// with a connection.
fn throttled_after_the_first_row_group(
    times: usize,
    retry_after: &'static str,
) -> (TestServer, String, Database, pintaildb::Connection) {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let path = std::env::temp_dir().join(format!("pintaildb-throttled-{}-{times}.parquet", std::process::id()));
    let name = path.display().to_string();
    connection
        .query(&format!(
            "COPY (SELECT i, hash(i) AS h FROM range(400000) r(i)) TO '{name}' (FORMAT parquet, ROW_GROUP_SIZE 40000)"
        ))
        .unwrap();
    let first: usize = text(
        &mut connection,
        &format!("SELECT min(data_page_offset) FROM parquet_metadata('{name}') WHERE row_group_id = 1"),
    )
    .parse()
    .unwrap();
    let data = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let footer = data.len() * 9 / 10;
    let server = TestServer::start();
    server.put("t.parquet", data);
    *server.behaviour.throttle_range.lock().unwrap() = Some((first - 64..footer, retry_after, times));
    connection.query("LOAD httpfs; SET threads = 2").unwrap();
    let url = server.url("t.parquet");
    (server, url, database, connection)
}

#[test]
fn a_throttled_scan_goes_on() {
    let (server, url, _database, mut connection) = throttled_after_the_first_row_group(6, "0");
    connection
        .query("SET http_retry_wait_ms = 1; SET http_retry_backoff = 1")
        .unwrap();
    assert_eq!(
        text(&mut connection, &format!("SELECT sum(i + h % 2 - h % 2) FROM '{url}'")),
        "79999800000"
    );
    assert_eq!(server.behaviour.throttled.load(Ordering::SeqCst), 6);
}

/// What waits for a store that asked for time ends with its query: at its deadline, when it is interrupted, and when a
/// LIMIT has its rows.
#[test]
fn a_query_does_not_wait_for_a_throttled_store_once_it_ends() {
    let (server, url, _database, mut connection) = throttled_after_the_first_row_group(usize::MAX, "20");
    let throttled = || server.behaviour.throttled.load(Ordering::SeqCst);
    let all = format!("SELECT sum(i + h % 2 - h % 2) FROM '{url}'");
    let soon = std::time::Duration::from_secs(8);

    connection.query("SET max_execution_time = 1000").unwrap();
    let start = std::time::Instant::now();
    let error = error(&mut connection, &all);
    assert!(error.contains("maximum execution time"), "{error}");
    assert!(throttled() > 0 && start.elapsed() < soon, "{:?}", start.elapsed());

    connection.query("SET max_execution_time = 60000").unwrap();
    let (handle, before) = (connection.interrupt_handle(), throttled());
    let start = std::time::Instant::now();
    let error = std::thread::scope(|scope| {
        scope.spawn(|| {
            while throttled() == before && start.elapsed() < soon {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            handle.interrupt();
        });
        connection.query(&all).err().unwrap().to_string()
    });
    assert!(error.contains("Interrupted"), "{error}");
    assert!(throttled() > before && start.elapsed() < soon, "{:?}", start.elapsed());

    let start = std::time::Instant::now();
    let limited = format!("SELECT count(*) FROM (SELECT h FROM '{url}' LIMIT 5)");
    assert_eq!(text(&mut connection, &limited), "5");
    assert!(start.elapsed() < soon, "{:?}", start.elapsed());
}

/// Two connections of a database scan the same throttled file: what ends one does not end the other's reads.
#[test]
fn a_scan_goes_on_when_another_of_the_same_file_ends() {
    let (server, url, database, mut connection) = throttled_after_the_first_row_group(40, "1");
    let mut other = database.connect().unwrap();
    let all = format!("SELECT sum(i + h % 2 - h % 2) FROM '{url}'");
    let handle = other.interrupt_handle();
    std::thread::scope(|scope| {
        let whole = scope.spawn(|| text(&mut connection, &all));
        while server.behaviour.throttled.load(Ordering::SeqCst) == 0 && !whole.is_finished() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let limited = format!("SELECT count(*) FROM (SELECT h FROM '{url}' LIMIT 5)");
        assert_eq!(text(&mut other, &limited), "5");
        let stopped = scope.spawn(|| other.query(&all).map(|_| ()));
        while !stopped.is_finished() {
            handle.interrupt();
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(stopped.join().unwrap().is_err());
        assert_eq!(whole.join().unwrap(), "79999800000");
    });
}

/// A read that gets stuck in the middle of its answer is sent again for the rest, long before `http_timeout`.
#[test]
fn a_stuck_read_does_not_hold_up_a_query() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let path = std::env::temp_dir().join(format!("pintaildb-stuck-{}.parquet", std::process::id()));
    let name = path.display();
    connection
        .query(&format!(
            "COPY (SELECT i, hash(i) AS h FROM range(200000) r(i)) TO '{name}' (FORMAT parquet, ROW_GROUP_SIZE 20000)"
        ))
        .unwrap();
    let expected = text(&mut connection, &format!("SELECT sum(h % 1000 + i) FROM '{name}'"));
    let server = TestServer::start();
    server.put("stuck.parquet", std::fs::read(&path).unwrap());
    std::fs::remove_file(&path).unwrap();
    let url = server.url("stuck.parquet");
    connection
        .query(&format!(
            "SET enable_external_file_cache = false; CALL enable_logging('HTTP'); SELECT count(*) FROM '{url}'"
        ))
        .unwrap();
    connection.query("CALL truncate_pintaildb_logs()").unwrap();
    *server.behaviour.hang_next.lock().unwrap() = Some((Some(3), 2));
    let start = std::time::Instant::now();
    assert_eq!(
        text(&mut connection, &format!("SELECT sum(h % 1000 + i) FROM '{url}'")),
        expected
    );
    let took = start.elapsed();
    assert!(took < std::time::Duration::from_secs(25), "{took:?}");
    // both are in the log, with why they ended
    assert_eq!(
        text(
            &mut connection,
            "SELECT count(*) FROM pintaildb_logs WHERE type = 'HTTP' AND message LIKE '%the request was sent again%'"
        ),
        "2"
    );
}

/// What a request says of the client, configured headers too, is for the server it names; one it redirects to gets
/// what it needs to answer (the range), and the query reads the file from there.
#[test]
fn a_redirect_to_another_server_takes_no_configured_headers_along() {
    let (server, other) = (TestServer::start(), TestServer::start());
    for server in [&server, &other] {
        server.put("t.csv", b"i\n1\n2\n".to_vec());
    }
    {
        let mut redirects = server.behaviour.redirects.lock().unwrap();
        redirects.insert("/moved.csv".into(), other.url("t.csv"));
        redirects.insert("/here.csv".into(), "/t.csv".into());
    }
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(
            "LOAD httpfs; SET enable_external_file_cache = false; \
             SET extra_http_headers = MAP {'X-Api-Key': 'the-key', 'Authorization': 'Bearer the-key', \
             'Cookie': 'id=the-key'}",
        )
        .unwrap();
    let sum = |file: &str| format!("SELECT sum(i) FROM read_csv('{}')", server.url(file));
    // within the server they stay
    assert_eq!(text(&mut connection, &sum("here.csv")), "3");
    let here = [take_requests(&server, "HEAD"), take_requests(&server, "GET")].concat();
    assert!(!here.is_empty());
    for request in &here {
        assert_eq!(header(request, "x-api-key"), Some("the-key"));
        assert_eq!(header(request, "authorization"), Some("Bearer the-key"));
    }
    assert_eq!(text(&mut connection, &sum("moved.csv")), "3");
    let requests = std::mem::take(&mut *other.behaviour.requests.lock().unwrap());
    assert!(!requests.is_empty());
    for (method, headers) in &requests {
        assert!(
            headers.iter().all(|(_, value)| !value.contains("the-key")),
            "{method}: {headers:?}"
        );
    }
    // one that wants them there says so, and which server it is
    *other.behaviour.credentials.lock().unwrap() = Some(pintaildb_httpfs::test_server::S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "eu-west-1".into(),
    });
    let refused = error(&mut connection, &sum("moved.csv"));
    let there = format!(
        "(HTTP 403 Forbidden) The request was redirected to http://127.0.0.1:{}, and",
        other.port
    );
    assert!(refused.contains(&there), "{refused}");
    assert!(!refused.contains("the-key"), "{refused}");
    // no such advice where nothing was redirected
    let refused = error(
        &mut connection,
        &format!("SELECT * FROM read_csv('{}')", other.url("t.csv")),
    );
    assert!(refused.contains("403") && !refused.contains("redirected"), "{refused}");
}

/// As a release page does it: the file is at another server, under a signed URL. Its size (HEAD) and its parts (ranges)
/// are read from there, without what is configured for the first.
#[test]
fn a_download_that_another_server_has_is_read_in_parts() {
    let local = std::env::temp_dir().join(format!("pintail-httpfs-moved-{}.parquet", std::process::id()));
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "COPY (SELECT range AS i, repeat('x', 50) || range AS pad FROM range(200000)) TO '{}' \
             (ROW_GROUP_SIZE 20000)",
            local.display()
        ))
        .unwrap();
    let (server, other) = (TestServer::start(), TestServer::start());
    other.put("t.parquet", std::fs::read(&local).unwrap());
    let _ = std::fs::remove_file(&local);
    let query = "se=2030-01-01&sig=a%2Fb%3D";
    let redirects = &server.behaviour.redirects;
    redirects
        .lock()
        .unwrap()
        .insert("/download/t.parquet".into(), other.url(&format!("t.parquet?{query}")));
    connection
        .query("SET enable_external_file_cache = false; SET extra_http_headers = MAP {'X-Api-Key': 'the-key'}")
        .unwrap();
    let url = server.url("download/t.parquet");
    assert_eq!(
        text(&mut connection, &format!("SELECT sum(i) FROM '{url}'")),
        "19999900000"
    );
    let targets = other.behaviour.targets.lock().unwrap().clone();
    assert!(
        targets.iter().all(|target| *target == format!("/t.parquet?{query}")),
        "{targets:?}"
    );
    let first = std::mem::take(&mut *server.behaviour.requests.lock().unwrap());
    let there = std::mem::take(&mut *other.behaviour.requests.lock().unwrap());
    assert_eq!(first.len(), there.len());
    assert!(there.iter().any(|(method, _)| method == "HEAD"));
    assert!(there.iter().any(|(method, _)| method == "GET"));
    for (method, headers) in &first {
        assert_eq!(header(headers, "x-api-key"), Some("the-key"), "{method}");
    }
    for (method, headers) in &there {
        assert_eq!(header(headers, "x-api-key"), None, "{method}");
        assert_eq!(header(headers, "range").is_some(), method == "GET", "{headers:?}");
    }
}
