//! A real Postgres driver (`tokio-postgres`) against an in-process `pintaildb-server`: login, the simple and extended
//! query protocols, streamed results, cancel requests, the file sandbox, TLS and the limits.

use pintaildb_server::config::{Config, Limits, Tls, User, to_hex};
use pintaildb_server::{Server, hash_password};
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
        http: None,
        shutdown_grace_ms: 5_000,
        log: Default::default(),
        backup: None,
        cluster: None,
        remote_block_cache: None,
        audit: None,
        tenants: Default::default(),
        oidc: None,
        databases: Vec::new(),
        remote_files: Vec::new(),
        s3: None,
        r2: None,
        gcs: None,
        azure: None,
        flight: None,
        notebook: None,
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
    start_server(config).await.1
}

async fn start_server(config: Config) -> (Arc<Server>, SocketAddr) {
    config.check().unwrap();
    let listener = tokio::net::TcpListener::bind(config.listen).await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = Server::new(config).unwrap();
    tokio::spawn(server.clone().serve(listener));
    (server, address)
}

/// The HTTP listener of `server` on a free port, and its address.
async fn start_http(server: &Arc<Server>) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(pintaildb_server::http::serve(server.clone(), listener));
    address
}

/// The status and body of an HTTP request of `method` to `path`.
async fn http(address: SocketAddr, method: &str, path: &str) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
    socket
        .write_all(format!("{method} {path} HTTP/1.1\r\nHost: test\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut response = String::new();
    socket.read_to_string(&mut response).await.unwrap();
    let status = response.split(' ').nth(1).unwrap().parse().unwrap();
    let body = response.split_once("\r\n\r\n").unwrap().1.to_string();
    (status, body)
}

/// The value of the sample `name` (with its labels) in a Prometheus text.
fn sample(metrics: &str, name: &str) -> f64 {
    metrics
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(' ')?.parse().ok())
        .unwrap_or_else(|| panic!("no {name} in\n{metrics}"))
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
    #[allow(
        deprecated,
        reason = "ring is the provider the build has; rustls advises against it for lack of post-quantum keys"
    )]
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

/// A statement that returns rows and can't be prepared fails with the error of preparing it: run all the same, it would
/// send rows whose columns the client was not told.
#[tokio::test]
async fn a_statement_that_cannot_be_prepared_fails_with_its_error() {
    let (server, address) = start_server(test_config()).await;
    let client = connect(address).await;
    let count = "SELECT count(*) FROM t";
    let one = [[Some("1".to_string())]];
    client.simple_query("PREPARE p AS SELECT 1").await.unwrap();
    for (sql, part) in [
        ("SELECT 1; SELECT 2", "multiple statements"),
        ("EXECUTE p", "EXECUTE"),
        ("SELECT * FROM missing", "missing"),
        ("SELEC 1", "SELEC"),
    ] {
        let error = client.query(sql, &[]).await.unwrap_err();
        let message = error
            .as_db_error()
            .unwrap_or_else(|| panic!("{sql}: {error:?}"))
            .message();
        assert!(message.contains(part), "{sql}: {message}");
    }
    assert_eq!(
        sample(&server.render_metrics(), "pintaildb_queries_total{outcome=\"error\"}"),
        4.0
    );
    // several statements that return no rows run, and a comment is an empty query
    client
        .execute("CREATE TABLE t (i INTEGER); INSERT INTO t VALUES (1)", &[])
        .await
        .unwrap();
    assert_eq!(simple_rows(&client, count).await, one);
    assert!(client.query("-- ping", &[]).await.unwrap().is_empty());

    // the error aborts the transaction, so its COMMIT keeps nothing; with parameters too
    let failing: [(&str, &[&(dyn tokio_postgres::types::ToSql + Sync)]); 2] = [
        ("SELECT * FROM missing", &[]),
        ("SELECT * FROM missing WHERE i = $1", &[&1i32]),
    ];
    for (sql, parameters) in failing {
        client.simple_query("BEGIN; INSERT INTO t VALUES (2)").await.unwrap();
        let error = client.query(sql, parameters).await.unwrap_err();
        assert_eq!(sqlstate(&error), "42P01", "{sql}");
        assert!(client.simple_query("SELECT 1").await.is_err(), "{sql}");
        client.simple_query("COMMIT").await.unwrap();
        assert_eq!(simple_rows(&client, count).await, one, "{sql}");
    }
}

#[tokio::test]
async fn deeply_nested_queries_run_or_fail_and_the_server_goes_on() {
    let address = start().await;
    let client = connect(address).await;
    let nested = |depth: usize| {
        let (before, after) = ("SELECT a + 1 AS a FROM (".repeat(depth), ") t".repeat(depth));
        format!("{before}SELECT 0 AS a{after}")
    };
    assert_eq!(simple_rows(&client, &nested(900)).await, [[Some("900".to_string())]]);
    let prepared = client.query_one(&nested(900), &[]).await.unwrap();
    assert_eq!(prepared.get::<_, i32>(0), 900);
    for depth in [1100, 100_000] {
        let error = client.simple_query(&nested(depth)).await.unwrap_err();
        let message = error.as_db_error().unwrap().message();
        assert!(
            message.contains("Max expression depth limit of 1000 exceeded"),
            "{message}"
        );
        assert_eq!(simple_rows(&client, "SELECT 1").await, [[Some("1".to_string())]]);
    }
}

/// Deep JSON on the server's threads, which have a smaller stack than the main thread: `read_json` ended the server's
/// process at 1000 levels there, and a table of what it read at 600.
#[tokio::test]
async fn deeply_nested_json_is_read_or_refused_and_the_server_goes_on() {
    let folder = TempDir::new("deep-json");
    let address = start_with(Config {
        external_access: true,
        ..test_config()
    })
    .await;
    let client = connect(address).await;
    let other = connect(address).await;
    other
        .simple_query("CREATE TEMP TABLE mine AS SELECT 7 AS a")
        .await
        .unwrap();
    let nested = |depth: usize, inner: &str| format!("{}{inner}{}", r#"{"a":"#.repeat(depth), "}".repeat(depth));
    for depth in [600, 1000, 3000, 100_000] {
        let file = folder.0.join(format!("{depth}.json")).display().to_string();
        std::fs::write(&file, nested(depth, "1")).unwrap();
        let one = [[Some("1".to_string())]];
        let read = format!("SELECT count(a) FROM (SELECT * FROM read_json('{file}'))");
        assert_eq!(simple_rows(&client, &read).await, one, "{depth}");
        let table = format!("CREATE OR REPLACE TABLE deep AS FROM read_json('{file}'); SELECT count(a) FROM deep");
        assert_eq!(simple_rows(&client, &table).await, one, "{depth}");
        let rows = simple_rows(&client, "SELECT * FROM deep").await;
        assert!(rows[0][0].as_ref().unwrap().len() > depth, "{depth}");
        let structure = format!("SELECT length(json_structure('{}'))", nested(depth, "1"));
        let length = nested(depth, r#""UBIGINT""#).len().to_string();
        assert_eq!(simple_rows(&client, &structure).await, [[Some(length)]], "{depth}");
        assert_eq!(
            simple_rows(&other, "SELECT a FROM mine").await,
            [[Some("7".to_string())]]
        );
    }
    let structure = format!("SELECT json_structure('{}')", nested(300_000, "1"));
    let error = client.simple_query(&structure).await.unwrap_err();
    let message = error.as_db_error().unwrap().message();
    assert!(
        message.contains("JSON exceeds the maximum depth of 100000"),
        "{message}"
    );
    for client in [&client, &other] {
        assert_eq!(simple_rows(client, "SELECT 1").await, [[Some("1".to_string())]]);
    }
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
    assert_eq!(
        row.get::<_, chrono::NaiveDate>(6),
        chrono::NaiveDate::from_ymd_opt(2024, 1, 8).unwrap()
    );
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

/// Nor through the table functions that extensions register, which the server's default settings close too.
#[tokio::test]
async fn clients_cannot_reach_the_servers_files_through_extensions() {
    let dir = std::env::temp_dir().join(format!("pintail-server-function-files-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.display().to_string();
    {
        let database = pintaildb::Database::open_in_memory().unwrap();
        let mut connection = database.connect().unwrap();
        for format in ["xlsx", "avro"] {
            let write = format!("COPY (SELECT 42 AS i) TO '{dir}/a.{format}' (FORMAT {format})");
            connection.query(&write).unwrap();
            connection.query(&format!("FROM '{dir}/a.{format}'")).unwrap();
        }
    }
    let client = connect(start().await).await;
    for reader in [
        format!("read_csv('{dir}/a.csv')"),
        format!("read_xlsx('{dir}/a.xlsx')"),
        format!("'{dir}/a.xlsx'"),
        format!("read_avro('{dir}/a.avro')"),
        format!("read_avro('{dir}/*.avro')"),
        format!("'{dir}/a.avro'"),
        format!("read_single_avro_file('{dir}/a.avro')"),
        format!("avro_metadata('{dir}/a.avro')"),
        format!("iceberg_scan('{dir}/table')"),
        format!("iceberg_metadata('{dir}/table')"),
    ] {
        let sql = format!("SELECT * FROM {reader}");
        for error in [
            client.simple_query(&sql).await.unwrap_err(),
            client.query(&sql, &[]).await.unwrap_err(),
        ] {
            assert_eq!(sqlstate(&error), "42501", "{sql}: {error:?}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// With `external_access`, a client may attach files, but not one that the server has open: two databases on one file
/// would undo each other's commits.
#[tokio::test]
async fn a_served_file_is_not_attached_again() {
    let data = TempDir::new("attach-served");
    let mut config = test_config();
    config.data_dir = Some(data.0.clone());
    config.external_access = true;
    let (_server, address) = start_server(config).await;
    let sales = connect(address).await;
    simple_rows(&sales, "CREATE TABLE t AS SELECT 1 AS i").await;
    let file = data.0.join("sales.db");
    let error = sales
        .simple_query(&format!("ATTACH '{}' AS again", file.display()))
        .await
        .unwrap_err();
    let message = error.as_db_error().unwrap().message();
    assert!(message.contains("already attached by database \"sales\""), "{message}");
    assert_eq!(simple_rows(&sales, "SELECT i FROM t").await, [[Some("1".to_string())]]);
}

/// Asserts that `error` refuses credentials, as Postgres clients see it.
fn assert_no_credentials(what: &str, error: &tokio_postgres::Error) {
    assert_eq!(sqlstate(error), "42501", "{what}: {error:?}");
    let message = error.as_db_error().unwrap().message();
    assert!(message.contains("takes no credentials"), "{what}: {message}");
    assert!(!message.contains("hidden"), "{what}: {message}");
}

#[tokio::test]
async fn clients_cannot_give_credentials() {
    use pintaildb_httpfs::test_server::{S3Credentials, TestServer};
    let store = TestServer::start();
    store.put("bucket/t.csv", b"i\n1\n2\n".to_vec());
    for external_access in [false, true] {
        let mut config = test_config();
        config.external_access = external_access;
        let address = start_with(config).await;
        let client = connect(address).await;
        for sql in [
            "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'hidden')",
            "CREATE OR REPLACE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'hidden')",
            "CREATE PERSISTENT SECRET s (TYPE s3, KEY_ID 'key', SECRET 'hidden')",
            "CREATE SECRET s (TYPE s3, PROVIDER credential_chain)",
            "DROP SECRET s",
            "DROP PERSISTENT SECRET IF EXISTS s",
            "SET s3_secret_access_key = 'hidden'",
            "SET extra_http_headers = MAP {'Authorization': 'hidden'}",
            "SET azure_storage_connection_string = 'AccountName=a;AccountKey=hidden'",
        ] {
            let error = client.simple_query(sql).await.unwrap_err();
            assert_no_credentials(sql, &error);
            let several = format!("SELECT 1; {sql}; SELECT 2");
            let error = client.simple_query(&several).await.unwrap_err();
            assert_no_credentials(&several, &error);
            // the extended protocol, which prepares the statement
            let error = client.execute(sql, &[]).await.unwrap_err();
            assert_no_credentials(sql, &error);
        }
        assert_eq!(
            simple_rows(&client, "SELECT count(*) FROM pintaildb_secrets()").await,
            [[Some("0".to_string())]]
        );
        if !external_access {
            continue;
        }
        // a bucket everyone may read is still read, and no other
        *store.behaviour.credentials.lock().unwrap() = None;
        client
            .simple_query(&format!(
                "SET s3_endpoint = '127.0.0.1:{}'; SET s3_use_ssl = false; SET s3_url_style = 'path'",
                store.port
            ))
            .await
            .unwrap();
        let read = "SELECT sum(i) FROM 's3://bucket/t.csv'";
        assert_eq!(simple_rows(&client, read).await, [[Some("3".to_string())]]);
        let signed = format!(
            "SELECT * FROM read_csv('{}?X-Amz-Signature=hidden')",
            store.url("bucket/t.csv")
        );
        assert_no_credentials(&signed, &client.simple_query(&signed).await.unwrap_err());
        *store.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
            key_id: "key".into(),
            secret: "hidden".into(),
            region: "us-east-1".into(),
        });
        let error = client.simple_query(read).await.unwrap_err();
        assert!(error.as_db_error().unwrap().message().contains("403"), "{error:?}");
    }
}

/// The keys of `[s3]` open the database's own file. A statement of the database's users reads nothing with them, not
/// even another object of the same bucket.
#[tokio::test]
async fn the_keys_of_a_remote_database_read_nothing_else() {
    let (store, s3, dir) = remote_database("own-file", 0o600);
    store.put("bucket/t.csv", b"i\n1\n2\n".to_vec());
    let mut config = test_config();
    config.external_access = true;
    config.databases = vec![remote_entry(true)];
    config.s3 = Some(s3);
    let client = connect(start_with(config).await).await;
    assert_eq!(
        simple_rows(&client, "SELECT count(*) FROM t").await,
        [[Some("100000".to_string())]]
    );
    client
        .simple_query(&format!(
            "SET s3_endpoint = '127.0.0.1:{}'; SET s3_use_ssl = false; SET s3_url_style = 'path'; \
             SET s3_region = 'eu-west-1'",
            store.port
        ))
        .await
        .unwrap();
    for sql in [
        "SELECT * FROM 's3://bucket/t.csv'",
        "ATTACH 's3://bucket/sales.pintaildb' AS again (READ_ONLY)",
    ] {
        let error = client.simple_query(sql).await.unwrap_err();
        assert!(
            error.as_db_error().unwrap().message().contains("403"),
            "{sql}: {error:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The folders of `[[remote_files]]` are read with the server's keys, by the statements of the databases it lists alone.
#[tokio::test]
async fn listed_folders_are_read_with_the_servers_keys() {
    let (store, s3, dir) = remote_database("remote-files", 0o600);
    store.put("bucket/open/t.csv", b"i\n1\n2\n".to_vec());
    store.put("bucket/t.csv", b"i\n1\n2\n".to_vec());
    for external_access in [false, true] {
        let mut config = test_config();
        config.external_access = external_access;
        config.s3 = Some(s3.clone());
        config.remote_files = vec![pintaildb_server::config::RemoteFiles {
            paths: vec!["s3://bucket/open/".into()],
            databases: vec!["sales".into()],
        }];
        config.users[0].databases.push("hr".into());
        let address = start_with(config).await;
        let client = connect(address).await;
        for path in ["open/t.csv", "open/*.csv"] {
            let sql = format!("SELECT sum(i) FROM 's3://bucket/{path}'");
            assert_eq!(simple_rows(&client, &sql).await, [[Some("3".to_string())]]);
            // the extended protocol, whose statement is prepared on another thread than the last one ran on
            let held = hold_queries().await;
            assert_eq!(client.query(&sql, &[]).await.unwrap().len(), 1);
            drop(held);
        }
        // writes, other objects, local files and other databases
        let other = connect_as(address, "alice", PASSWORD, "hr").await.unwrap();
        let write = client
            .simple_query("COPY (SELECT 1) TO 's3://bucket/open/new.csv'")
            .await
            .unwrap_err();
        let write = write.as_db_error().unwrap().clone();
        assert_eq!(write.code().code(), "42501", "{write:?}");
        for (client, path) in [(&client, "bucket/t.csv"), (&other, "bucket/open/t.csv")] {
            let sql = format!("SELECT * FROM 's3://{path}'");
            client.simple_query(&sql).await.unwrap_err();
        }
        let local = format!(
            "SELECT * FROM read_text('{}')",
            dir.join("s3-credentials.toml").display()
        );
        assert_eq!(client.simple_query(&local).await.is_ok(), external_access);
        if !external_access {
            let widen = "SET GLOBAL allowed_directories = ['/']";
            client.simple_query(widen).await.unwrap_err();
        }
    }
    assert!(!store.files.lock().unwrap().contains_key("bucket/open/new.csv"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn listed_folders_are_checked_at_start() {
    let (_store, s3, dir) = remote_database("remote-files-checked", 0o600);
    let check = |paths: &[&str], databases: &[&str], with_s3: bool, remote: bool| {
        let mut config = test_config();
        config.s3 = with_s3.then(|| s3.clone());
        config.limits.allow_remote_paths = remote;
        config.remote_files = vec![pintaildb_server::config::RemoteFiles {
            paths: paths.iter().map(|path| path.to_string()).collect(),
            databases: databases.iter().map(|name| name.to_string()).collect(),
        }];
        config.check()
    };
    check(&["s3://bucket", "s3://bucket/a/"], &["sales"], true, true).unwrap();
    for (paths, databases, with_s3, remote, said) in [
        (&["s3://bucket"][..], &["sales"][..], false, true, "needs [s3]"),
        (&["az://bucket"], &["sales"], true, true, "needs [azure]"),
        (&["s3://bucket"], &["sales"], true, false, "allow_remote_paths"),
        (&["s3://bucket"], &[], true, true, "needs paths and databases"),
        (&[], &["sales"], true, true, "needs paths and databases"),
        (&["s3://bucket"], &["*"], true, true, "not a database name"),
        (
            &["s3://bucket/*.csv"],
            &["sales"],
            true,
            true,
            "not a bucket or a folder",
        ),
        (&["s3://"], &["sales"], true, true, "not a bucket or a folder"),
        (
            &["https://example.com/x"],
            &["sales"],
            true,
            true,
            "not on object storage",
        ),
        (&["/etc"], &["sales"], true, true, "not on object storage"),
    ] {
        let error = check(paths, databases, with_s3, remote).unwrap_err();
        assert!(error.contains(said), "{paths:?} {databases:?}: {error}");
    }
    let _ = std::fs::remove_dir_all(&dir);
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
    // a session opens on its first statement: open both before the timing starts
    for client in [&busy, &other] {
        simple_rows(client, "SELECT 0").await;
    }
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

    // a query that waits less than the timeout runs once the other ends: on a server whose timeout no loaded
    // machine reaches, with the running query ended by a cancel, not by its own speed
    let mut config = test_config();
    config.limits.max_running_queries = 1;
    config.limits.queue_timeout_ms = 60_000;
    let address = start_with(config).await;
    let first = connect(address).await;
    let waiting = connect(address).await;
    for client in [&first, &waiting] {
        simple_rows(client, "SELECT 0").await;
    }
    let cancel = first.cancel_token();
    let held = tokio::spawn(async move {
        first
            .simple_query("SELECT count(*) FROM range(1000000000000) t(i) WHERE i % 7 = 3")
            .await
            .map(|_| ())
            .map_err(|error| sqlstate(&error))
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let next = tokio::spawn(async move { simple_rows(&waiting, "SELECT 2").await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!next.is_finished(), "it waits while the other runs");
    cancel.cancel_query(NoTls).await.unwrap();
    assert_eq!(held.await.unwrap(), Err("57014".to_string()));
    assert_eq!(next.await.unwrap(), [[Some("2".to_string())]]);
}

/// A client that has a query's result or its error can run the next one at once, where none may wait.
#[tokio::test]
async fn a_query_gives_its_turn_back_before_its_client_has_the_end() {
    let mut config = test_config();
    config.limits.max_running_queries = 1;
    config.limits.queue_timeout_ms = 0;
    let client = connect(start_with(config).await).await;
    for i in 0..100 {
        assert_eq!(simple_rows(&client, "SELECT 1").await.len(), 1, "{i}");
        for sql in [
            "SELECT error('no')",
            "SELECT * FROM missing",
            "INSERT INTO missing VALUES (1)",
        ] {
            let error = client.simple_query(sql).await.unwrap_err();
            assert_ne!(sqlstate(&error), "53000", "{i} {sql}: {error:?}");
        }
        let rows = client.query("SELECT i FROM range(3) t(i)", &[]).await.unwrap();
        assert_eq!(rows.len(), 3, "{i}");
    }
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

#[tokio::test]
async fn health_and_readiness_answer_over_http() {
    let server = Server::new(test_config()).unwrap();
    let http_address = start_http(&server).await;
    assert_eq!(http(http_address, "GET", "/healthz").await, (200, "ok\n".to_string()));
    // not ready until it takes clients
    let (status, body) = http(http_address, "GET", "/readyz").await;
    assert_eq!(status, 503);
    assert!(body.contains("not listening"), "{body}");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let serving = tokio::spawn(server.clone().serve(listener));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        http(http_address, "GET", "/readyz?verbose").await,
        (200, "ready\n".to_string())
    );
    assert_eq!(http(http_address, "HEAD", "/readyz").await, (200, String::new()));
    assert_eq!(http(http_address, "GET", "/nope").await.0, 404);
    assert_eq!(http(http_address, "POST", "/metrics").await.0, 405);
    // a stopped server is not ready again
    serving.abort();
    let _ = serving.await;
    assert_eq!(http(http_address, "GET", "/readyz").await.0, 503);
}

#[tokio::test]
async fn metrics_count_sessions_queries_and_results() {
    let mut config = test_config();
    config.limits.statement_timeout_ms = 300;
    let (server, address) = start_server(config).await;
    let http_address = start_http(&server).await;
    let client = connect(address).await;
    let rows = client
        .query("SELECT i, 'row ' || i FROM range(1000) t(i)", &[])
        .await
        .unwrap();
    assert_eq!(rows.len(), 1000);
    assert_eq!(simple_rows(&client, "SELECT 1").await.len(), 1);
    assert!(client.simple_query("SELECT * FROM missing").await.is_err());
    assert!(
        client
            .simple_query("SELECT count(*) FROM range(1000000000000) t(i) WHERE i % 7 = 3")
            .await
            .is_err()
    );
    let (status, metrics) = http(http_address, "GET", "/metrics").await;
    assert_eq!(status, 200);
    assert_eq!(sample(&metrics, "pintaildb_sessions"), 1.0);
    assert_eq!(sample(&metrics, "pintaildb_databases_open"), 1.0);
    assert_eq!(sample(&metrics, "pintaildb_queries_running"), 0.0);
    assert_eq!(sample(&metrics, "pintaildb_queries_total{outcome=\"error\"}"), 1.0);
    assert_eq!(
        sample(&metrics, "pintaildb_queries_total{outcome=\"interrupted\"}"),
        1.0
    );
    // the prepared statement, `SELECT 1`, and the queries tokio-postgres runs itself to learn types
    assert!(sample(&metrics, "pintaildb_queries_total{outcome=\"ok\"}") >= 2.0);
    assert!(sample(&metrics, "pintaildb_result_rows_total") >= 1001.0);
    assert!(sample(&metrics, "pintaildb_result_bytes_total") > 1000.0 * 8.0);
    assert!(sample(&metrics, "pintaildb_query_duration_seconds_sum") >= 0.3);
    assert!(sample(&metrics, "pintaildb_query_duration_seconds_count") >= 4.0);
    assert_eq!(sample(&metrics, "pintaildb_connections_total"), 1.0);
    drop(client);
    // the session's place comes back when the client goes
    let started = Instant::now();
    while sample(&server.render_metrics(), "pintaildb_sessions") != 0.0 {
        assert!(started.elapsed() < Duration::from_secs(5), "the session stayed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn metrics_count_refused_clients_and_rejected_queries() {
    let mut config = test_config();
    config.tls = Some(test_tls());
    config.plaintext = false;
    config.limits.max_connections = 2;
    config.limits.max_running_queries = 1;
    config.limits.queue_timeout_ms = 200;
    let (server, address) = start_server(config).await;
    assert!(connect_as(address, "alice", PASSWORD, "sales").await.is_err());
    let busy = connect_tls(address, "require").await.unwrap();
    let other = connect_tls(address, "require").await.unwrap();
    assert!(connect_tls(address, "require").await.is_err());
    // a session opens on its first statement: open both before the timing starts
    for client in [&busy, &other] {
        simple_rows(client, "SELECT 0").await;
    }
    let cancel = busy.cancel_token();
    let long = tokio::spawn(async move {
        busy.simple_query("SELECT count(*) FROM range(1000000000000) t(i) WHERE i % 7 = 3")
            .await
            .is_err()
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let queued = tokio::spawn(async move { other.simple_query("SELECT 1").await.is_err() });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let metrics = server.render_metrics();
    assert_eq!(sample(&metrics, "pintaildb_queries_running"), 1.0);
    assert_eq!(sample(&metrics, "pintaildb_queries_queued"), 1.0);
    assert!(queued.await.unwrap());
    // a cancel goes the way its connection went: over TLS
    cancel.cancel_query(tls_connector()).await.unwrap();
    assert!(long.await.unwrap());
    let metrics = server.render_metrics();
    assert_eq!(
        sample(&metrics, "pintaildb_connections_refused_total{reason=\"no_tls\"}"),
        1.0
    );
    assert_eq!(
        sample(
            &metrics,
            "pintaildb_connections_refused_total{reason=\"max_connections\"}"
        ),
        1.0
    );
    assert_eq!(sample(&metrics, "pintaildb_queries_total{outcome=\"rejected\"}"), 1.0);
    assert_eq!(sample(&metrics, "pintaildb_queries_queued"), 0.0);
}

/// A new empty directory for database files, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("pintail-server-{name}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The rows of `sql` on the database file `path`, opened as the server left it.
fn rows_in_file(path: &std::path::Path, sql: &str) -> Vec<String> {
    let database = pintaildb::Database::open(path, false).unwrap();
    let mut connection = database.connect().unwrap();
    let result = connection.query(sql).unwrap();
    (0..result.row_count())
        .map(|row| result.value(0, row).try_to_string().unwrap())
        .collect()
}

/// Whether the WAL next to `path` holds nothing, as after a checkpoint.
fn wal_is_empty(path: &std::path::Path) -> bool {
    let wal = PathBuf::from(format!("{}.wal", path.display()));
    std::fs::metadata(wal).map_or(true, |metadata| metadata.len() == 0)
}

#[tokio::test]
async fn shutdown_closes_the_sessions_left_and_checkpoints_the_databases() {
    let dir = TempDir::new("shutdown");
    let mut config = test_config();
    config.data_dir = Some(dir.0.clone());
    let (server, address) = start_server(config).await;
    let http_address = start_http(&server).await;
    let writer = connect(address).await;
    writer
        .batch_execute("CREATE TABLE t AS SELECT i FROM range(1000) r(i); INSERT INTO t VALUES (1000)")
        .await
        .unwrap();
    let open_transaction = connect(address).await;
    open_transaction
        .batch_execute("BEGIN; INSERT INTO t VALUES (-1)")
        .await
        .unwrap();

    // the committed changes are in the WAL until the checkpoint
    let file = dir.0.join("sales.db");
    assert!(!wal_is_empty(&file));
    let started = Instant::now();
    let report = server.shutdown(Duration::from_millis(300)).await;
    assert!(
        started.elapsed() >= Duration::from_millis(300),
        "it waits for the sessions"
    );
    assert_eq!(report.sessions_closed, 2, "{report:?}");
    assert!(report.queries_ended);
    assert_eq!(report.databases, ["sales"]);
    assert!(report.errors.is_empty(), "{report:?}");
    // the sessions are gone, no client gets in, and the server says it is not ready
    assert!(writer.simple_query("SELECT 1").await.is_err());
    assert!(connect_as(address, "alice", PASSWORD, "sales").await.is_err());
    let (status, body) = http(http_address, "GET", "/readyz").await;
    assert_eq!((status, body.as_str()), (503, "not ready: shutting down\n"));

    // the file holds what was committed, not the open transaction, and needs no WAL
    assert!(wal_is_empty(&file));
    assert_eq!(
        rows_in_file(&file, "SELECT count(*) || ' ' || min(i) || ' ' || max(i) FROM t"),
        ["1001 0 1000"]
    );
}

/// A commit that runs out of memory while it is written to the log closes the database for every client. The server and
/// its other databases go on, and a restart brings back all that was confirmed, and nothing else.
#[tokio::test]
async fn a_restart_after_a_failed_commit_has_what_was_confirmed() {
    let dir = TempDir::new("failed-commit");
    let mut config = test_config();
    config.data_dir = Some(dir.0.clone());
    config.external_access = true;
    config.users[0].databases.push("other".into());
    let (server, address) = start_server(config.clone()).await;
    let client = connect(address).await;
    let second = connect(address).await;
    let elsewhere = connect_as(address, "alice", PASSWORD, "other").await.unwrap();
    client
        .batch_execute(
            "CREATE TABLE a AS SELECT i AS id FROM range(12) r(i); \
             CREATE TABLE b AS SELECT i AS id, md5(i::VARCHAR) AS s FROM range(20000) r(i); CHECKPOINT; \
             INSERT INTO a VALUES (100)",
        )
        .await
        .unwrap();
    client
        .batch_execute(
            "BEGIN; DELETE FROM a WHERE id < 10; INSERT INTO a VALUES (-1); CREATE INDEX x ON b(id); \
             SET memory_limit = '1KB'",
        )
        .await
        .unwrap();
    let error = client.batch_execute("COMMIT").await.unwrap_err();
    let message = error.as_db_error().unwrap().message().to_string();
    assert!(message.contains("This change is not confirmed"), "{message}");
    let late = connect_as(address, "alice", PASSWORD, "sales").await.ok();
    for client in [Some(&client), Some(&second), late.as_ref()].into_iter().flatten() {
        for sql in ["SELECT count(*) FROM a", "INSERT INTO a VALUES (-5)", "CHECKPOINT"] {
            let error = client.simple_query(sql).await.unwrap_err();
            let message = error.as_db_error().unwrap().message().to_string();
            assert!(message.contains("invalidated"), "{sql}: {message}");
        }
    }
    elsewhere
        .batch_execute("CREATE TABLE t(i INTEGER); INSERT INTO t VALUES (1)")
        .await
        .unwrap();
    drop((client, second, late, elsewhere));
    server.shutdown(Duration::from_millis(300)).await;
    drop(server);

    let (server, address) = start_server(config).await;
    let client = connect(address).await;
    let rows = "SELECT string_agg(id, ' ' ORDER BY id) || ', ' || (SELECT count(*) FROM pintaildb_indexes()) FROM a";
    assert_eq!(
        simple_rows(&client, rows).await,
        [[Some("0 1 2 3 4 5 6 7 8 9 10 11 100, 0".to_string())]]
    );
    client.batch_execute("INSERT INTO a VALUES (-5)").await.unwrap();
    let elsewhere = connect_as(address, "alice", PASSWORD, "other").await.unwrap();
    assert_eq!(
        simple_rows(&elsewhere, "SELECT i FROM t").await,
        [[Some("1".to_string())]]
    );
    drop((client, elsewhere));
    server.shutdown(Duration::from_millis(300)).await;
}

/// A client that drops a type which a macro uses does not keep the others from saving anything, nor a checkpoint.
#[tokio::test]
async fn a_dropped_type_of_a_macro_does_not_stop_other_clients() {
    let dir = TempDir::new("macro-types");
    let mut config = test_config();
    config.data_dir = Some(dir.0.clone());
    config.external_access = true;
    let (server, address) = start_server(config.clone()).await;
    let client = connect(address).await;
    let second = connect(address).await;
    client
        .batch_execute(
            "CREATE TABLE a(i INTEGER); CREATE TYPE e AS ENUM ('x', 'y'); \
             BEGIN; CREATE MACRO m(p e) AS p; DROP TYPE e; COMMIT",
        )
        .await
        .unwrap();
    for sql in ["INSERT INTO a VALUES (1)", "CHECKPOINT", "INSERT INTO a VALUES (2)"] {
        second
            .batch_execute(sql)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let error = client
        .batch_execute("CREATE TABLE b(i INTEGER DEFAULT (SHOW TABLES))")
        .await
        .unwrap_err();
    let message = error.as_db_error().unwrap().message().to_string();
    assert!(message.contains("cannot contain subqueries"), "{message}");
    second.batch_execute("INSERT INTO a VALUES (3)").await.unwrap();
    drop((client, second));
    server.shutdown(Duration::from_millis(300)).await;
    drop(server);

    let (server, address) = start_server(config).await;
    let client = connect(address).await;
    let rows = simple_rows(&client, "SELECT sum(i) || m('y'::ENUM ('x', 'y')) FROM a").await;
    assert_eq!(rows, [[Some("6y".to_string())]]);
    drop(client);
    server.shutdown(Duration::from_millis(300)).await;
}

#[tokio::test]
async fn shutdown_lets_sessions_that_end_in_the_grace_period_go_on_their_own() {
    let (server, address) = start_server(test_config()).await;
    let client = connect(address).await;
    let leaving = tokio::spawn(async move {
        assert_eq!(simple_rows(&client, "SELECT 5").await, [[Some("5".to_string())]]);
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(client);
    });
    let started = Instant::now();
    let report = server.shutdown(Duration::from_secs(20)).await;
    leaving.await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "it waited for the grace period: {report:?}"
    );
    assert_eq!(report.sessions_closed, 0);
}

/// A query that runs for hours unless something stops it.
const LONG_QUERY: &str = "SELECT count(*) FROM range(1000000000000) t(i) WHERE i % 7 = 3";

/// The configuration of a test that runs [`LONG_QUERY`] and stops it. The end of a test waits for the queries still
/// running, so one that its interrupt missed is stopped by its deadline: the test then fails instead of hanging.
fn interrupt_config() -> Config {
    let mut config = test_config();
    config.limits.statement_timeout_ms = 30_000;
    config
}

#[tokio::test]
async fn shutdown_interrupts_the_queries_still_running() {
    let (server, address) = start_server(interrupt_config()).await;
    let client = connect(address).await;
    let running = tokio::spawn(async move { client.simple_query(LONG_QUERY).await.is_err() });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = Instant::now();
    let report = server.shutdown(Duration::from_millis(100)).await;
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(report.queries_ended, "{report:?}");
    assert_eq!(report.sessions_closed, 1);
    assert!(running.await.unwrap());
    assert_eq!(sample(&server.render_metrics(), "pintaildb_queries_running"), 0.0);
}

/// Runs `test` on a runtime with one thread for blocking work, so a test that holds it ([`hold_queries`]) decides when
/// a query the server has taken starts.
fn with_one_query_thread(test: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(test);
}

/// Holds the thread the queries run on until the sender given back is dropped.
async fn hold_queries() -> std::sync::mpsc::Sender<()> {
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (holding, held) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let _ = holding.send(());
        let _ = released.recv();
    });
    held.await.unwrap();
    release
}

/// Waits until `server` has taken a query: it has its turn, and starts once a thread is free.
async fn query_taken(server: &Server) {
    while sample(&server.render_metrics(), "pintaildb_queries_running") == 0.0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Shutdown interrupts a query once. One the server has taken but not started yet must not lose that.
#[test]
fn shutdown_interrupts_a_query_that_has_not_started() {
    with_one_query_thread(async {
        let (server, address) = start_server(interrupt_config()).await;
        let client = connect(address).await;
        simple_rows(&client, "SELECT 0").await;
        let release = hold_queries().await;
        let running = tokio::spawn(async move { client.simple_query(LONG_QUERY).await.is_err() });
        query_taken(&server).await;
        let stopping = server.clone();
        let shutdown = tokio::spawn(async move { stopping.shutdown(Duration::ZERO).await });
        // shutdown closes the connection after it interrupted the query: only then does the query start
        assert!(running.await.unwrap());
        drop(release);
        let report = shutdown.await.unwrap();
        assert!(report.queries_ended, "{report:?}");
        assert_eq!(sample(&server.render_metrics(), "pintaildb_queries_running"), 0.0);
    });
}

/// As for shutdown, one cancel request stops a query the server has taken, started or not; a cancel that comes while
/// the session runs nothing stops nothing, in a transaction too.
#[test]
fn a_cancel_request_stops_a_query_that_has_not_started() {
    with_one_query_thread(async {
        let (server, address) = start_server(interrupt_config()).await;
        let client = connect(address).await;
        let cancel = client.cancel_token();
        for begin in ["SELECT 0", "BEGIN"] {
            simple_rows(&client, begin).await;
            let release = hold_queries().await;
            let query = client.simple_query(LONG_QUERY);
            let canceller = async {
                query_taken(&server).await;
                cancel.cancel_query(NoTls).await.unwrap();
                // the server reads the request; were this too short, the cancel would find the query running
                tokio::time::sleep(Duration::from_millis(300)).await;
                drop(release);
            };
            let (result, ()) = tokio::join!(query, canceller);
            let error = result.unwrap_err();
            assert_eq!(sqlstate(&error), "57014", "{error:?}");
            // not its deadline
            let message = error.as_db_error().unwrap().message();
            assert!(message.contains("Interrupted!"), "after {begin}: {message}");
        }
        client.batch_execute("ROLLBACK; BEGIN").await.unwrap();
        cancel.cancel_query(NoTls).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let rows = simple_rows(&client, "SELECT count(*) FROM range(10000)").await;
        assert_eq!(rows, [[Some("10000".to_string())]]);
    });
}

#[tokio::test]
async fn the_healthcheck_command_asks_readyz() {
    let (server, _) = start_server(test_config()).await;
    let http_address = start_http(&server).await;
    let healthcheck = move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_pintaildb-server"))
            .args(["healthcheck", "--address", &http_address.to_string()])
            .output()
            .unwrap()
    };
    let ready = tokio::task::spawn_blocking(healthcheck).await.unwrap();
    assert!(ready.status.success(), "{ready:?}");
    assert_eq!(String::from_utf8_lossy(&ready.stdout), "ready\n");
    server.shutdown(Duration::ZERO).await;
    let stopping = tokio::task::spawn_blocking(healthcheck).await.unwrap();
    assert!(!stopping.status.success());
    assert!(
        String::from_utf8_lossy(&stopping.stderr).contains("503 not ready: shutting down"),
        "{stopping:?}"
    );
}

/// The server binary, stopped with SIGTERM as `docker stop` does: it closes its sessions, checkpoints and exits 0.
#[cfg(unix)]
#[tokio::test]
async fn sigterm_stops_the_server_binary_cleanly() {
    let dir = TempDir::new("sigterm");
    let free_port = || {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    };
    let (port, http_port) = (free_port(), free_port());
    let (salt, salted) = hash_password(PASSWORD);
    let config = format!(
        "listen = \"127.0.0.1:{port}\"\nplaintext = true\ndata_dir = {:?}\nshutdown_grace_ms = 200\n\
         [http]\nlisten = \"127.0.0.1:{http_port}\"\n\
         [[users]]\nname = \"alice\"\nsalt = \"{}\"\nsalted_password = \"{}\"\ndatabases = [\"sales\"]\n",
        dir.0.display().to_string(),
        to_hex(&salt),
        to_hex(&salted)
    );
    let config_path = dir.0.join("server.toml");
    std::fs::write(&config_path, config).unwrap();
    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_pintaildb-server"))
        .args(["serve", "--config"])
        .arg(&config_path)
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let address: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let started = Instant::now();
    let client = loop {
        match connect_as(address, "alice", PASSWORD, "sales").await {
            Ok(client) => break client,
            Err(error) if started.elapsed() < Duration::from_secs(20) => {
                let _ = error;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(error) => panic!("the server did not start: {error}"),
        }
    };
    client
        .batch_execute("CREATE TABLE kept AS SELECT 42 AS answer")
        .await
        .unwrap();
    let pid = child.id().unwrap().to_string();
    assert!(
        std::process::Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let output = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .expect("the server stops")
        .unwrap();
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{log}");
    assert!(
        log.contains("closed 1 sessions") && log.contains("checkpointed and closed sales"),
        "{log}"
    );
    let file = dir.0.join("sales.db");
    assert!(wal_is_empty(&file));
    assert_eq!(rows_in_file(&file, "SELECT answer FROM kept"), ["42"]);
}

/// Sessions are in UTC on a computer whose own zone is another, in files opened read-only as well, and with the
/// settings locked. What a client sets or says at its start is what `SHOW` gives back.
#[tokio::test]
async fn sessions_are_in_utc_whatever_the_zone_of_the_computer() {
    let dir = TempDir::new("time-zone");
    let file = dir.0.join("sales.db");
    {
        let database = pintaildb::Database::open(&file, false).unwrap();
        let mut connection = database.connect().unwrap();
        connection
            .query("CREATE TABLE seen AS SELECT to_timestamp(1772407800) AS ts") // 2026-03-01 23:30 UTC
            .unwrap();
    }
    for (read_only, external_access) in [(true, false), (false, false), (false, true)] {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let (salt, salted) = hash_password(PASSWORD);
        let config = format!(
            "listen = \"127.0.0.1:{port}\"\nplaintext = true\nexternal_access = {external_access}\n\
             [[databases]]\nname = \"sales\"\npath = {:?}\nread_only = {read_only}\n\
             [[users]]\nname = \"alice\"\nsalt = \"{}\"\nsalted_password = \"{}\"\ndatabases = [\"sales\"]\n",
            file.display().to_string(),
            to_hex(&salt),
            to_hex(&salted)
        );
        let config_path = dir.0.join("server.toml");
        std::fs::write(&config_path, config).unwrap();
        let _server = tokio::process::Command::new(env!("CARGO_BIN_EXE_pintaildb-server"))
            .args(["serve", "--config"])
            .arg(&config_path)
            .env("TZ", "Asia/Kolkata")
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let address: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let started = Instant::now();
        let client = loop {
            match connect_as(address, "alice", PASSWORD, "sales").await {
                Ok(client) => break client,
                Err(_) if started.elapsed() < Duration::from_secs(20) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(error) => panic!("the server did not start: {error}"),
            }
        };
        let times = "SELECT ts, ts::VARCHAR, ts::DATE, ts::TIMESTAMP, date_trunc('day', ts)::VARCHAR, hour(ts), \
                     now()::VARCHAR LIKE '%+00', current_date = now()::DATE FROM seen";
        let expected = [[
            "2026-03-01 23:30:00+00",
            "2026-03-01 23:30:00+00",
            "2026-03-01",
            "2026-03-01 23:30:00",
            "2026-03-01 00:00:00+00",
            "23",
            "t",
            "t",
        ]
        .map(|value| Some(value.to_string()))];
        assert_eq!(simple_rows(&client, times).await, expected, "read_only {read_only}");
        client.batch_execute("SET TimeZone = 'Asia/Tokyo'").await.unwrap();
        assert_eq!(
            simple_rows(&client, "SHOW TimeZone").await,
            [[Some("Asia/Tokyo".to_string())]]
        );
        assert_eq!(simple_rows(&client, times).await, expected);
        // a zone set for the whole database is used, where the settings are not locked
        let set = client.batch_execute("SET GLOBAL TimeZone = 'Asia/Kolkata'").await;
        assert_eq!(set.is_ok(), external_access, "{set:?}");
        if external_access {
            assert_eq!(
                simple_rows(&client, "SELECT ts::DATE FROM seen").await,
                [[Some("2026-03-02".to_string())]]
            );
        }
    }
}

/// A binary NUMERIC as its unscaled value and scale, decoded here apart from the server's encoder.
#[derive(Debug, PartialEq)]
struct Numeric(i128, i16);

impl<'a> postgres_types::FromSql<'a> for Numeric {
    fn from_sql(_: &postgres_types::Type, raw: &'a [u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        let word = |at: usize| i16::from_be_bytes([raw[at], raw[at + 1]]);
        let (count, weight, sign, scale) = (word(0), word(2), word(4) as u16, word(6));
        let mut unscaled = 0i128;
        // digit i is worth 10000^(weight - i); scaled by 10^scale
        for i in 0..count {
            let exponent = 4 * (i32::from(weight) - i32::from(i)) + i32::from(scale);
            let digit = i128::from(word(8 + 2 * i as usize));
            unscaled += if exponent >= 0 {
                digit * 10i128.pow(exponent as u32)
            } else {
                digit / 10i128.pow((-exponent) as u32)
            };
        }
        Ok(Numeric(if sign == 0x4000 { -unscaled } else { unscaled }, scale))
    }

    fn accepts(ty: &postgres_types::Type) -> bool {
        *ty == postgres_types::Type::NUMERIC
    }
}

/// A binary INTERVAL: months, days, microseconds.
#[derive(Debug, PartialEq)]
struct PgInterval(i32, i32, i64);

impl<'a> postgres_types::FromSql<'a> for PgInterval {
    fn from_sql(_: &postgres_types::Type, raw: &'a [u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        let micros = i64::from_be_bytes(raw[..8].try_into()?);
        let days = i32::from_be_bytes(raw[8..12].try_into()?);
        let months = i32::from_be_bytes(raw[12..16].try_into()?);
        Ok(PgInterval(months, days, micros))
    }

    fn accepts(ty: &postgres_types::Type) -> bool {
        *ty == postgres_types::Type::INTERVAL
    }
}

#[tokio::test]
async fn dates_times_decimals_and_uuids_have_their_postgres_types() {
    use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, Utc};
    use postgres_types::Type;
    let address = start().await;
    let client = connect(address).await;
    let select = "SELECT DATE '2024-02-29' AS d, TIME '12:34:56.789' AS t, \
                  TIMESTAMP '2024-01-01 10:00:00.5' AS ts, TIMESTAMPTZ '2024-01-01 10:00:00+00' AS tz, \
                  INTERVAL '1 year 2 months 3 days 04:05:06' AS iv, 123.45::DECIMAL(10,2) AS dec, \
                  -0.0000000001::DECIMAL(38,10) AS wide, 170141183460469231731687303715884105727::HUGEINT AS huge, \
                  18446744073709551615::UBIGINT AS ubig, '01234567-89ab-cdef-0123-456789abcdef'::UUID AS id, \
                  TIMESTAMP_NS '2024-01-01 00:00:00.123456789' AS ns, [1, 2] AS list";
    let statement = client.prepare(select).await.unwrap();
    let types: Vec<Type> = statement.columns().iter().map(|c| c.type_().clone()).collect();
    assert_eq!(
        types,
        [
            Type::DATE,
            Type::TIME,
            Type::TIMESTAMP,
            Type::TIMESTAMPTZ,
            Type::INTERVAL,
            Type::NUMERIC,
            Type::NUMERIC,
            Type::NUMERIC,
            Type::NUMERIC,
            Type::UUID,
            Type::TIMESTAMP,
            Type::TEXT
        ]
    );
    let row = client.query_one(&statement, &[]).await.unwrap();
    assert_eq!(
        row.get::<_, NaiveDate>(0),
        NaiveDate::from_ymd_opt(2024, 2, 29).unwrap()
    );
    assert_eq!(
        row.get::<_, NaiveTime>(1),
        NaiveTime::from_hms_milli_opt(12, 34, 56, 789).unwrap()
    );
    let ts = NaiveDate::from_ymd_opt(2024, 1, 1)
        .unwrap()
        .and_hms_milli_opt(10, 0, 0, 500)
        .unwrap();
    assert_eq!(row.get::<_, NaiveDateTime>(2), ts);
    assert_eq!(row.get::<_, DateTime<Utc>>(3).to_rfc3339(), "2024-01-01T10:00:00+00:00");
    assert_eq!(row.get::<_, PgInterval>(4), PgInterval(14, 3, 14_706_000_000));
    assert_eq!(row.get::<_, Numeric>(5), Numeric(12_345, 2));
    assert_eq!(row.get::<_, Numeric>(6), Numeric(-1, 10));
    assert_eq!(row.get::<_, Numeric>(7), Numeric(i128::MAX, 0));
    assert_eq!(row.get::<_, Numeric>(8), Numeric(i128::from(u64::MAX), 0));
    assert_eq!(
        row.get::<_, uuid::Uuid>(9).to_string(),
        "01234567-89ab-cdef-0123-456789abcdef"
    );
    assert_eq!(
        row.get::<_, NaiveDateTime>(10).and_utc().timestamp_subsec_micros(),
        123_456
    );
    assert_eq!(row.get::<_, &str>(11), "[1, 2]");

    // the same values in text, as Postgres prints them
    let text = simple_rows(&client, select).await;
    let expected = [
        "2024-02-29",
        "12:34:56.789",
        "2024-01-01 10:00:00.5",
        "2024-01-01 10:00:00+00",
        "1 year 2 mons 3 days 04:05:06",
        "123.45",
        "-0.0000000001",
        "170141183460469231731687303715884105727",
        "18446744073709551615",
        "01234567-89ab-cdef-0123-456789abcdef",
        "2024-01-01 00:00:00.123456",
        "[1, 2]",
    ];
    assert_eq!(text[0], expected.map(|value| Some(value.to_string())));
    assert_eq!(
        simple_rows(
            &client,
            "SELECT 'infinity'::DATE, '-infinity'::TIMESTAMP, DATE '0044-03-15 (BC)', NULL::DATE"
        )
        .await,
        [[
            Some("infinity".to_string()),
            Some("-infinity".to_string()),
            Some("0044-03-15 BC".to_string()),
            None
        ]]
    );
}

#[tokio::test]
async fn date_time_and_uuid_parameters_come_in_binary() {
    use chrono::{NaiveDate, NaiveDateTime};
    let address = start().await;
    let client = connect(address).await;
    let day = NaiveDate::from_ymd_opt(1999, 12, 31).unwrap();
    let moment: NaiveDateTime = day.and_hms_micro_opt(23, 59, 59, 999_999).unwrap();
    let id = uuid::Uuid::parse_str("ffffffff-0000-4000-8000-000000000001").unwrap();
    let row = client
        .query_one(
            "SELECT $1::DATE + 1 AS next, $2::TIMESTAMP + INTERVAL 1 MICROSECOND AS later, $3::UUID::VARCHAR AS id",
            &[&day, &moment, &id],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, NaiveDate>(0), NaiveDate::from_ymd_opt(2000, 1, 1).unwrap());
    assert_eq!(
        row.get::<_, NaiveDateTime>(1),
        NaiveDate::from_ymd_opt(2000, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
    );
    assert_eq!(row.get::<_, &str>(2), "ffffffff-0000-4000-8000-000000000001");
}

#[tokio::test]
async fn execute_with_max_rows_sends_a_result_in_parts() {
    let address = start().await;
    let mut client = connect(address).await;
    let transaction = client.transaction().await.unwrap();
    let statement = transaction.prepare("SELECT i FROM range(100000) t(i)").await.unwrap();
    let portal = transaction.bind(&statement, &[]).await.unwrap();
    let mut seen = Vec::new();
    let mut parts = 0;
    loop {
        let rows = transaction.query_portal(&portal, 30_000).await.unwrap();
        parts += 1;
        let done = rows.len() < 30_000;
        seen.extend(rows.iter().map(|row| row.get::<_, i64>(0)));
        if done {
            break;
        }
    }
    assert_eq!(parts, 4);
    assert_eq!(seen, (0..100_000).collect::<Vec<i64>>());

    // a statement while a portal is suspended closes the portal's result rather than waiting on it
    let open = transaction.bind(&statement, &[]).await.unwrap();
    assert_eq!(transaction.query_portal(&open, 10).await.unwrap().len(), 10);
    let other = tokio::time::timeout(Duration::from_secs(20), transaction.query_one("SELECT 7::INTEGER", &[]))
        .await
        .expect("a statement after a suspended portal runs")
        .unwrap();
    assert_eq!(other.get::<_, i32>(0), 7);
    let closed = transaction.query_portal(&open, 10).await.unwrap_err();
    assert_eq!(sqlstate(&closed), "34000", "{closed:?}");
    // closing the portal's result ended no transaction: the statements after it run, and COMMIT commits
    transaction
        .batch_execute("CREATE TABLE kept (x INTEGER); INSERT INTO kept VALUES (1)")
        .await
        .unwrap();
    transaction.commit().await.unwrap();
    assert_eq!(
        simple_rows(&client, "SELECT count(*) FROM kept").await,
        [[Some("1".to_string())]]
    );
}

/// Fails the test with `error`, which `query` ran into under `protocol`.
fn failed<T>(protocol: &str, query: &str, error: tokio_postgres::Error) -> T {
    let message = error
        .as_db_error()
        .map_or_else(|| error.to_string(), |db| db.message().to_string());
    panic!("{protocol}: {query}\n{message}")
}

/// What Metabase's sync reads about tables, columns and foreign keys, by the queries it sends.
#[tokio::test]
async fn metabase_learns_tables_columns_and_keys() {
    let address = start().await;
    let client = connect(address).await;
    client
        .batch_execute(
            "CREATE TABLE orders (id INTEGER PRIMARY KEY, placed TIMESTAMP, \"Ship to\" VARCHAR NOT NULL, \
             total DECIMAL(10,2), tags VARCHAR[]); \
             COMMENT ON TABLE orders IS 'One row per order'; COMMENT ON COLUMN orders.total IS 'With tax'; \
             INSERT INTO orders SELECT range, NULL, 'x', 1, NULL FROM range(7); \
             CREATE TABLE items (product VARCHAR, order_id INTEGER REFERENCES orders(id)); \
             CREATE VIEW big AS SELECT total FROM orders; \
             CREATE SCHEMA hr; CREATE TABLE hr.orders (x DOUBLE); COMMENT ON COLUMN hr.orders.x IS 'Another'",
        )
        .await
        .unwrap();
    let queries =
        std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/catalog_queries.sql")).unwrap();
    let query = |name: &str| {
        let title = format!("-- Metabase: {name}\n");
        let block = queries
            .split("\n-- next\n")
            .find_map(|block| block.strip_prefix(&title));
        block.unwrap().replace("IN ('main')", "IN ('main', 'hr')")
    };
    // the named columns of a result, NULL as "-"
    let read = |name: &'static str, columns: &'static [usize]| {
        let (client, query) = (&client, query(name));
        async move {
            simple_rows(client, &query)
                .await
                .into_iter()
                .map(|row| {
                    columns
                        .iter()
                        .map(|&c| row[c].clone().unwrap_or("-".into()))
                        .collect::<Vec<_>>()
                        .join("|")
                })
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        read("tables", &[0, 1, 2, 3, 4]).await,
        [
            "hr|orders|TABLE|-|-",
            "main|items|TABLE|-|-",
            "main|orders|TABLE|One row per order|7",
            "main|big|VIEW|-|-",
        ]
    );
    // schema, table, column, type, whether it is the primary key, comment, whether a value is required
    assert_eq!(
        read("fields", &[3, 4, 0, 1, 5, 6, 7]).await,
        [
            "hr|orders|x|float8|f|Another|f",
            "main|big|total|numeric|f|-|f",
            "main|items|product|varchar|f|-|f",
            "main|items|order_id|int4|f|-|f",
            "main|orders|id|int4|t|-|t",
            "main|orders|placed|timestamp|f|-|f",
            "main|orders|Ship to|varchar|f|-|t",
            "main|orders|total|numeric|f|With tax|f",
            "main|orders|tags|list|f|-|f",
        ]
    );
    assert_eq!(
        read("foreign keys", &[0, 1, 2, 3, 4, 5]).await,
        ["main|items|order_id|main|orders|id"]
    );
    let privileges = read("privileges", &[1, 2, 4]).await;
    assert!(privileges.contains(&"main|big|t".to_string()), "{privileges:?}");
}

/// With another database attached that has tables of the same names, Metabase reads the tables, comments and keys of
/// the one it is connected to.
#[tokio::test]
async fn metabase_reads_the_database_it_is_connected_to() {
    let mut config = test_config();
    config.external_access = true;
    let client = connect(start_with(config).await).await;
    client
        .batch_execute(
            "ATTACH ':memory:' AS other; CREATE TABLE other.main.orders (a INTEGER, b INTEGER PRIMARY KEY); \
             CREATE TABLE other.main.items (x INTEGER, y INTEGER REFERENCES orders(b)); \
             COMMENT ON TABLE other.main.orders IS 'wrong'; COMMENT ON COLUMN other.main.orders.b IS 'wrong'; \
             INSERT INTO other.main.orders SELECT 1, range FROM range(9); \
             CREATE TABLE orders (id INTEGER PRIMARY KEY, total DOUBLE); \
             CREATE TABLE items (order_id INTEGER REFERENCES orders(id)); \
             COMMENT ON TABLE orders IS 'right'; COMMENT ON COLUMN orders.total IS 'right'; \
             INSERT INTO orders VALUES (1, 2)",
        )
        .await
        .unwrap();
    let queries =
        std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/catalog_queries.sql")).unwrap();
    let query = |name: &str| {
        let title = format!("-- Metabase: {name}\n");
        let block = queries
            .split("\n-- next\n")
            .find_map(|block| block.strip_prefix(&title));
        block.unwrap().to_string()
    };
    let some = |s: &str| Some(s.to_string());
    assert_eq!(
        simple_rows(&client, &query("tables")).await,
        [
            [some("main"), some("items"), some("TABLE"), None, None],
            [some("main"), some("orders"), some("TABLE"), some("right"), some("1")],
        ]
    );
    assert_eq!(
        simple_rows(&client, &query("foreign keys")).await,
        [["main", "items", "order_id", "main", "orders", "id"].map(some)]
    );
    let fields = simple_rows(&client, &query("fields")).await;
    let names: Vec<_> = fields.iter().map(|row| row[0].clone().unwrap()).collect();
    assert_eq!(names, ["order_id", "id", "total"]);
    let comments: Vec<_> = fields
        .iter()
        .filter_map(|row| Some((row[0].clone()?, row[6].clone()?)))
        .collect();
    assert_eq!(comments, [("total".to_string(), "right".to_string())]);
}

/// What the Postgres JDBC driver reads about keys, indexes, types and functions, by the queries it sends.
#[tokio::test]
async fn jdbc_learns_keys_indexes_types_and_functions() {
    let client = connect(start().await).await;
    client
        .batch_execute(
            "CREATE TABLE orders (city VARCHAR, \"Order no\" INTEGER, year INTEGER, tags VARCHAR[], code VARCHAR UNIQUE, \
             PRIMARY KEY (year, \"Order no\")); CREATE INDEX by_city ON orders (city, year); \
             CREATE TABLE items (no INTEGER, y INTEGER, FOREIGN KEY (y, no) REFERENCES orders(year, \"Order no\"))",
        )
        .await
        .unwrap();
    let queries =
        std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/catalog_queries.sql")).unwrap();
    // the named columns of a result, NULL as "-"
    let read = |name: &'static str, columns: &'static [usize]| {
        let title = format!("-- JDBC: {name}\n");
        let query = (queries
            .split("\n-- next\n")
            .find_map(|block| block.strip_prefix(&title)))
        .unwrap();
        let client = &client;
        async move {
            let rows = simple_rows(client, query).await;
            (rows.into_iter())
                .map(|row| {
                    columns
                        .iter()
                        .map(|&c| row[c].clone().unwrap_or("-".into()))
                        .collect::<Vec<_>>()
                        .join("|")
                })
                .collect::<Vec<_>>()
        }
    };
    // column, its place in the key, the key's name
    assert_eq!(
        read("primary keys", &[3, 4, 5]).await,
        [
            "year|1|orders_year_order no_pkey",
            "Order no|2|orders_year_order no_pkey"
        ]
    );
    // whether it repeats, the index's name, the column's place in it, the column
    assert_eq!(
        read("indexes", &[3, 5, 7, 8]).await,
        [
            "f|orders_code_key|1|code",
            "f|orders_year_order no_pkey|1|year",
            "f|orders_year_order no_pkey|2|Order no",
            "t|by_city|1|city",
            "t|by_city|2|year",
        ]
    );
    assert_eq!(read("row identifier", &[0]).await, ["Order no", "year"]);
    let types = read("types", &[0, 1]).await;
    for known in ["int4|23", "varchar|1043", "text|25", "name|19"] {
        assert_eq!(types.iter().filter(|t| *t == known).count(), 1, "{known} in {types:?}");
    }
    assert!(
        read("functions", &[1, 2])
            .await
            .contains(&"pg_catalog|substring".to_string())
    );
    assert!(
        read("function columns", &[2, 4])
            .await
            .contains(&"substring|1043 20".to_string())
    );
    let rows = |sql: &'static str| simple_rows(&client, sql);
    let some = |s: &str| Some(s.to_string());
    assert_eq!(
        rows("SELECT conname, conkey::VARCHAR, confkey::VARCHAR, confrelid = 'orders'::regclass FROM pg_constraint WHERE contype = 'f'").await,
        [[some("items_y_no_year_order no_fkey"), some("[2, 1]"), some("[3, 2]"), some("t")]]
    );
    // a column whose type Postgres doesn't have is listed too
    assert_eq!(
        rows("SELECT t.typname FROM pg_attribute a JOIN pg_type t ON t.oid = a.atttypid WHERE a.attname = 'tags'")
            .await,
        [[some("list")]]
    );
    assert_eq!(
        rows("SELECT current_setting('server_version_num')::INT >= 160000, (SELECT setting FROM pg_catalog.pg_settings WHERE name = 'max_index_keys')").await,
        [[some("t"), some("32")]]
    );
    client
        .batch_execute("SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED")
        .await
        .unwrap();
    for (refused, why) in [
        ("ISOLATION LEVEL SERIALIZABLE", "the strongest is REPEATABLE READ"),
        ("READ ONLY", "BEGIN TRANSACTION READ ONLY"),
    ] {
        let set = format!("SET SESSION CHARACTERISTICS AS TRANSACTION {refused}");
        let error = client.batch_execute(&set).await.unwrap_err();
        let message = error.as_db_error().unwrap().message();
        assert!(message.contains(why), "{message}");
    }
}

/// What Grafana's query builder lists: the tables, with the schema of those outside the search path, and the columns of
/// one, with the type names of Postgres, by which it chooses its filters.
#[tokio::test]
async fn grafana_s_query_builder_lists_tables_and_columns() {
    let client = connect(start().await).await;
    client
        .batch_execute(
            "CREATE TABLE orders (at_time TIMESTAMP, \"Ship to\" VARCHAR, total DECIMAL(10,2), n INTEGER, paid BOOLEAN); \
             CREATE TABLE \"Old orders\" (x DOUBLE); CREATE SCHEMA hr; CREATE TABLE hr.staff (born DATE, orders BIGINT); \
             CREATE VIEW big AS SELECT * FROM orders",
        )
        .await
        .unwrap();
    let queries =
        std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/catalog_queries.sql")).unwrap();
    let query = |name: &str| {
        let title = format!("-- Grafana: {name}\n");
        let block = queries
            .split("\n-- next\n")
            .find_map(|block| block.strip_prefix(&title));
        block.unwrap().to_string()
    };
    let read = |query: String| {
        let client = &client;
        async move {
            let rows = simple_rows(client, &query).await;
            (rows.into_iter())
                .map(|row| {
                    row.into_iter()
                        .map(|value| value.unwrap())
                        .collect::<Vec<_>>()
                        .join("|")
                })
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        read(query("tables")).await,
        ["\"Old orders\"", "big", "orders", "hr.staff"]
    );
    let orders = [
        "at_time|timestamp without time zone",
        "\"Ship to\"|character varying",
        "total|numeric",
        "n|integer",
        "paid|boolean",
    ];
    assert_eq!(read(query("columns")).await, orders);
    let of = |table: &str| query("columns").replace("'orders'", &format!("'{table}'"));
    assert_eq!(read(of("hr.staff")).await, ["born|date", "orders|bigint"]);
    assert_eq!(read(of("\"Old orders\"")).await, ["x|double precision"]);
    client.batch_execute("SET search_path = 'hr'").await.unwrap();
    assert_eq!(
        read(query("tables")).await,
        ["staff", "main.\"Old orders\"", "main.big", "main.orders"]
    );
}

/// `information_schema` has the database a client is connected to and its temporary tables, not the other attached ones.
#[tokio::test]
async fn information_schema_has_the_connected_database() {
    let mut config = test_config();
    config.external_access = true;
    let client = connect(start_with(config).await).await;
    client
        .batch_execute(
            "ATTACH ':memory:' AS other; CREATE SCHEMA other.hr; \
             CREATE TABLE other.main.orders (b INTEGER PRIMARY KEY, CHECK (b > 0)); CREATE VIEW other.main.v AS SELECT 1; \
             CREATE TABLE other.main.items (y INTEGER REFERENCES orders(b)); \
             CREATE TABLE orders (id INTEGER); CREATE TEMP TABLE mine (t INTEGER)",
        )
        .await
        .unwrap();
    let count = |sql: &'static str| {
        let client = &client;
        async move {
            simple_rows(client, &format!("SELECT count(*) FROM {sql}")).await[0][0]
                .clone()
                .unwrap()
        }
    };
    assert_eq!(
        count("information_schema.tables WHERE table_name IN ('orders', 'items', 'v')").await,
        "1"
    );
    assert_eq!(
        count("information_schema.columns WHERE table_name IN ('orders', 'items', 'v')").await,
        "1"
    );
    assert_eq!(count("information_schema.tables WHERE table_name = 'mine'").await, "1");
    assert_eq!(count("information_schema.schemata WHERE schema_name = 'hr'").await, "0");
    assert_eq!(count("information_schema.views WHERE table_name = 'v'").await, "0");
    for view in [
        "table_constraints",
        "key_column_usage",
        "constraint_column_usage",
        "constraint_table_usage",
        "check_constraints",
        "referential_constraints",
    ] {
        let rows = simple_rows(&client, &format!("SELECT count(*) FROM information_schema.{view}")).await;
        assert_eq!(rows[0][0].as_deref(), Some("0"), "{view}");
    }
    // a name alone is that of the connected database's table
    assert_eq!(
        count("pg_attribute WHERE attrelid = 'orders'::regclass AND attname = 'id'").await,
        "1"
    );
    // another one is listed once it is the one in use
    client.batch_execute("USE other").await.unwrap();
    assert_eq!(
        count("information_schema.columns WHERE table_name IN ('orders', 'items')").await,
        "2"
    );
    assert_eq!(count("information_schema.key_column_usage").await, "2");
}

/// The SQL of Metabase's query builder: dates by day, week and month, and the days before today.
#[tokio::test]
async fn questions_of_metabase_s_query_builder_run() {
    let address = start().await;
    let client = connect(address).await;
    client
        .batch_execute(
            "CREATE TABLE orders (placed TIMESTAMP, seen TIMESTAMPTZ, amount DECIMAL(10,2)); INSERT INTO orders VALUES \
             ('2026-03-01 10:00', '2026-03-01 23:30+00', 10), ('2026-03-09 11:00', '2026-03-10 00:30+00', 20), \
             (now()::TIMESTAMP - INTERVAL 1 DAY, now() - INTERVAL 1 DAY, 30)",
        )
        .await
        .unwrap();
    let rows = |sql: &'static str| simple_rows(&client, sql);
    let some = |s: &str| Some(s.to_string());
    assert_eq!(
        rows(
            r#"SELECT CAST(DATE_TRUNC('month', "main"."orders"."placed") AS date) AS "placed", AVG("main"."orders"."amount") AS "avg"
            FROM "main"."orders" WHERE "main"."orders"."placed" < date '2026-04-01'
            GROUP BY CAST(DATE_TRUNC('month', "main"."orders"."placed") AS date) ORDER BY 1"#
        )
        .await,
        [[some("2026-03-01"), some("15.0")]]
    );
    assert_eq!(
        rows(
            r#"SELECT CAST("main"."orders"."seen" AS date) AS "seen", COUNT(*) AS "count" FROM "main"."orders"
            WHERE "main"."orders"."placed" < date '2026-04-01' GROUP BY CAST("main"."orders"."seen" AS date) ORDER BY 1"#
        )
        .await,
        [[some("2026-03-01"), some("1")], [some("2026-03-10"), some("1")]]
    );
    assert_eq!(
        rows(
            r#"SELECT SUM("main"."orders"."amount") FROM "main"."orders"
            WHERE ("main"."orders"."placed" >= CAST((NOW() + INTERVAL '-30 day') AS date)) AND ("main"."orders"."placed" < CAST((NOW() + INTERVAL '1 day') AS date))"#
        )
        .await,
        [[some("30.00")]]
    );
    // the zone is UTC, whatever that of the computer
    assert_eq!(
        rows("SELECT (TIMESTAMPTZ '2026-03-01 23:30+00')::VARCHAR, TIMESTAMPTZ '2026-03-01 23:30+00' AT TIME ZONE 'Asia/Kolkata'").await,
        [[some("2026-03-01 23:30:00+00"), some("2026-03-02 05:00:00")]]
    );
}

/// The catalog queries of psql, pgjdbc, SQLAlchemy, DBeaver and Metabase (`tests/catalog_queries.sql`) run, and are described
/// by the extended protocol; and they say what Postgres would about the tables they look at.
#[tokio::test]
async fn catalog_queries_of_postgres_clients_run() {
    let address = start().await;
    let client = connect(address).await;
    client
        .batch_execute(
            "CREATE TABLE orders (id INTEGER PRIMARY KEY, customer VARCHAR NOT NULL, total DECIMAL(10,2) DEFAULT 0, \
             placed DATE); CREATE INDEX orders_placed ON orders (placed); \
             CREATE VIEW big AS SELECT * FROM orders WHERE total > 100; CREATE SCHEMA hr; \
             CREATE TABLE hr.staff (name VARCHAR); CREATE SEQUENCE seq1",
        )
        .await
        .unwrap();
    let oid = |rows: Vec<Vec<Option<String>>>| rows[0][0].clone().unwrap();
    let relation = |name: &'static str| {
        let client = &client;
        async move {
            oid(simple_rows(
                client,
                &format!("SELECT oid FROM pg_catalog.pg_class WHERE relname = '{name}'"),
            )
            .await)
        }
    };
    let oids = [
        ("__ORDERS__", relation("orders").await),
        ("__BIG__", relation("big").await),
        ("__SEQ1__", relation("seq1").await),
        (
            "__MAIN__",
            oid(simple_rows(
                &client,
                "SELECT oid FROM pg_catalog.pg_namespace WHERE nspname = 'main'",
            )
            .await),
        ),
    ];
    let queries =
        std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/catalog_queries.sql")).unwrap();
    let mut count = 0;
    for block in queries.split("\n-- next\n") {
        let mut query: String = block
            .lines()
            .filter(|line| !line.starts_with("-- "))
            .collect::<Vec<_>>()
            .join("\n");
        if query.trim().is_empty() {
            continue;
        }
        for (placeholder, oid) in &oids {
            query = query.replace(placeholder, oid);
        }
        client
            .simple_query(&query)
            .await
            .unwrap_or_else(|error| failed("simple", &query, error));
        // the extended protocol describes the result first, which goes another way through the server
        client
            .prepare(query.trim().trim_end_matches(';'))
            .await
            .unwrap_or_else(|error| failed("prepare", &query, error));
        count += 1;
    }
    assert!(count > 70, "{count} queries");

    // what psql's \dt, \l and \d show
    let tables = simple_rows(
        &client,
        "SELECT n.nspname, c.relname, pg_catalog.pg_get_userbyid(c.relowner) FROM pg_catalog.pg_class c \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('r','p','') \
         AND n.nspname <> 'pg_catalog' AND pg_catalog.pg_table_is_visible(c.oid) ORDER BY 1, 2",
    )
    .await;
    let some = |s: &str| Some(s.to_string());
    assert_eq!(
        tables,
        [
            [some("hr"), some("staff"), some("pintaildb")],
            [some("main"), some("orders"), some("pintaildb")]
        ]
    );
    assert_eq!(
        simple_rows(&client, "SELECT d.datname FROM pg_catalog.pg_database d ORDER BY 1").await,
        [[some("sales")]]
    );
    assert_eq!(
        simple_rows(&client, "SELECT current_database(), current_catalog").await,
        [[some("sales"), some("sales")]]
    );
    let version = simple_rows(&client, "SELECT pg_catalog.version()").await;
    assert!(
        version[0][0]
            .as_ref()
            .unwrap()
            .starts_with("PostgreSQL 16.0 (PintailDB "),
        "{version:?}"
    );
    assert_eq!(
        simple_rows(
            &client,
            &format!("SELECT pg_catalog.pg_get_viewdef({}, true)", oids[1].1)
        )
        .await,
        [[some("SELECT * FROM orders WHERE (total > 100);")]]
    );
    assert_eq!(
        simple_rows(
            &client,
            "SELECT 'orders'::regclass = 'main.orders'::pg_catalog.regclass, quote_ident('Mixed')"
        )
        .await,
        [[some("t"), some("\"Mixed\"")]]
    );
}

/// The server binary with `[log] format = "json"`: one line per statement with its session, user, database, command,
/// rows, duration and outcome; the session's opening and close; failed logins. Never the SQL or its values.
#[cfg(unix)]
#[tokio::test]
async fn the_log_has_a_line_per_statement_and_no_sql() {
    let dir = TempDir::new("log");
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let (salt, salted) = hash_password(PASSWORD);
    let config = format!(
        "listen = \"127.0.0.1:{port}\"\nplaintext = true\nshutdown_grace_ms = 200\n[log]\nformat = \"json\"\n\
         [[users]]\nname = \"alice\"\nsalt = \"{}\"\nsalted_password = \"{}\"\ndatabases = [\"sales\"]\n",
        to_hex(&salt),
        to_hex(&salted)
    );
    let config_path = dir.0.join("server.toml");
    std::fs::write(&config_path, config).unwrap();
    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_pintaildb-server"))
        .args(["serve", "--config"])
        .arg(&config_path)
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let address: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let started = Instant::now();
    let client = loop {
        match connect_as(address, "alice", PASSWORD, "sales").await {
            Ok(client) => break client,
            Err(_) if started.elapsed() < Duration::from_secs(20) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(error) => panic!("the server did not start: {error}"),
        }
    };
    assert!(connect_as(address, "alice", "wrong password", "sales").await.is_err());
    client
        .batch_execute("CREATE TABLE people (email VARCHAR); INSERT INTO people VALUES ('secret@example.com')")
        .await
        .unwrap();
    assert_eq!(
        simple_rows(&client, "SELECT * FROM people WHERE email = 'secret@example.com'")
            .await
            .len(),
        1
    );
    let statement = client
        .prepare("SELECT email FROM people WHERE email = $1")
        .await
        .unwrap();
    assert_eq!(
        client.query(&statement, &[&"secret@example.com"]).await.unwrap().len(),
        1
    );
    assert!(
        client
            .simple_query("SELECT CAST('secret@example.com' AS INTEGER)")
            .await
            .is_err()
    );
    drop(client);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let pid = child.id().unwrap().to_string();
    assert!(
        std::process::Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let output = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .expect("the server stops")
        .unwrap();
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{log}");
    assert!(!log.contains("secret@example.com"), "a value reached the log:\n{log}");
    let lines: Vec<serde_json::Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|error| panic!("{error}: {line}")))
        .collect();
    let messages =
        |message: &str| -> Vec<&serde_json::Value> { lines.iter().filter(|line| line["message"] == message).collect() };
    let statements = messages("statement");
    let commands: Vec<(&str, u64, &str)> = statements
        .iter()
        .map(|line| {
            assert_eq!(line["user"], "alice", "{line}");
            assert_eq!(line["database"], "sales", "{line}");
            assert!(line["duration_ms"].as_f64().unwrap() >= 0.0, "{line}");
            assert!(line["session"].as_i64().is_some(), "{line}");
            (
                line["command"].as_str().unwrap(),
                line["rows"].as_u64().unwrap(),
                line["outcome"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        commands,
        [
            ("CREATE TABLE", 0, "ok"),
            ("INSERT", 1, "ok"),
            ("SELECT", 1, "ok"),
            ("SELECT", 1, "ok"),
            ("SELECT", 0, "error")
        ],
        "{log}"
    );
    assert_eq!(statements[4]["sqlstate"], "22P02", "{log}");
    assert_eq!(messages("session opened").len(), 1, "{log}");
    let closed = messages("session closed");
    assert_eq!(closed.len(), 1, "{log}");
    assert_eq!(closed[0]["statements"], 5, "{log}");
    let failed = messages("login failed");
    assert_eq!(failed.len(), 1, "{log}");
    assert_eq!(failed[0]["user"], "alice", "{log}");
    assert_eq!(messages("checkpointed and closed sales").len(), 1, "{log}");
}

/// `/metrics` has the memory of each open database; a scrape while a long query runs answers all the same.
#[tokio::test]
async fn metrics_have_the_memory_of_each_database() {
    let mut config = test_config();
    config.limits.memory_limit = Some("300MB".into());
    let (server, address) = start_server(config).await;
    let http_address = start_http(&server).await;
    let (_, metrics) = http(http_address, "GET", "/metrics").await;
    assert!(
        !metrics.contains("pintaildb_memory_used_bytes{"),
        "no database is open yet:\n{metrics}"
    );
    let client = connect(address).await;
    simple_rows(&client, "CREATE TABLE t AS SELECT range AS i FROM range(1000000)").await;
    simple_rows(&client, "SELECT sum(i) FROM t").await;
    let (status, metrics) = http(http_address, "GET", "/metrics").await;
    assert_eq!(status, 200);
    // present; what it reads depends on what the buffer pool accounts for, which is not table data yet
    assert!(
        sample(&metrics, "pintaildb_memory_used_bytes{database=\"sales\"}") >= 0.0,
        "{metrics}"
    );
    // the engine prints the limit rounded ("286.1 MiB"), so it comes back within a tenth of a MiB
    let limit = sample(&metrics, "pintaildb_memory_limit_bytes{database=\"sales\"}");
    assert!((limit - 300_000_000.0).abs() < 110_000.0, "{limit}");
    assert_eq!(
        sample(&metrics, "pintaildb_temporary_storage_bytes{database=\"sales\"}"),
        0.0
    );
    // a query that runs on every thread does not hold up the scrape
    let cancel = client.cancel_token();
    let long = tokio::spawn(async move {
        client
            .simple_query("SELECT count(*) FROM range(1000000000000) t(i) WHERE i % 7 = 3")
            .await
            .is_err()
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    let (status, metrics) = http(http_address, "GET", "/metrics").await;
    assert_eq!(status, 200);
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    assert!(metrics.contains("pintaildb_queries_running 1"), "{metrics}");
    cancel.cancel_query(NoTls).await.unwrap();
    assert!(long.await.unwrap());
}

/// `[backup]`: a round copies each changed database to a file of its own that opens with what was committed, skips
/// one that has not changed, keeps the newest `keep`, and gives the clients no path to the backups.
#[tokio::test]
async fn backups_hold_the_data_and_only_the_newest_are_kept() {
    let data = TempDir::new("backup-data");
    let backups = TempDir::new("backup-files");
    let mut config = test_config();
    config.data_dir = Some(data.0.clone());
    config.backup = Some(pintaildb_server::config::Backup {
        dir: backups.0.clone(),
        interval_minutes: 60,
        keep: 2,
    });
    let (server, address) = start_server(config).await;
    let http_address = start_http(&server).await;
    let client = connect(address).await;
    simple_rows(&client, "CREATE TABLE t AS SELECT range AS i FROM range(1000)").await;
    let round = || {
        let server = server.clone();
        async move {
            // a backup is named by its second, and a file written in that second counts as changed
            tokio::time::sleep(Duration::from_millis(1100)).await;
            tokio::task::spawn_blocking(move || server.back_up()).await.unwrap()
        }
    };
    let first = round().await;
    assert!(first.failed.is_empty(), "{first:?}");
    assert_eq!(first.written.len(), 1, "{first:?}");
    let (name, file) = &first.written[0];
    assert_eq!(name, "sales");
    assert_eq!(file.parent().unwrap(), backups.0.join("sales"));
    assert_eq!(rows_in_file(file, "SELECT count(*) FROM t"), ["1000"]);
    // the backup was attached for the copy only
    assert_eq!(
        simple_rows(
            &client,
            "SELECT count(*) FROM pintaildb_databases() WHERE database_name = 'pintaildb_backup'"
        )
        .await,
        [[Some("0".to_string())]]
    );
    // nor can a client reach it by its path
    let attach = format!("ATTACH '{}' AS stolen", file.display());
    assert!(client.simple_query(&attach).await.is_err());

    let unchanged = round().await;
    assert!(unchanged.written.is_empty(), "{unchanged:?}");
    assert_eq!(unchanged.unchanged, ["sales"]);

    for rows in [10, 20] {
        simple_rows(&client, &format!("INSERT INTO t SELECT range FROM range({rows})")).await;
        let report = round().await;
        assert_eq!(report.written.len(), 1, "{report:?}");
    }
    let mut kept: Vec<String> = std::fs::read_dir(backups.0.join("sales"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    kept.sort();
    assert_eq!(kept.len(), 2, "{kept:?}");
    assert!(
        kept.iter()
            .all(|name| name.starts_with("sales-") && name.ends_with(".db")),
        "{kept:?}"
    );
    let newest = backups.0.join("sales").join(&kept[1]);
    assert_eq!(rows_in_file(&newest, "SELECT count(*) FROM t"), ["1030"]);
    let (_, metrics) = http(http_address, "GET", "/metrics").await;
    assert!(
        metrics.contains("pintaildb_backups_total{outcome=\"ok\"} 3\n"),
        "{metrics}"
    );
    assert!(
        metrics.contains("pintaildb_backups_total{outcome=\"failed\"} 0\n"),
        "{metrics}"
    );
}

/// `[backup]` is refused without a data directory, or inside it.
#[test]
fn backup_needs_its_own_directory_outside_the_data() {
    let backup = |dir: &str| {
        Some(pintaildb_server::config::Backup {
            dir: dir.into(),
            interval_minutes: 60,
            keep: 2,
        })
    };
    let mut config = test_config();
    config.backup = backup("/var/backups/pintaildb");
    assert!(config.check().unwrap_err().contains("data_dir"));
    config.data_dir = Some("/var/lib/pintaildb".into());
    assert!(config.check().is_ok());
    config.backup = backup("/var/lib/pintaildb/backups");
    assert!(config.check().unwrap_err().contains("outside"));
}

/// The lines of an audit file, each a JSON object; waits up to 5 s for one matching `until`, if given.
async fn audit_lines(path: &std::path::Path, until: impl Fn(&serde_json::Value) -> bool) -> Vec<serde_json::Value> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let lines: Vec<serde_json::Value> = text.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        if lines.iter().any(&until) || Instant::now() > deadline {
            return lines;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn the_audit_log_has_logins_statements_and_sessions() {
    use pintaildb_server::config::{Audit, AuditStatements};
    let dir = TempDir::new("audit");
    let path = dir.0.join("audit.jsonl");
    let mut config = test_config();
    config.audit = Some(Audit {
        path: path.clone(),
        statements: AuditStatements::All,
    });
    let address = start_with(config).await;
    let error = connect_as(address, "alice", "wrong", "sales").await.unwrap_err();
    assert!(error.to_lowercase().contains("password"), "{error}");
    let client = connect(address).await;
    client
        .batch_execute("CREATE TABLE t (s VARCHAR);\nINSERT INTO t VALUES ('a\"b')")
        .await
        .unwrap();
    let count: i64 = client
        .query_one("SELECT count(*) FROM t WHERE s <> $1", &[&"a secret value"])
        .await
        .unwrap()
        .get(0);
    assert_eq!(count, 1);
    assert!(client.simple_query("SELECT * FROM missing").await.is_err());
    drop(client);

    let lines = audit_lines(&path, |line| line["event"] == "session closed").await;
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("a secret value"), "parameter values are never written");
    let failed = &lines[0];
    assert_eq!(
        (
            &failed["event"],
            &failed["outcome"],
            &failed["user"],
            &failed["protocol"]
        ),
        (&"login".into(), &"failed".into(), &"alice".into(), &"postgres".into()),
        "{failed}"
    );
    let ok = &lines[1];
    assert_eq!(
        (&ok["event"], &ok["outcome"], &ok["database"]),
        (&"login".into(), &"ok".into(), &"sales".into())
    );
    let session = ok["session"].clone();
    let statements: Vec<_> = lines.iter().filter(|line| line["event"] == "statement").collect();
    let sql: Vec<_> = statements.iter().map(|line| line["sql"].as_str().unwrap()).collect();
    assert_eq!(
        sql,
        [
            "CREATE TABLE t (s VARCHAR);",
            "INSERT INTO t VALUES ('a\"b')",
            "SELECT count(*) FROM t WHERE s <> $1",
            "SELECT * FROM missing"
        ]
    );
    for line in &statements {
        assert_eq!(
            (&line["session"], &line["user"], &line["protocol"]),
            (&session, &"alice".into(), &"postgres".into())
        );
        assert!(
            line["time"].as_str().unwrap().ends_with('Z') && line["client"].as_str().unwrap().contains("127.0.0.1")
        );
    }
    assert_eq!(
        (&statements[1]["command"], &statements[1]["rows"]),
        (&"INSERT".into(), &1.into())
    );
    assert_eq!(
        (&statements[3]["outcome"], &statements[3]["sqlstate"]),
        (&"error".into(), &"42P01".into())
    );
    let closed = lines.last().unwrap();
    assert_eq!(
        (&closed["event"], &closed["session"], &closed["statements"]),
        (&"session closed".into(), &session, &4.into())
    );
    assert_eq!(closed["ended"], "client");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    // `changes` leaves out what only reads; the file is appended to
    let mut config = test_config();
    config.audit = Some(Audit {
        path: path.clone(),
        statements: AuditStatements::Changes,
    });
    let address = start_with(config).await;
    let client = connect(address).await;
    client
        .batch_execute("SELECT 1; CREATE TABLE u (n INTEGER); SHOW TABLES")
        .await
        .unwrap();
    drop(client);
    let after = audit_lines(&path, |line| {
        line["event"] == "session closed" && line["statements"] == 3
    })
    .await;
    let sql: Vec<_> = after[lines.len()..]
        .iter()
        .filter_map(|line| line["sql"].as_str())
        .collect();
    assert_eq!(sql, ["CREATE TABLE u (n INTEGER);"]);
}

/// `[tenants.sales]` quotas hold for database `sales` only: its sessions, its running queries, and its settings.
/// Another database keeps `[limits]`, and runs while `sales` is at its quota.
#[tokio::test]
async fn a_tenants_quotas_hold_for_its_database_only() {
    use pintaildb_server::config::Tenant;
    let mut config = test_config();
    config.users[0].databases = vec!["sales".into(), "hr".into()];
    config.limits.queue_timeout_ms = 500;
    config.tenants.insert(
        "sales".into(),
        Tenant {
            max_connections: Some(2),
            max_running_queries: Some(1),
            statement_timeout_ms: Some(1_500),
            memory_limit: Some("512MB".into()),
            threads: Some(2),
            max_database_size: None,
        },
    );
    let address = start_with(config).await;
    let busy = connect(address).await;
    let other = connect(address).await;
    let hr = connect_as(address, "alice", PASSWORD, "hr").await.unwrap();
    for client in [&busy, &other, &hr] {
        simple_rows(client, "SELECT 0").await;
    }

    // its settings, and not the other database's
    let setting = async |client: &Client, name: &str| {
        simple_rows(client, &format!("SELECT current_setting('{name}')")).await[0][0].clone()
    };
    assert_eq!(setting(&other, "threads").await.as_deref(), Some("2"));
    assert_eq!(setting(&other, "max_execution_time").await.as_deref(), Some("1500"));
    let hr_timeout = setting(&hr, "max_execution_time").await;
    assert!(matches!(hr_timeout.as_deref(), None | Some("0")), "{hr_timeout:?}");
    assert_ne!(
        setting(&other, "memory_limit").await,
        setting(&hr, "memory_limit").await
    );

    // a third session of `sales` is refused; `hr` still takes one
    let error = connect_as(address, "alice", PASSWORD, "sales").await.unwrap_err();
    assert!(error.contains("too many clients") && error.contains("sales"), "{error}");
    let hr2 = connect_as(address, "alice", PASSWORD, "hr").await.unwrap();

    // one query of `sales` runs at once; `hr`'s run beside it
    let long = tokio::spawn(async move {
        let result = busy
            .simple_query("SELECT count(*) FROM range(1000000000000) t(i) WHERE i % 7 = 3")
            .await
            .map(drop)
            .map_err(|error| sqlstate(&error));
        (busy, result)
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let error = other.simple_query("SELECT 1").await.unwrap_err();
    assert_eq!(sqlstate(&error), "53000", "{error:?}");
    let message = error.as_db_error().unwrap().message();
    assert!(message.contains("tenants.sales.max_running_queries = 1"), "{message}");
    assert_eq!(simple_rows(&hr2, "SELECT 2").await, [[Some("2".to_string())]]);
    // the tenant's statement timeout ends the long query
    let (busy, result) = long.await.unwrap();
    assert_eq!(result, Err("57014".to_string()));
    assert_eq!(simple_rows(&other, "SELECT 3").await, [[Some("3".to_string())]]);

    // a session that ends gives its place back
    drop(busy);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match connect_as(address, "alice", PASSWORD, "sales").await {
            Ok(_) => break,
            Err(error) => assert!(Instant::now() < deadline, "{error}"),
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A JWT for `email`, valid for `seconds` more, signed by `key`, and the JWKS document of `key` (key id `k1`).
fn jwt(key: &ring::signature::EcdsaKeyPair, email: &str, seconds: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let claims =
        serde_json::json!({"iss": "https://id.example", "aud": "pintaildb", "exp": now + seconds, "email": email});
    signed(key, &claims)
}

/// `claims` as a JWT signed by `key` (key id `k1`).
fn signed(key: &ring::signature::EcdsaKeyPair, claims: &serde_json::Value) -> String {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let header = serde_json::json!({"alg": "ES256", "kid": "k1"});
    let message = format!("{}.{}", b64.encode(header.to_string()), b64.encode(claims.to_string()));
    let signature = key.sign(&ring::rand::SystemRandom::new(), message.as_bytes()).unwrap();
    format!("{message}.{}", b64.encode(signature.as_ref()))
}

fn es256_key() -> (ring::signature::EcdsaKeyPair, String) {
    use base64::Engine;
    use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
    let random = ring::rand::SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &random).unwrap();
    let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &random).unwrap();
    let point = key.public_key().as_ref().to_vec();
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let jwks = serde_json::json!({"keys": [{"kty": "EC", "crv": "P-256", "kid": "k1",
        "x": b64.encode(&point[1..33]), "y": b64.encode(&point[33..65])}]});
    (key, jwks.to_string())
}

/// With `[oidc]`, a user without a password logs in over the Postgres protocol with a JWT as its password (cleartext
/// password authentication, inside TLS when the server has it); the token must name that user. Users with a password
/// keep SCRAM.
#[tokio::test]
async fn a_user_without_a_password_logs_in_with_a_jwt() {
    let (key, jwks) = es256_key();
    let dir = TempDir::new("pg-jwt");
    let jwks_path = dir.0.join("jwks.json");
    std::fs::write(&jwks_path, jwks).unwrap();
    let mut config = test_config();
    config.oidc = Some(pintaildb_server::config::Oidc {
        issuer: "https://id.example".into(),
        audience: "pintaildb".into(),
        jwks_path: Some(jwks_path),
        jwks_uri: None,
        jwks_ca_path: None,
        jwks_refresh_secs: 300,
        user_claim: "email".into(),
        leeway_secs: 0,
        databases_claim: None,
        postgres_auth: Default::default(),
        scope: "openid".into(),
    });
    for name in ["carol@example.com", "dave@example.com"] {
        config.users.push(User {
            name: name.into(),
            salt: String::new(),
            salted_password: String::new(),
            databases: vec!["sales".into()],
        });
    }
    let address = start_with(config).await;
    let carol = "carol@example.com";
    let client = connect_as(address, carol, &jwt(&key, carol, 300), "sales")
        .await
        .unwrap();
    assert_eq!(simple_rows(&client, "SELECT 1").await, [[Some("1".to_string())]]);

    let refused = async |user: &str, token: String, database: &str| {
        connect_as(address, user, &token, database).await.unwrap_err()
    };
    let error = refused(carol, jwt(&key, "dave@example.com", 300), "sales").await;
    assert!(
        error.contains("token authentication failed") && error.contains("dave"),
        "{error}"
    );
    assert!(refused(carol, jwt(&key, carol, -60), "sales").await.contains("expired"));
    let (other, _) = es256_key();
    assert!(
        refused(carol, jwt(&other, carol, 300), "sales")
            .await
            .contains("signature")
    );
    assert!(refused(carol, "a password".into(), "sales").await.contains("not a JWT"));
    let error = refused(carol, jwt(&key, carol, 300), "hr").await;
    assert!(error.contains("permission denied"), "{error}");
    // a user with a password still logs in with it, and a token is no password for it
    connect(address).await;
    assert!(
        connect_as(address, "alice", &jwt(&key, "alice", 300), "sales")
            .await
            .is_err()
    );
}

/// A database past `max_database_size` refuses the statements that would grow it (`53100`), and still reads and
/// deletes; once it is measured under its quota again, it takes rows again.
#[tokio::test]
async fn a_database_at_its_storage_quota_refuses_what_would_grow_it() {
    use pintaildb_server::config::Tenant;
    let dir = TempDir::new("storage-quota");
    let mut config = test_config();
    config.data_dir = Some(dir.0.clone());
    config.tenants.insert(
        "sales".into(),
        Tenant {
            max_database_size: Some("1500KB".into()),
            ..Default::default()
        },
    );
    let address = start_with(config).await;
    let client = connect(address).await;
    client
        .batch_execute("CREATE TABLE t AS SELECT md5(i::VARCHAR) AS s FROM range(200000) r(i)")
        .await
        .unwrap();

    // the server measures the database every few seconds: an insert is refused once it has
    let started = Instant::now();
    let refused = loop {
        match client.simple_query("INSERT INTO t VALUES ('x')").await {
            Err(error) => break error,
            Ok(_) if started.elapsed() < Duration::from_secs(15) => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Ok(_) => panic!("a database past its quota still grows"),
        }
    };
    assert_eq!(sqlstate(&refused), "53100");
    let message = refused.as_db_error().unwrap().message();
    assert!(message.contains("max_database_size"), "{message}");
    let error = client.simple_query("CREATE TABLE u (i INTEGER)").await.unwrap_err();
    assert_eq!(sqlstate(&error), "53100");
    let error = client.query("INSERT INTO t VALUES ($1)", &[&"y"]).await.unwrap_err();
    assert_eq!(sqlstate(&error), "53100");

    // reading and making room still run
    let count = simple_rows(&client, "SELECT count(*) FROM t").await;
    assert!(
        count[0][0].as_deref().is_some_and(|n| n.starts_with("200")),
        "{count:?}"
    );
    client
        .batch_execute("DELETE FROM t; DROP TABLE t; CHECKPOINT")
        .await
        .unwrap();
    let started = Instant::now();
    loop {
        match client.simple_query("CREATE TABLE u (i INTEGER)").await {
            Ok(_) => break,
            Err(error) if started.elapsed() < Duration::from_secs(15) => {
                assert_eq!(sqlstate(&error), "53100");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(error) => panic!("the database stays full after it shrank: {error}"),
        }
    }
    client.batch_execute("INSERT INTO u VALUES (1)").await.unwrap();
}

/// With `[oidc] databases_claim`, a token logs in a user `[[users]]` lacks, to the databases its claim lists; a
/// user that `[[users]]` has keeps its own `databases`, and a token without the claim logs in no unlisted user.
#[tokio::test]
async fn a_token_lists_the_databases_of_a_user_the_configuration_lacks() {
    let (key, jwks) = es256_key();
    let dir = TempDir::new("pg-jwt-claim");
    let jwks_path = dir.0.join("jwks.json");
    std::fs::write(&jwks_path, jwks).unwrap();
    let mut config = test_config();
    config.oidc = Some(pintaildb_server::config::Oidc {
        issuer: "https://id.example".into(),
        audience: "pintaildb".into(),
        jwks_path: Some(jwks_path),
        jwks_uri: None,
        jwks_ca_path: None,
        jwks_refresh_secs: 300,
        user_claim: "email".into(),
        leeway_secs: 0,
        databases_claim: Some("pintaildb_databases".into()),
        postgres_auth: Default::default(),
        scope: "openid".into(),
    });
    config.users.push(User {
        name: "carol@example.com".into(),
        salt: String::new(),
        salted_password: String::new(),
        databases: vec!["sales".into()],
    });
    let address = start_with(config).await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let token = |email: &str, databases: serde_json::Value| {
        let mut claims =
            serde_json::json!({"iss": "https://id.example", "aud": "pintaildb", "exp": now + 300, "email": email});
        if !databases.is_null() {
            claims["pintaildb_databases"] = databases;
        }
        signed(&key, &claims)
    };
    let erin = "erin@example.com";

    // an unlisted user opens the databases its token lists, as an array or a string
    for databases in [serde_json::json!(["hr", "sales"]), serde_json::json!("hr sales")] {
        let client = connect_as(address, erin, &token(erin, databases.clone()), "sales")
            .await
            .unwrap();
        assert_eq!(simple_rows(&client, "SELECT 1").await, [[Some("1".to_string())]]);
        connect_as(address, erin, &token(erin, databases), "hr").await.unwrap();
    }
    let error = connect_as(address, erin, &token(erin, serde_json::json!(["hr"])), "sales")
        .await
        .unwrap_err();
    assert!(error.contains("permission denied"), "{error}");
    // "*" is not taken from a token
    let error = connect_as(address, erin, &token(erin, serde_json::json!(["*"])), "sales")
        .await
        .unwrap_err();
    assert!(error.contains("permission denied"), "{error}");
    // without the claim, the user is not one of the server's
    let error = connect_as(address, erin, &token(erin, serde_json::Value::Null), "sales")
        .await
        .unwrap_err();
    assert!(error.contains("no such user"), "{error}");
    // a listed user keeps its own databases, whatever its token lists
    let carol = "carol@example.com";
    connect_as(address, carol, &token(carol, serde_json::json!(["hr"])), "sales")
        .await
        .unwrap();
    let error = connect_as(address, carol, &token(carol, serde_json::json!(["hr"])), "hr")
        .await
        .unwrap_err();
    assert!(error.contains("permission denied"), "{error}");
    // a user with a password still logs in with it
    connect(address).await;
}

/// A Postgres session a JWT logged in ends at its first statement after the token expires (`28000`, FATAL), as a
/// Flight session does; a session a password logged in does not.
#[tokio::test]
async fn a_session_ends_when_its_token_expires() {
    let (key, jwks) = es256_key();
    let dir = TempDir::new("pg-jwt-expiry");
    let jwks_path = dir.0.join("jwks.json");
    std::fs::write(&jwks_path, jwks).unwrap();
    let mut config = test_config();
    config.oidc = Some(pintaildb_server::config::Oidc {
        issuer: "https://id.example".into(),
        audience: "pintaildb".into(),
        jwks_path: Some(jwks_path),
        jwks_uri: None,
        jwks_ca_path: None,
        jwks_refresh_secs: 300,
        user_claim: "email".into(),
        leeway_secs: 0,
        databases_claim: None,
        postgres_auth: Default::default(),
        scope: "openid".into(),
    });
    config.users.push(User {
        name: "carol@example.com".into(),
        salt: String::new(),
        salted_password: String::new(),
        databases: vec!["sales".into()],
    });
    let audit = dir.0.join("audit.jsonl");
    config.audit = Some(pintaildb_server::config::Audit {
        path: audit.clone(),
        statements: pintaildb_server::config::AuditStatements::None,
    });
    let address = start_with(config).await;
    let carol = "carol@example.com";
    let by_token = connect_as(address, carol, &jwt(&key, carol, 3), "sales").await.unwrap();
    let by_password = connect(address).await;
    assert_eq!(simple_rows(&by_token, "SELECT 1").await, [[Some("1".to_string())]]);

    tokio::time::sleep(Duration::from_millis(4_500)).await;
    let error = by_token.simple_query("SELECT 1").await.unwrap_err();
    assert_eq!(sqlstate(&error), "28000", "{error}");
    let message = error.as_db_error().unwrap().message();
    assert!(message.contains("expired"), "{message}");
    // the connection is closed
    let started = Instant::now();
    while !by_token.is_closed() && started.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(by_token.is_closed());
    let lines = audit_lines(&audit, |line| line["event"] == "session closed").await;
    let closed = lines.iter().find(|line| line["event"] == "session closed").unwrap();
    assert_eq!(
        (&closed["user"], &closed["ended"]),
        (&carol.into(), &"token expired".into())
    );
    assert_eq!(simple_rows(&by_password, "SELECT 1").await, [[Some("1".to_string())]]);
    // a new token logs in again
    let again = connect_as(address, carol, &jwt(&key, carol, 300), "sales")
        .await
        .unwrap();
    assert_eq!(simple_rows(&again, "SELECT 1").await, [[Some("1".to_string())]]);
}

/// Waits up to 5 s for `client`'s connection to close.
async fn closes(client: &Client) -> bool {
    let started = Instant::now();
    while !client.is_closed() && started.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    client.is_closed()
}

#[tokio::test]
async fn reloaded_users_take_effect_for_new_logins_and_open_sessions() {
    let (server, address) = start_server(test_config()).await;
    let alice = connect(address).await;
    assert_eq!(simple_rows(&alice, "SELECT 1").await, [[Some("1".to_string())]]);
    let stranger = connect_as(address, "bob", PASSWORD, "sales").await.unwrap_err();
    assert!(stranger.contains("password authentication failed"), "{stranger}");

    // alice may now open hr only, and bob is added
    let mut config = test_config();
    config.users[0].databases = vec!["hr".into()];
    let mut bob = config.users[0].clone();
    bob.name = "bob".into();
    bob.databases = vec!["sales".into()];
    config.users.push(bob);
    let report = server.reload_users(&config).unwrap();
    assert_eq!(report, "2 users; added: bob; removed: none; changed: alice");

    // alice's session on sales ends at its next statement
    let error = alice.simple_query("SELECT 1").await.unwrap_err();
    assert_eq!(sqlstate(&error), "28000", "{error}");
    let message = error.as_db_error().unwrap().message();
    assert!(message.contains("may no longer open database \"sales\""), "{message}");
    assert!(closes(&alice).await);
    let denied = connect_as(address, "alice", PASSWORD, "sales").await.unwrap_err();
    assert!(denied.contains("permission denied for database"), "{denied}");
    let alice = connect_as(address, "alice", PASSWORD, "hr").await.unwrap();
    assert_eq!(simple_rows(&alice, "SELECT 1").await, [[Some("1".to_string())]]);
    let bob = connect_as(address, "bob", PASSWORD, "sales").await.unwrap();
    assert_eq!(simple_rows(&bob, "SELECT 1").await, [[Some("1".to_string())]]);

    // a configuration that can't be taken leaves the users as they were
    let mut empty = test_config();
    empty.users.clear();
    assert!(server.reload_users(&empty).unwrap_err().contains("nobody could log in"));
    let mut tokens = test_config();
    tokens.users[0].salt.clear();
    tokens.users[0].salted_password.clear();
    assert!(server.reload_users(&tokens).is_err());
    assert_eq!(simple_rows(&bob, "SELECT 1").await, [[Some("1".to_string())]]);

    // alice removed: her session ends, she can't log in, bob goes on with a new password
    let mut config = test_config();
    let (salt, salted) = hash_password("new password");
    config.users[0] = User {
        name: "bob".into(),
        salt: to_hex(&salt),
        salted_password: to_hex(&salted),
        databases: vec!["sales".into()],
    };
    let report = server.reload_users(&config).unwrap();
    assert_eq!(report, "1 users; added: none; removed: alice; changed: bob");
    let error = alice.simple_query("SELECT 1").await.unwrap_err();
    assert_eq!(sqlstate(&error), "28000", "{error}");
    assert!(closes(&alice).await);
    let gone = connect_as(address, "alice", PASSWORD, "hr").await.unwrap_err();
    assert!(gone.contains("password authentication failed"), "{gone}");
    // a session goes on when only its user's password changed; logins take the new one
    assert_eq!(simple_rows(&bob, "SELECT 1").await, [[Some("1".to_string())]]);
    assert!(connect_as(address, "bob", PASSWORD, "sales").await.is_err());
    assert!(connect_as(address, "bob", "new password", "sales").await.is_ok());
}

/// The server binary takes the `[[users]]` of its configuration file again on SIGHUP.
#[cfg(unix)]
#[tokio::test]
async fn sighup_reloads_the_users_of_the_server_binary() {
    let dir = TempDir::new("sighup");
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let (salt, salted) = hash_password(PASSWORD);
    let user = |name: &str| {
        format!(
            "[[users]]\nname = \"{name}\"\nsalt = \"{}\"\nsalted_password = \"{}\"\ndatabases = [\"sales\"]\n",
            to_hex(&salt),
            to_hex(&salted)
        )
    };
    let audit = dir.0.join("audit.jsonl");
    let head = format!(
        "listen = \"127.0.0.1:{port}\"\nplaintext = true\nshutdown_grace_ms = 200\n[audit]\npath = {:?}\nstatements = \"none\"\n",
        audit.display().to_string()
    );
    let config_path = dir.0.join("server.toml");
    std::fs::write(&config_path, format!("{head}{}", user("alice"))).unwrap();
    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_pintaildb-server"))
        .args(["serve", "--config"])
        .arg(&config_path)
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let address: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let started = Instant::now();
    while let Err(error) = connect_as(address, "alice", PASSWORD, "sales").await {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the server did not start: {error}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(connect_as(address, "carol", PASSWORD, "sales").await.is_err());
    // rotated by renaming: SIGHUP opens a new file at the path
    let rotated = dir.0.join("audit.jsonl.1");
    std::fs::rename(&audit, &rotated).unwrap();
    let pid = child.id().unwrap().to_string();
    let signal = |name: &str| {
        assert!(
            std::process::Command::new("kill")
                .args([name, &pid])
                .status()
                .unwrap()
                .success()
        );
    };
    // a file that doesn't parse is refused, and the users stay
    std::fs::write(&config_path, format!("{head}[[users]]\nname = 3\n")).unwrap();
    signal("-HUP");
    std::fs::write(&config_path, format!("{head}{}{}", user("alice"), user("carol"))).unwrap();
    signal("-HUP");
    let started = Instant::now();
    loop {
        match connect_as(address, "carol", PASSWORD, "sales").await {
            Ok(_) => break,
            Err(_) if started.elapsed() < Duration::from_secs(10) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(error) => panic!("carol was not taken: {error}"),
        }
    }
    signal("-TERM");
    let output = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .expect("the server stops")
        .unwrap();
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{log}");
    assert!(log.contains("added: carol"), "{log}");
    let old = std::fs::read_to_string(&rotated).unwrap();
    let new = std::fs::read_to_string(&audit).unwrap();
    assert!(old.contains("\"login\"") && !old.contains("users reloaded"), "{old}");
    assert!(new.contains("\"users reloaded\"") && new.contains("carol"), "{new}");
}

/// Reloads of `[[users]]` have audit lines, and a session the server ends says why in its `session closed` line.
#[tokio::test]
async fn audit_lines_have_user_reloads_and_why_sessions_ended() {
    use pintaildb_server::config::{Audit, AuditStatements};
    let dir = TempDir::new("audit-ended");
    let path = dir.0.join("audit.jsonl");
    let mut config = test_config();
    config.users[0].databases = vec!["sales".into(), "hr".into()];
    config.audit = Some(Audit {
        path: path.clone(),
        statements: AuditStatements::None,
    });
    let (server, address) = start_server(config.clone()).await;
    let revoked = connect_as(address, "alice", PASSWORD, "hr").await.unwrap();
    let stopped = connect(address).await;
    for client in [&revoked, &stopped] {
        simple_rows(client, "SELECT 1").await;
    }

    let mut empty = config.clone();
    empty.users.clear();
    assert!(server.reload_users(&empty).is_err());
    let mut fewer = config.clone();
    fewer.users[0].databases = vec!["sales".into()];
    let mut bob = fewer.users[0].clone();
    bob.name = "bob \"b\"".into();
    fewer.users.push(bob);
    server.reload_users(&fewer).unwrap();
    assert_eq!(sqlstate(&revoked.simple_query("SELECT 1").await.unwrap_err()), "28000");
    assert!(closes(&revoked).await);
    server.shutdown(Duration::from_millis(100)).await;

    let lines = audit_lines(&path, |line| line["ended"] == "shutdown").await;
    let reloads: Vec<_> = lines.iter().filter(|line| line["event"] == "users reloaded").collect();
    assert_eq!(reloads.len(), 2, "{lines:?}");
    assert_eq!(reloads[0]["outcome"], "failed");
    assert!(
        reloads[0]["reason"].as_str().unwrap().contains("nobody could log in"),
        "{}",
        reloads[0]
    );
    assert_eq!(
        (
            &reloads[1]["outcome"],
            &reloads[1]["users"],
            &reloads[1]["added"],
            &reloads[1]["removed"],
            &reloads[1]["changed"]
        ),
        (
            &"ok".into(),
            &2.into(),
            &serde_json::json!(["bob \"b\""]),
            &serde_json::json!([]),
            &serde_json::json!(["alice"])
        )
    );
    let ended: Vec<_> = lines
        .iter()
        .filter(|line| line["event"] == "session closed")
        .map(|line| (line["database"].as_str().unwrap(), line["ended"].as_str().unwrap()))
        .collect();
    assert_eq!(ended, [("hr", "access revoked"), ("sales", "shutdown")]);
}

#[tokio::test]
async fn an_address_with_too_many_failed_logins_is_refused_for_a_while() {
    let mut config = test_config();
    config.limits.max_failed_logins = 3;
    config.limits.failed_login_window_secs = 2;
    let (server, address) = start_server(config).await;
    let operations = start_http(&server).await;
    for _ in 0..2 {
        assert!(connect_as(address, "alice", "wrong", "sales").await.is_err());
    }
    // a database the user may not open counts as a failure too
    assert!(connect_as(address, "alice", PASSWORD, "hr").await.is_err());
    let refused = connect_as(address, "alice", PASSWORD, "sales").await.unwrap_err();
    assert!(refused.contains("too many failed logins"), "{refused}");
    let (_, metrics) = http(operations, "GET", "/metrics").await;
    assert_eq!(
        sample(
            &metrics,
            "pintaildb_connections_refused_total{reason=\"failed_logins\"}"
        ),
        1.0
    );
    tokio::time::sleep(Duration::from_millis(2_100)).await;
    let client = connect(address).await;
    assert_eq!(simple_rows(&client, "SELECT 1").await, [[Some("1".to_string())]]);
}

/// The audit file, renamed away to rotate it, is created again at its path by [`Server::reopen_audit`].
#[tokio::test]
async fn the_audit_file_is_reopened_after_it_is_renamed() {
    use pintaildb_server::config::{Audit, AuditStatements};
    let dir = TempDir::new("audit-reopen");
    let path = dir.0.join("audit.jsonl");
    let rotated = dir.0.join("audit.jsonl.1");
    let mut config = test_config();
    config.audit = Some(Audit {
        path: path.clone(),
        statements: AuditStatements::All,
    });
    let (server, address) = start_server(config).await;
    let client = connect(address).await;
    simple_rows(&client, "SELECT 'before'").await;
    std::fs::rename(&path, &rotated).unwrap();
    // until it is reopened, lines go to the renamed file
    simple_rows(&client, "SELECT 'renamed'").await;
    assert!(server.reopen_audit().unwrap());
    simple_rows(&client, "SELECT 'after'").await;
    let old = std::fs::read_to_string(&rotated).unwrap();
    let new = audit_lines(&path, |line| line["sql"] == "SELECT 'after'").await;
    assert!(
        old.contains("SELECT 'before'") && old.contains("SELECT 'renamed'"),
        "{old}"
    );
    assert!(!old.contains("SELECT 'after'"), "{old}");
    let sql: Vec<_> = new.iter().filter_map(|line| line["sql"].as_str()).collect();
    assert_eq!(sql, ["SELECT 'after'"]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
    // a server without [audit] has none to reopen
    let (plain, _) = start_server(test_config()).await;
    assert!(!plain.reopen_audit().unwrap());
}

/// A Postgres client that speaks the protocol itself, for SASL `OAUTHBEARER`, which tokio-postgres lacks: the
/// messages the server sends, as their type byte and body.
#[derive(Debug)]
struct Wire(tokio::net::TcpStream);

impl Wire {
    async fn connect(address: SocketAddr, user: &str, database: &str) -> Wire {
        use tokio::io::AsyncWriteExt;
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let mut body = 196_608i32.to_be_bytes().to_vec();
        for (key, value) in [("user", user), ("database", database)] {
            body.extend_from_slice(key.as_bytes());
            body.push(0);
            body.extend_from_slice(value.as_bytes());
            body.push(0);
        }
        body.push(0);
        let mut message = ((body.len() + 4) as i32).to_be_bytes().to_vec();
        message.extend_from_slice(&body);
        stream.write_all(&message).await.unwrap();
        Wire(stream)
    }

    async fn send(&mut self, kind: u8, body: &[u8]) {
        use tokio::io::AsyncWriteExt;
        let mut message = vec![kind];
        message.extend_from_slice(&((body.len() + 4) as i32).to_be_bytes());
        message.extend_from_slice(body);
        self.0.write_all(&message).await.unwrap();
    }

    /// The next message: its type and body.
    async fn receive(&mut self) -> (u8, Vec<u8>) {
        use tokio::io::AsyncReadExt;
        let kind = self.0.read_u8().await.unwrap();
        let length = self.0.read_i32().await.unwrap() as usize;
        let mut body = vec![0; length - 4];
        self.0.read_exact(&mut body).await.unwrap();
        (kind, body)
    }

    /// The SASL initial response of `OAUTHBEARER` with `auth`: `Bearer <token>`, or empty to ask for the issuer.
    async fn oauthbearer(&mut self, auth: &str) {
        let data = format!("n,,\x01auth={auth}\x01\x01");
        let mut body = b"OAUTHBEARER\0".to_vec();
        body.extend_from_slice(&(data.len() as i32).to_be_bytes());
        body.extend_from_slice(data.as_bytes());
        self.send(b'p', &body).await;
    }

    /// The text of an `ErrorResponse` body: its message field.
    fn error_message(body: &[u8]) -> String {
        body.split(|byte| *byte == 0)
            .find_map(|field| field.strip_prefix(b"M"))
            .map(|message| String::from_utf8_lossy(message).into_owned())
            .unwrap_or_default()
    }

    /// Logs in with `token` after the server offered `OAUTHBEARER`: Ok once the server is ready for a query, or the
    /// error's message.
    async fn log_in(address: SocketAddr, user: &str, database: &str, token: &str) -> Result<Wire, String> {
        let mut wire = Wire::connect(address, user, database).await;
        let (kind, body) = wire.receive().await;
        if kind == b'E' {
            return Err(Wire::error_message(&body));
        }
        assert_eq!(
            (kind, &body[..4]),
            (b'R', &10i32.to_be_bytes()[..]),
            "AuthenticationSASL"
        );
        assert!(String::from_utf8_lossy(&body).contains("OAUTHBEARER"));
        wire.oauthbearer(&format!("Bearer {token}")).await;
        loop {
            match wire.receive().await {
                (b'E', body) => return Err(Wire::error_message(&body)),
                (b'Z', _) => return Ok(wire),
                _ => {}
            }
        }
    }

    /// The text of the one value `sql` returns.
    async fn value(&mut self, sql: &str) -> Result<String, String> {
        let mut query = sql.as_bytes().to_vec();
        query.push(0);
        self.send(b'Q', &query).await;
        let mut value = None;
        loop {
            match self.receive().await {
                (b'D', body) => {
                    let length = i32::from_be_bytes(body[2..6].try_into().unwrap()) as usize;
                    value = Some(String::from_utf8_lossy(&body[6..6 + length]).into_owned());
                }
                (b'E', body) => return Err(Wire::error_message(&body)),
                (b'Z', _) => return value.ok_or_else(|| "no row".to_string()),
                _ => {}
            }
        }
    }
}

/// With `[oidc] postgres_auth = "oauthbearer"`, a user without a password logs in with SASL `OAUTHBEARER`, as
/// libpq 18's `oauth_issuer` does: a client without a token is told where to get one (and that round is no failed
/// login), and one with a token logs in as the token's user, to a database it may open.
#[tokio::test]
async fn token_users_log_in_with_oauthbearer() {
    let (key, jwks) = es256_key();
    let dir = TempDir::new("pg-oauthbearer");
    let jwks_path = dir.0.join("jwks.json");
    std::fs::write(&jwks_path, jwks).unwrap();
    let mut config = test_config();
    config.limits.max_failed_logins = 2;
    config.oidc = Some(pintaildb_server::config::Oidc {
        issuer: "https://id.example".into(),
        audience: "pintaildb".into(),
        jwks_path: Some(jwks_path),
        jwks_uri: None,
        jwks_ca_path: None,
        jwks_refresh_secs: 300,
        user_claim: "email".into(),
        leeway_secs: 0,
        databases_claim: None,
        postgres_auth: pintaildb_server::config::PostgresAuth::Oauthbearer,
        scope: "openid email".into(),
    });
    config.users.push(User {
        name: "carol@example.com".into(),
        salt: String::new(),
        salted_password: String::new(),
        databases: vec!["sales".into()],
    });
    let address = start_with(config).await;
    let carol = "carol@example.com";

    // discovery, as libpq does it before it has a token: three times, past max_failed_logins, without a lockout
    for _ in 0..3 {
        let mut wire = Wire::connect(address, carol, "sales").await;
        assert_eq!(wire.receive().await.0, b'R');
        wire.oauthbearer("").await;
        let (kind, body) = wire.receive().await;
        assert_eq!(
            (kind, &body[..4]),
            (b'R', &11i32.to_be_bytes()[..]),
            "AuthenticationSASLContinue"
        );
        let error: serde_json::Value = serde_json::from_slice(&body[4..]).unwrap();
        assert_eq!(
            (&error["status"], &error["openid-configuration"], &error["scope"]),
            (
                &"invalid_token".into(),
                &"https://id.example/.well-known/openid-configuration".into(),
                &"openid email".into()
            )
        );
        wire.send(b'p', b"\x01").await;
        assert_eq!(wire.receive().await.0, b'E');
    }

    let mut session = Wire::log_in(address, carol, "sales", &jwt(&key, carol, 300))
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(session.value("SELECT 40 + 2").await.unwrap(), "42");
    let other = Wire::log_in(address, carol, "hr", &jwt(&key, carol, 300))
        .await
        .unwrap_err();
    assert!(other.contains("permission denied for database"), "{other}");
    let theirs = Wire::log_in(address, carol, "sales", &jwt(&key, "dave@example.com", 300))
        .await
        .unwrap_err();
    assert!(theirs.contains("the token is"), "{theirs}");
    // two failed logins: the address is locked out now, as with any login
    let locked = Wire::log_in(address, carol, "sales", &jwt(&key, carol, 300)).await;
    assert!(locked.is_err());
    // a user with a password still logs in with SCRAM
    assert!(
        connect_as(address, "alice", PASSWORD, "sales").await.is_err(),
        "locked out too"
    );
}

/// A database file of 100,000 rows in an S3 bucket of the test's own server, which takes the keys `key` and
/// `secret`; the `[s3]` that reaches it, with those keys in a credentials file of mode `mode`; and the directory of
/// both, of test `test`.
fn remote_database(
    test: &str,
    mode: u32,
) -> (
    pintaildb_httpfs::test_server::TestServer,
    pintaildb_server::config::S3,
    PathBuf,
) {
    use pintaildb_httpfs::test_server::{S3Credentials, TestServer};
    let dir = std::env::temp_dir().join(format!("pintail-server-s3-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("sales.pintaildb");
    {
        let database = pintaildb::Database::open(&file, false).unwrap();
        let mut connection = database.connect().unwrap();
        connection
            .query("CREATE TABLE t AS SELECT range AS i FROM range(100000); CHECKPOINT")
            .unwrap();
    }
    let server = TestServer::start();
    server.put("bucket/sales.pintaildb", std::fs::read(&file).unwrap());
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "eu-west-1".into(),
    });
    let credentials = dir.join("s3-credentials.toml");
    std::fs::write(
        &credentials,
        "access_key_id = \"key\"\nsecret_access_key = \"secret\"\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&credentials, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    let s3 = pintaildb_server::config::S3 {
        region: Some("eu-west-1".into()),
        endpoint: Some(format!("127.0.0.1:{}", server.port)),
        url_style: Some("path".into()),
        use_ssl: Some(false),
        credentials_file: Some(credentials),
    };
    (server, s3, dir)
}

fn remote_entry(read_only: bool) -> pintaildb_server::config::DatabaseEntry {
    pintaildb_server::config::DatabaseEntry {
        name: "sales".into(),
        path: "s3://bucket/sales.pintaildb".into(),
        read_only,
    }
}

#[tokio::test]
async fn a_remote_database_is_served_read_only_with_the_servers_keys() {
    let (s3_server, s3, dir) = remote_database("served", 0o600);
    let mut config = test_config();
    config.databases = vec![remote_entry(true)];
    config.s3 = Some(s3);
    let (server, address) = start_server(config).await;
    let client = connect(address).await;
    assert_eq!(
        simple_rows(&client, "SELECT sum(i) FROM t").await,
        vec![vec![Some("4999950000".to_string())]]
    );
    let error = client.simple_query("INSERT INTO t VALUES (1)").await.unwrap_err();
    assert!(
        error.as_db_error().unwrap().message().contains("read-only"),
        "{error:?}"
    );

    let http = start_http(&server).await;
    let (status, metrics) = super_metrics(http).await;
    assert_eq!(status, 200);
    assert!(
        sample(
            &metrics,
            "pintaildb_remote_bytes_total{database=\"sales\",direction=\"read\"}"
        ) > 0.0
    );
    assert!(
        sample(
            &metrics,
            "pintaildb_remote_requests_total{database=\"sales\",outcome=\"ok\"}"
        ) >= 2.0
    );
    // the one refusal: the HEAD of its log, which it has none of (404)
    assert_eq!(
        sample(
            &metrics,
            "pintaildb_remote_requests_total{database=\"sales\",outcome=\"error\"}"
        ),
        1.0
    );
    // a read-only database is not checkpointed at shutdown
    let report = server.shutdown(Duration::from_millis(100)).await;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    drop(s3_server);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_remote_database_is_read_on_with_the_keys_that_replace_its_own() {
    let (s3_server, s3, dir) = remote_database("rotated", 0o600);
    let credentials = s3.credentials_file.clone().unwrap();
    // hashes do not compress: the table has blocks that opening the database does not read
    let file = dir.join("big.pintaildb");
    {
        let database = pintaildb::Database::open(&file, false).unwrap();
        let mut connection = database.connect().unwrap();
        connection
            .query("CREATE TABLE t AS SELECT hash(range) AS i FROM range(200000); CHECKPOINT")
            .unwrap();
    }
    s3_server.put("bucket/sales.pintaildb", std::fs::read(&file).unwrap());
    let mut config = test_config();
    config.databases = vec![remote_entry(true)];
    config.s3 = Some(s3);
    let (server, address) = start_server(config).await;
    let client = connect(address).await;
    let sum = "SELECT sum(i) FROM t";
    // the database is open, and none of the table's rows read yet, as the keys expire
    let expected = simple_rows(&client, "SELECT sum(hash(range)) FROM range(200000)").await;
    s3_server.behaviour.credentials.lock().unwrap().as_mut().unwrap().key_id = "next".into();
    *s3_server.behaviour.stale_key_code.lock().unwrap() = Some("ExpiredToken".into());
    // with the old file, and one that is written in part, the client gets S3's refusal, and nothing of the file
    for file in [None, Some("access_key_id = \"next\"\nsecret_acc")] {
        if let Some(file) = file {
            std::fs::write(&credentials, file).unwrap();
        }
        let error = client.simple_query(sum).await.unwrap_err();
        let message = error.as_db_error().unwrap().message().to_string();
        assert!(message.contains("HTTP 400"), "{message}");
        assert!(!message.contains("credentials"), "{message}");
    }
    // replaced as it should be, the same session reads on
    let next = dir.join("next.toml");
    std::fs::write(&next, "access_key_id = \"next\"\nsecret_access_key = \"secret\"\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&next, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    std::fs::rename(&next, &credentials).unwrap();
    assert_eq!(simple_rows(&client, sum).await, expected);
    drop(client);
    let report = server.shutdown(Duration::from_millis(100)).await;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    drop(s3_server);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Writes `text` to the credentials file `path`, whole and only the owner's, as the manual says to.
fn replace_credentials(path: &std::path::Path, text: &str) {
    let next = path.with_extension("next");
    std::fs::write(&next, text).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&next, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    std::fs::rename(&next, path).unwrap();
}

/// A database file whose table `t` has blocks that opening it does not read (hashes do not compress), and the sum of
/// them.
fn database_of_hashes(dir: &std::path::Path) -> (Vec<u8>, String) {
    let file = dir.join("hashes.pintaildb");
    let database = pintaildb::Database::open(&file, false).unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query("CREATE TABLE t AS SELECT hash(range) AS i FROM range(200000); CHECKPOINT")
        .unwrap();
    let sum = connection.query("SELECT sum(i) FROM t").unwrap().value(0, 0);
    drop((connection, database));
    (std::fs::read(&file).unwrap(), sum.try_to_string().unwrap())
}

/// Opens the database at `path` of a server of `config`, and reads its table only after `rotate` replaced the keys the
/// store takes and the server's file.
async fn read_across_a_rotation(mut config: Config, path: &str, expected: &str, rotate: impl FnOnce()) {
    config.databases = vec![pintaildb_server::config::DatabaseEntry {
        path: path.into(),
        ..remote_entry(true)
    }];
    config.check().unwrap();
    let (server, address) = start_server(config).await;
    let client = connect(address).await;
    assert_eq!(
        simple_rows(&client, "SELECT current_database()").await,
        vec![vec![Some("sales".to_string())]]
    );
    rotate();
    assert_eq!(
        simple_rows(&client, "SELECT sum(i) FROM t").await,
        vec![vec![Some(expected.to_string())]],
        "{path}"
    );
    drop(client);
    server.shutdown(Duration::from_millis(100)).await;
}

#[tokio::test]
async fn r2_and_gcs_databases_are_read_with_the_keys_of_their_own_sections() {
    use pintaildb_httpfs::test_server::S3Credentials;
    let (store, s3, dir) = remote_database("r2-gcs", 0o600);
    let (file, sum) = database_of_hashes(&dir);
    store.put("bucket/sales.pintaildb", file);
    let endpoint = Some(format!("127.0.0.1:{}", store.port));
    let credentials = dir.join("store-credentials.toml");
    let accept = |key: &str| {
        *store.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
            key_id: key.into(),
            secret: format!("{key} secret"),
            region: "auto".into(),
        });
        replace_credentials(
            &credentials,
            &format!("access_key_id = \"{key}\"\nsecret_access_key = \"{key} secret\"\n"),
        );
    };
    let mut config = test_config();
    // `[s3]` is there too, with keys that these stores do not take
    config.s3 = Some(s3);
    config.r2 = Some(pintaildb_server::config::R2 {
        endpoint: endpoint.clone(),
        use_ssl: Some(false),
        credentials_file: Some(credentials.clone()),
        ..Default::default()
    });
    config.gcs = Some(pintaildb_server::config::Gcs {
        endpoint,
        use_ssl: Some(false),
        credentials_file: Some(credentials.clone()),
        ..Default::default()
    });
    for scheme in ["r2", "gs", "gcs"] {
        accept("one");
        let path = format!("{scheme}://bucket/sales.pintaildb");
        read_across_a_rotation(config.clone(), &path, &sum, || accept("two")).await;
    }

    // a bearer token, which the test server does not check, is sent as it is, and no key with it
    *store.behaviour.credentials.lock().unwrap() = None;
    store.behaviour.requests.lock().unwrap().clear();
    replace_credentials(&credentials, "bearer_token = \"a-token\"\n");
    config.r2 = None;
    read_across_a_rotation(config, "gs://bucket/sales.pintaildb", &sum, || ()).await;
    for (_, headers) in store.behaviour.requests.lock().unwrap().iter() {
        let authorization = headers.iter().find(|(name, _)| name == "authorization");
        assert_eq!(authorization.map(|(_, value)| value.as_str()), Some("Bearer a-token"));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn azure_databases_are_read_with_the_credentials_of_their_section() {
    use pintaildb_azure::test_server::{KEY, TestServer};
    let dir = std::env::temp_dir().join(format!("pintail-server-azure-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (file, sum) = database_of_hashes(&dir);
    let store = TestServer::start();
    store.put("private", "sales.pintaildb", file);
    let credentials = dir.join("azure.toml");
    let accept = |key: &str| {
        store.state.lock().unwrap().key = Some(key.to_string());
        let connection_string = store.connection_string().replace(KEY, key);
        replace_credentials(&credentials, &format!("connection_string = \"{connection_string}\"\n"));
    };
    let mut config = test_config();
    config.azure = Some(pintaildb_server::config::Azure {
        credentials_file: Some(credentials.clone()),
        ..Default::default()
    });
    // base64 of other keys
    for path in ["az://private/sales.pintaildb", "abfss://private/sales.pintaildb"] {
        accept("b25l");
        read_across_a_rotation(config.clone(), path, &sum, || accept("dHdv")).await;
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_client_is_not_told_what_is_wrong_with_the_credentials_file() {
    let (_store, s3, dir) = remote_database("broken-file", 0o600);
    let credentials = s3.credentials_file.clone().unwrap();
    let mut config = test_config();
    config.databases = vec![remote_entry(true)];
    config.s3 = Some(s3);
    // it broke after the server started, and before the database was opened
    let address = start_with(config.clone()).await;
    for file in [
        "secret_access_key = \"hidden",
        "access_key_id = \"key\"\nsecret_access_key = 987654321\n",
    ] {
        replace_credentials(&credentials, file);
        let reason = config.check().unwrap_err();
        assert!(reason.contains("line "), "{reason}");
        assert!(!reason.contains("hidden") && !reason.contains("987654321"), "{reason}");
        let message = match connect_as(address, "alice", PASSWORD, "sales").await {
            Ok(client) => {
                let error = client.simple_query("SELECT 1 FROM t").await.unwrap_err();
                error.as_db_error().unwrap().message().to_string()
            }
            Err(message) => message,
        };
        assert!(message.contains("cannot read its credentials"), "{message}");
        assert!(!message.contains("toml"), "{message}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_sections_of_the_object_stores_are_checked_at_start() {
    use pintaildb_server::config::{Azure, Gcs, R2};
    let dir = std::env::temp_dir().join(format!("pintail-server-stores-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("credentials.toml");
    let check = |config: &Config| config.check().unwrap_err();
    let mut config = test_config();
    config.r2 = Some(R2::default());
    assert_eq!(check(&config), "[r2] needs account_id or endpoint, and not both");
    config.r2 = Some(R2 {
        account_id: Some("abc".into()),
        ..R2::default()
    });
    config.check().unwrap();
    config.gcs = Some(Gcs {
        credentials_file: Some(file.clone()),
        ..Gcs::default()
    });
    for text in [
        "",
        "access_key_id = \"a\"",
        "bearer_token = \"a\"\naccess_key_id = \"a\"\nsecret_access_key = \"b\"",
    ] {
        replace_credentials(&file, text);
        assert!(check(&config).ends_with("needs access_key_id and secret_access_key, or bearer_token"));
    }
    replace_credentials(&file, "bearer_token = \"a\"");
    config.check().unwrap();
    config.gcs = None;
    let azure = Azure {
        credentials_file: Some(file.clone()),
        ..Azure::default()
    };
    config.azure = Some(azure.clone());
    for text in [
        "",
        "tenant_id = \"a\"\nclient_id = \"b\"",
        "access_token = \"a\"\nconnection_string = \"b\"",
    ] {
        replace_credentials(&file, text);
        assert!(
            check(&config)
                .ends_with("needs connection_string, or access_token, or tenant_id, client_id and client_secret")
        );
    }
    replace_credentials(&file, "tenant_id = \"a\"\nclient_id = \"b\"\nclient_secret = \"c\"");
    config.check().unwrap();
    config.azure = Some(Azure {
        credential_chain: Some("managed_identity".into()),
        ..azure
    });
    assert_eq!(
        check(&config),
        "[azure] takes one of credential_chain, managed_identity_client_id and credentials_file"
    );
    config.azure = Some(Azure {
        credential_chain: Some("env;magic".into()),
        ..Azure::default()
    });
    assert!(check(&config).starts_with("azure.credential_chain: \"magic\" is not one of"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_restarted_server_reads_a_remote_databases_blocks_from_its_disk_cache() {
    let (s3_server, s3, dir) = remote_database("block-cache", 0o600);
    let mut config = test_config();
    config.databases = vec![remote_entry(true)];
    config.s3 = Some(s3);
    config.remote_block_cache = Some(pintaildb_server::config::RemoteBlockCache {
        directory: dir.join("cache"),
        max_size: Some("1GB".into()),
    });
    let gets = || s3_server.behaviour.gets.load(std::sync::atomic::Ordering::SeqCst);
    let mut read = Vec::new();
    for _ in 0..2 {
        let before = gets();
        let (server, address) = start_server(config.clone()).await;
        let client = connect(address).await;
        assert_eq!(
            simple_rows(&client, "SELECT sum(i) FROM t").await,
            vec![vec![Some("4999950000".to_string())]]
        );
        // the client cannot move the cache: the server's configuration is locked
        let error = client
            .simple_query("SET remote_block_cache_directory = '/tmp'")
            .await
            .unwrap_err();
        assert!(
            format!("{error:?}").contains("Cannot change configuration option remote_block_cache_directory"),
            "{error:?}"
        );
        drop(client);
        let report = server.shutdown(Duration::from_millis(100)).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        read.push(gets() - before);
    }
    // the restarted server reads only the file's headers from the server, not its blocks
    assert!(read[1] < read[0], "{read:?}");
    let cached = std::fs::read_dir(dir.join("cache").join("pintaildb_remote_blocks"))
        .unwrap()
        .flatten()
        // a folder for each file, beside the count of their bytes
        .filter(|entry| entry.path().is_dir())
        .map(|folder| std::fs::read_dir(folder.path()).unwrap().count())
        .sum::<usize>();
    assert!(cached > 1, "{cached}");
    // a size with more than letters, digits, dots and spaces is refused at start
    config.remote_block_cache.as_mut().unwrap().max_size = Some("1GB'; x".into());
    assert_eq!(
        config.check().unwrap_err(),
        "remote_block_cache.max_size \"1GB'; x\" is not a size such as \"10GB\""
    );
    drop(s3_server);
    let _ = std::fs::remove_dir_all(&dir);
}

async fn super_metrics(http_address: SocketAddr) -> (u16, String) {
    http(http_address, "GET", "/metrics").await
}

#[tokio::test]
async fn allow_remote_paths_off_keeps_statements_from_remote_files() {
    let (s3_server, s3, dir) = remote_database("no-remote", 0o600);
    let mut config = test_config();
    config.external_access = true;
    config.limits.allow_remote_paths = false;
    config.databases = vec![remote_entry(true)];
    config.s3 = Some(s3);
    let address = start_with(config).await;
    let client = connect(address).await;
    // the server's own remote database reads on
    assert_eq!(
        simple_rows(&client, "SELECT count(*) FROM t").await,
        vec![vec![Some("100000".to_string())]]
    );
    for sql in [
        format!("SELECT * FROM '{}'", s3_server.url("x.csv")),
        "SELECT * FROM 's3://bucket/x.csv'".to_string(),
        "SELECT * FROM 'r2://bucket/x.csv'".to_string(),
        "SELECT * FROM 'gs://bucket/x.csv'".to_string(),
        "SELECT * FROM 'az://account.blob.core.windows.net/container/x.csv'".to_string(),
        "SELECT * FROM 'abfss://account.dfs.core.windows.net/container/x.csv'".to_string(),
    ] {
        let error = client.simple_query(&sql).await.unwrap_err();
        let message = error.as_db_error().unwrap().message().to_string();
        assert!(
            message.contains("has been disabled by configuration"),
            "{sql}: {message}"
        );
    }
    // nor may a statement turn them back on
    assert!(client.simple_query("SET disabled_filesystems = ''").await.is_err());
    assert!(client.simple_query("SELECT * FROM 's3://bucket/x.csv'").await.is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn remote_databases_are_checked_at_start() {
    let (_s3_server, s3, dir) = remote_database("checked", 0o644);
    let mut config = test_config();
    config.databases = vec![remote_entry(false)];
    assert_eq!(
        config.check().unwrap_err(),
        "database \"sales\": a remote path (s3://bucket/sales.pintaildb) must have read_only = true"
    );
    config.databases = vec![remote_entry(true), remote_entry(true)];
    assert_eq!(
        config.check().unwrap_err(),
        "database \"sales\" is listed twice in [[databases]]"
    );
    config.databases = vec![remote_entry(true)];
    let credentials = s3.credentials_file.clone().unwrap();
    config.s3 = Some(s3);
    #[cfg(unix)]
    assert_eq!(
        config.check().unwrap_err(),
        format!(
            "s3.credentials_file {} may be read by others (mode 644): make it 0600",
            credentials.display()
        )
    );
    let _ = std::fs::remove_dir_all(&dir);
}
