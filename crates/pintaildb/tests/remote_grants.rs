//! The folders of remote files that a database lets its connections read with keys that are not theirs
//! ([`Database::grant_remote_files`], `[[remote_files]]` of `pintaildb-server`): they read those and no other, write
//! nothing, and neither see the keys nor have them sent elsewhere.

use pintaildb::{Connection, Database, ErrorKind, RemoteAccess, SecretValues, Value};
use pintaildb_httpfs::test_server::{S3Credentials, TestProxy, TestServer};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

const KEY: &str = "the-secret-key";
const TOKEN: &str = "the-session-token";

fn accept(store: &TestServer, secret: &str) {
    *store.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: secret.into(),
        region: "eu-west-1".into(),
    });
}

/// A store that takes only requests signed with [`KEY`], with files in and beside the folder `bucket/open`.
fn store() -> TestServer {
    let store = TestServer::start();
    accept(&store, KEY);
    for name in [
        "bucket/open/1.csv",
        "bucket/open/more/2.csv",
        "bucket/opened/3.csv",
        "bucket/4.csv",
    ] {
        store.put(name, b"i\n1\n2\n".to_vec());
    }
    store
}

fn access(store: &TestServer) -> RemoteAccess {
    let text = |name: &str, value: &str| (name.to_string(), Value::varchar(value));
    RemoteAccess {
        settings: vec![
            text("s3_region", "eu-west-1"),
            text("s3_endpoint", &format!("127.0.0.1:{}", store.port)),
            text("s3_url_style", "path"),
            ("s3_use_ssl".into(), Value::boolean(false)),
            text("s3_access_key_id", "key"),
            text("s3_secret_access_key", KEY),
            text("s3_session_token", TOKEN),
        ],
        ..RemoteAccess::default()
    }
}

/// A database as a server's, whose connections may read `s3://bucket/open` of `store`.
fn granted(store: &TestServer) -> (Database, Connection) {
    let database = Database::open_in_memory().unwrap();
    database.refuse_client_credentials();
    database.grant_remote_files("s3://bucket/open/", access(store)).unwrap();
    let connection = database.connect().unwrap();
    (database, connection)
}

fn text(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    result.value(0, 0).try_to_string().unwrap()
}

fn error(connection: &mut Connection, sql: &str) -> pintaildb::Error {
    connection.query(sql).err().unwrap_or_else(|| panic!("{sql} ran"))
}

#[test]
fn the_granted_folder_is_read_and_nothing_else() {
    let store = store();
    let (database, mut connection) = granted(&store);
    for (path, sum) in [
        ("s3://bucket/open/1.csv", "3"),
        ("s3://bucket/open/*.csv", "3"),
        ("s3://bucket/open/**", "6"),
    ] {
        assert_eq!(
            text(&mut connection, &format!("SELECT sum(i) FROM read_csv('{path}')")),
            sum
        );
    }
    // every connection of the database, and what it makes of the files
    let mut other = database.connect().unwrap();
    other
        .query("CREATE VIEW v AS SELECT * FROM 's3://bucket/open/1.csv'")
        .unwrap();
    assert_eq!(text(&mut connection, "SELECT sum(i) FROM v"), "3");
    // with the client pointed at the store, other files are asked for without keys
    connection
        .query(&format!(
            "SET s3_endpoint = '127.0.0.1:{}'; SET s3_use_ssl = false; SET s3_url_style = 'path'; \
             SET s3_region = 'eu-west-1'",
            store.port
        ))
        .unwrap();
    for path in [
        "s3://bucket/4.csv",
        "s3://bucket/opened/3.csv",
        "s3://bucket/op*/1.csv",
        "s3://bucket/**",
        "s3a://bucket/open/1.csv",
        "S3://bucket/open/1.csv",
    ] {
        let refused = error(&mut connection, &format!("SELECT * FROM read_csv('{path}')")).to_string();
        assert!(refused.contains("403"), "{path}: {refused}");
    }
    for path in ["s3://bucket/open/../4.csv", "s3://bucket/open/%2e%2E/4.csv"] {
        let refused = error(&mut connection, &format!("SELECT * FROM read_csv('{path}')"));
        assert_eq!(refused.kind, ErrorKind::Permission, "{path}: {refused}");
    }
    // nor are the keys of another database its own
    let mut plain = Database::open_in_memory().unwrap().connect().unwrap();
    plain.query("SET s3_region = 'eu-west-1'").unwrap();
    assert_eq!(text(&mut plain, "SELECT count(*) FROM pintaildb_secrets()"), "0");
}

#[test]
fn the_granted_folder_is_not_written() {
    let store = store();
    let (_database, mut connection) = granted(&store);
    for sql in [
        "COPY (SELECT 1) TO 's3://bucket/open/new.csv'",
        "COPY (SELECT 1) TO 's3://bucket/open/1.csv'",
        "COPY (SELECT 1) TO 's3://bucket/open/new.parquet'",
        "COPY (SELECT 1 AS a, 2 AS b) TO 's3://bucket/open/parts' (FORMAT parquet, PARTITION_BY (a))",
        "COPY (SELECT 1 AS a, 2 AS b) TO 's3://bucket/open' (FORMAT parquet, PARTITION_BY (a), OVERWRITE)",
    ] {
        let refused = error(&mut connection, sql);
        assert!(refused.message.contains("may only read"), "{sql}: {refused}");
    }
    assert_eq!(store.files.lock().unwrap().len(), 4);
    assert_eq!(store.behaviour.object_puts.load(Ordering::SeqCst), 0);
    assert_eq!(store.behaviour.deletes.load(Ordering::SeqCst), 0);
    assert!(store.behaviour.bulk_deletes.lock().unwrap().is_empty());
}

#[test]
fn a_client_neither_sees_the_keys_nor_sends_them_elsewhere() {
    let store = store();
    let (_database, mut connection) = granted(&store);
    let (elsewhere, proxy) = (TestServer::start(), TestProxy::start());
    elsewhere.put("bucket/open/1.csv", b"i\n100\n".to_vec());
    connection
        .query(&format!(
            "CALL enable_logging('HTTP'); SET redact_http_logs = false; SET enable_http_metadata_cache = false; \
             SET s3_endpoint = '127.0.0.1:{}'; SET s3_use_ssl = false; SET s3_url_style = 'path'; \
             SET s3_region = 'us-east-1'; SET http_proxy = '{}'; SET ca_cert_file = '/nowhere'; \
             SET s3_requester_pays = true; SET s3_enable_deprecated_url_parameters = true",
            elsewhere.port,
            proxy.address()
        ))
        .unwrap();
    let read = "SELECT sum(i) FROM read_csv('s3://bucket/open/1.csv')";
    assert_eq!(text(&mut connection, read), "3");
    // a parameter is part of the name of the object there
    let parameter = format!(
        "SELECT * FROM read_csv('s3://bucket/open/1.csv?s3_endpoint=127.0.0.1:{}')",
        elsewhere.port
    );
    error(&mut connection, &parameter);
    assert!(elsewhere.behaviour.requests.lock().unwrap().is_empty());
    assert!(proxy.requests.lock().unwrap().is_empty());
    {
        let requests = store.behaviour.requests.lock().unwrap();
        let sent = |name: &str| {
            requests
                .iter()
                .any(|request| request.1.iter().any(|(header, _)| header.eq_ignore_ascii_case(name)))
        };
        assert!(sent("x-amz-security-token"));
        assert!(!sent("x-amz-request-payer"));
    }
    assert_ne!(
        text(
            &mut connection,
            "SELECT count(*) FROM pintaildb_logs WHERE type = 'HTTP'"
        ),
        "0"
    );
    let logged = "SELECT count(*) FROM pintaildb_logs WHERE message LIKE '%the-se%' OR message LIKE '%Signature=%'";
    assert_eq!(text(&mut connection, logged), "0");
    for shown in [
        "SELECT count(*) FROM pintaildb_settings() WHERE value LIKE '%the-se%'",
        "SELECT count(*) FROM pintaildb_secrets()",
        "SELECT count(*) FROM which_secret('s3://bucket/open/1.csv', 's3')",
    ] {
        assert_eq!(text(&mut connection, shown), "0", "{shown}");
    }
}

#[test]
fn keys_the_store_refuses_are_replaced_for_all_statements() {
    let store = store();
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let next = Arc::new(Mutex::new(None));
    let refresh: pintaildb::RemoteSecretRefresh = {
        let (asked, next) = (asked.clone(), next.clone());
        Arc::new(move || {
            asked.fetch_add(1, Ordering::SeqCst);
            next.lock().unwrap().clone()
        })
    };
    let database = Database::open_in_memory().unwrap();
    database.refuse_client_credentials();
    let access = RemoteAccess {
        refresh: Some(refresh),
        ..access(&store)
    };
    database.grant_remote_files("s3://bucket/open", access).unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("SET enable_http_metadata_cache = false").unwrap();
    let read = "SELECT sum(i) FROM read_csv('s3://bucket/open/1.csv')";
    assert_eq!(text(&mut connection, read), "3");
    accept(&store, "another-key");
    *next.lock().unwrap() = Some(SecretValues {
        secret_type: "s3".into(),
        values: vec![
            ("key_id".into(), Value::varchar("key")),
            ("secret".into(), Value::varchar("another-key")),
        ],
        ..SecretValues::default()
    });
    assert_eq!(text(&mut connection, read), "3");
    let before = asked.load(Ordering::SeqCst);
    assert!(before > 0);
    let mut other = database.connect().unwrap();
    assert_eq!(text(&mut other, read), "3");
    assert_eq!(asked.load(Ordering::SeqCst), before, "the new keys are kept");
}

#[test]
fn a_database_without_other_files_reads_the_granted_ones() {
    let store = store();
    let (_database, mut connection) = granted(&store);
    connection
        .query(
            "SET GLOBAL allowed_directories = ['s3://bucket/open']; SET GLOBAL enable_external_access = false; \
             SET GLOBAL lock_configuration = true",
        )
        .unwrap();
    assert_eq!(
        text(&mut connection, "SELECT sum(i) FROM 's3://bucket/open/**/*.csv'"),
        "6"
    );
    for path in ["s3://bucket/4.csv", "/etc/passwd", "http://127.0.0.1:1/x.csv"] {
        let refused = error(&mut connection, &format!("SELECT * FROM read_csv('{path}')"));
        assert!(
            refused.message.contains("disabled by configuration"),
            "{path}: {refused}"
        );
    }
}

/// Preparing reads the header of the file with the files of the connection, whatever ran on the thread before: a server
/// prepares on any thread of a pool.
#[test]
fn preparing_reads_with_the_connections_own_files_on_any_thread() {
    const READ: &str = "SELECT * FROM 's3://bucket/open/1.csv'";
    let store = store();
    let (_database, mut allowed) = granted(&store);
    let other = Database::open_in_memory().unwrap();
    let mut refused = other.connect().unwrap();
    refused
        .query(&format!(
            "SET s3_endpoint = '127.0.0.1:{}'; SET s3_use_ssl = false; SET s3_url_style = 'path'; \
             SET s3_region = 'eu-west-1'",
            store.port
        ))
        .unwrap();
    std::thread::spawn(move || {
        // a thread no statement ran on
        let prepared = allowed.prepare(READ).unwrap();
        assert_eq!(prepared.result_columns().unwrap().0, ["i"]);
        // one that ran a statement of a database with the grant
        assert_eq!(text(&mut allowed, &format!("SELECT sum(i) FROM ({READ})")), "3");
        let error = refused.prepare(READ).expect_err("prepared with another's keys");
        assert!(error.to_string().contains("403"), "{error}");
        // and one that ran a statement of a database without it
        refused.query("SELECT 1").unwrap();
        allowed.prepare(READ).unwrap();
    })
    .join()
    .unwrap();
}

/// Preparing has nothing of the credentials of a database whose statement ran last on the thread: the names and types of
/// a file's columns, or the first line of a file without a header, would tell what is in it.
#[test]
fn preparing_takes_no_secret_of_the_database_that_ran_last_on_the_thread() {
    let store = store();
    store.put("bucket/people.csv", b"alice,hidden\nbob,kept\n".to_vec());
    let database = Database::open_in_memory().unwrap();
    let mut owner = database.connect().unwrap();
    owner
        .query(&format!(
            "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET '{KEY}', REGION 'eu-west-1', \
             ENDPOINT '127.0.0.1:{}', URL_STYLE 'path', USE_SSL false)",
            store.port
        ))
        .unwrap();
    let other = Database::open_in_memory().unwrap();
    let mut client = other.connect().unwrap();
    client
        .query(&format!(
            "SET s3_endpoint = '127.0.0.1:{}'; SET s3_use_ssl = false; SET s3_url_style = 'path'; \
             SET s3_region = 'eu-west-1'",
            store.port
        ))
        .unwrap();
    let mut told = Vec::new();
    for path in ["s3://bucket/4.csv", "s3://bucket/people.csv"] {
        let sql = format!("SELECT * FROM '{path}'");
        owner.query(&sql).unwrap();
        match client.prepare(&sql) {
            Ok(prepared) => {
                let columns = format!("{:?}", prepared.result_columns());
                let rows = client.execute(&prepared, &[]).map(|result| result.row_count());
                told.push(format!("{path}: columns {columns}, running it {rows:?}"));
            }
            Err(error) => assert!(error.to_string().contains("403"), "{path}: {error}"),
        }
    }
    assert!(told.is_empty(), "prepared with another database's secret: {told:#?}");
}

/// Nor does a redirect of the store have them sent elsewhere.
#[test]
fn a_redirect_of_the_store_takes_no_keys_along() {
    let (store, elsewhere) = (store(), TestServer::start());
    elsewhere.put("bucket/open/1.csv", b"i\n100\n".to_vec());
    let redirects = &store.behaviour.redirects;
    redirects
        .lock()
        .unwrap()
        .insert("/bucket/open/1.csv".into(), elsewhere.url("bucket/open/1.csv"));
    let (_database, mut connection) = granted(&store);
    let refused = error(&mut connection, "SELECT * FROM read_csv('s3://bucket/open/1.csv')").to_string();
    assert!(refused.contains("The store redirected"), "{refused}");
    assert!(!refused.contains(KEY) && !refused.contains(TOKEN), "{refused}");
    assert!(elsewhere.behaviour.requests.lock().unwrap().is_empty());
    // the others are read as before
    assert_eq!(
        text(
            &mut connection,
            "SELECT sum(i) FROM read_csv('s3://bucket/open/more/2.csv')"
        ),
        "3"
    );
}

/// The `Authorization` headers `store` got since the last call, of at least one request.
fn authorizations(store: &TestServer) -> Vec<String> {
    let requests = std::mem::take(&mut *store.behaviour.requests.lock().unwrap());
    assert!(!requests.is_empty());
    let headers = requests.into_iter().flat_map(|(_, headers)| headers);
    headers
        .filter(|(name, _)| name == "authorization")
        .map(|(_, value)| value)
        .collect()
}

#[test]
fn a_granted_token_goes_with_the_granted_files_alone() {
    let (store, other) = (TestServer::start(), TestServer::start());
    for name in ["bucket/open/1.csv", "bucket/2.csv"] {
        store.put(name, b"i\n1\n2\n".to_vec());
    }
    other.put("1.csv", b"i\n1\n2\n".to_vec());
    let mut redirects = store.behaviour.redirects.lock().unwrap();
    redirects.insert("/bucket/open/moved.csv".into(), other.url("1.csv"));
    drop(redirects);
    let text_value = |name: &str, value: &str| (name.to_string(), Value::varchar(value));
    let access = RemoteAccess {
        secret: Some(SecretValues {
            name: "g".into(),
            secret_type: "gcs".into(),
            provider: "config".into(),
            values: vec![
                text_value("bearer_token", TOKEN),
                text_value("endpoint", &format!("127.0.0.1:{}", store.port)),
                text_value("url_style", "path"),
                ("use_ssl".into(), Value::boolean(false)),
            ],
        }),
        ..RemoteAccess::default()
    };
    let database = Database::open_in_memory().unwrap();
    database.refuse_client_credentials();
    database.grant_remote_files("gs://bucket/open", access).unwrap();
    let mut connection = database.connect().unwrap();
    let mut read = |path: &str| {
        let sql = format!("SELECT sum(i) FROM read_csv('{path}')");
        assert_eq!(text(&mut connection, &sql), "3", "{path}");
    };
    read("gs://bucket/open/1.csv");
    let sent = authorizations(&store);
    assert!(
        !sent.is_empty() && sent.iter().all(|value| *value == format!("Bearer {TOKEN}")),
        "{sent:?}"
    );
    // the same store by its web address, in the folder and beside it
    for name in ["bucket/open/1.csv", "bucket/2.csv"] {
        read(&store.url(name));
        assert_eq!(authorizations(&store), Vec::<String>::new(), "{name}");
    }
    // where the store sends the client elsewhere
    let refused = error(&mut connection, "SELECT * FROM read_csv('gs://bucket/open/moved.csv')").to_string();
    assert!(
        refused.contains("The store redirected") && !refused.contains(TOKEN),
        "{refused}"
    );
    assert!(other.behaviour.requests.lock().unwrap().is_empty());
}
