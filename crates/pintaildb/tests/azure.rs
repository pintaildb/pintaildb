//! `az://`, `azure://` and `abfss://` files read and written with SQL, against the Azure account of the test's own
//! server (`pintaildb_azure::test_server`), which checks every request's Shared Key signature or bearer token: the
//! connection string as a setting and in a secret, a secret's scope, the `azure` secret's providers and their
//! output, globs over paged listings, block blob writes and ADLS Gen2 appends, tokens of a service principal and a
//! managed identity, and the C++ baseline's errors.

use pintaildb::Database;
use pintaildb_azure::test_server::{CLIENT_SECRET, TestServer};

fn text(connection: &mut pintaildb::Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    result.value(0, 0).try_to_string().unwrap()
}

fn column(connection: &mut pintaildb::Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    (0..result.row_count())
        .map(|row| result.value(0, row).try_to_string().unwrap())
        .collect()
}

fn error(connection: &mut pintaildb::Connection, sql: &str) -> String {
    connection
        .query(sql)
        .err()
        .unwrap_or_else(|| panic!("{sql} ran"))
        .to_string()
}

/// A server with `testing-private/` holding a Parquet file, two CSV files and a partitioned directory.
fn server_with_files(name: &str) -> (TestServer, Database, pintaildb::Connection) {
    let dir = std::env::temp_dir().join(format!("pintail-azure-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let local = dir.to_str().unwrap().to_string();
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "COPY (SELECT range AS i, range::VARCHAR AS s FROM range(100000)) TO '{local}/l.parquet' \
             (ROW_GROUP_SIZE 10000); \
             COPY (SELECT range AS i FROM range(1000)) TO '{local}/l.csv'; \
             COPY (SELECT range AS i FROM range(10)) TO '{local}/p.csv'"
        ))
        .unwrap();
    let server = TestServer::start();
    for (path, file) in [
        ("l.parquet", "l.parquet"),
        ("l.csv", "l.csv"),
        ("lineitem.csv", "l.csv"),
        ("partitioned/m=1/data_0.csv", "p.csv"),
        ("partitioned/m=2/data_0.csv", "p.csv"),
    ] {
        let data = std::fs::read(format!("{local}/{file}")).unwrap();
        server.put("testing-private", path, data.clone());
        server.put("testing-public", path, data);
    }
    server.make_public("testing-public");
    let _ = std::fs::remove_dir_all(&dir);
    (server, database, connection)
}

/// The head of the first request of each connection the proxy had since the last look.
fn seen(proxy: &pintaildb_httpfs::test_server::TestProxy) -> Vec<String> {
    std::mem::take(&mut *proxy.requests.lock().unwrap())
}

#[test]
fn requests_go_through_the_proxy_of_the_settings_or_the_secret() {
    use pintaildb_httpfs::test_server::TestProxy;
    let server = TestServer::start();
    server.put("private", "x.csv", b"a\n1\n2\n".to_vec());
    let proxy = TestProxy::start();
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let sum = "SELECT sum(a) FROM 'az://private/x.csv'";
    // a connection a request, for the proxy to see each
    connection
        .query(&format!(
            "SET http_retries = 0; SET http_keep_alive = false; SET azure_storage_connection_string = '{}'; \
             SET azure_http_proxy = 'http://{}/'",
            server.connection_string(),
            proxy.address()
        ))
        .unwrap();
    assert_eq!(text(&mut connection, sum), "3");
    let heads = seen(&proxy);
    assert_eq!(heads.len(), server.take_log().len(), "every request: {heads:?}");
    assert!(
        heads
            .iter()
            .any(|head| head.starts_with(&format!("GET {}/", server.origin()))),
        "{heads:?}"
    );
    // one that wants credentials
    *proxy.credentials.lock().unwrap() = Some("john:d@e".into());
    let refused = error(&mut connection, sum);
    assert!(refused.contains("Proxy Authentication Required"), "{refused}");
    connection
        .query("SET azure_proxy_user_name = 'john'; SET azure_proxy_password = 'd@e'")
        .unwrap();
    assert_eq!(text(&mut connection, sum), "3");
    // a secret's proxy, and the settings' no more
    let other = TestProxy::start();
    *other.credentials.lock().unwrap() = Some("jane:doe".into());
    seen(&proxy);
    connection
        .query(&format!(
            "CREATE SECRET s (TYPE azure, CONNECTION_STRING '{}', HTTP_PROXY 'http://{}', PROXY_USER_NAME 'jane', \
             PROXY_PASSWORD 'doe')",
            server.connection_string(),
            other.address()
        ))
        .unwrap();
    assert_eq!(text(&mut connection, sum), "3");
    assert!(!seen(&other).is_empty() && seen(&proxy).is_empty());
    // and none with an empty one
    connection
        .query(&format!(
            "CREATE OR REPLACE SECRET s (TYPE azure, CONNECTION_STRING '{}', HTTP_PROXY '')",
            server.connection_string()
        ))
        .unwrap();
    assert_eq!(text(&mut connection, sum), "3");
    assert!(seen(&other).is_empty() && seen(&proxy).is_empty());
    // what is wrong with one is said without its password
    connection
        .query("DROP SECRET s; SET azure_http_proxy = 'https://john:hidden@127.0.0.1:1'")
        .unwrap();
    assert_eq!(
        error(&mut connection, sum),
        "Invalid Input Error: Azure: the HTTP proxy 'https://127.0.0.1:1' is not an http:// one"
    );
}

#[test]
fn an_analyzed_plan_shows_the_requests_to_azure() {
    let (server, _database, mut connection) = server_with_files("stats");
    connection
        .query(&format!(
            "SET azure_storage_connection_string = '{}'; SET enable_external_file_cache = false; \
             SET enable_http_metadata_cache = false",
            server.connection_string()
        ))
        .unwrap();
    let plan = |connection: &mut pintaildb::Connection, sql: &str| {
        let result = connection.query(&format!("EXPLAIN ANALYZE {sql}")).unwrap();
        result.value(1, 0).try_to_string().unwrap()
    };
    let csv = "SELECT sum(i) FROM 'az://testing-private/l.csv'";
    // off unless it is set
    // (and what httpfs's client sends for Azure is not httpfs's)
    assert!(!plan(&mut connection, csv).contains("HTTP Stats"));
    connection.query("SET azure_http_stats = true").unwrap();
    for sql in [csv, "SELECT sum(i) FROM 'az://testing-private/l*.parquet'"] {
        // what was counted before is not in it
        for _ in 0..2 {
            server.take_log();
            let plan = plan(&mut connection, sql);
            let log = server.take_log();
            let sent = |method: &str| log.iter().filter(|(sent, _, _)| sent == method).count();
            assert!(sent("GET") > 0);
            for method in ["HEAD", "GET", "PUT", "POST"] {
                assert!(
                    plan.contains(&format!(" #{method}: {} ", sent(method))),
                    "{log:?}\n{plan}"
                );
            }
        }
    }
    // the box is above the summary; a write sends bytes, and receives none
    let write = plan(
        &mut connection,
        "COPY (SELECT repeat('x', 2047) AS s) TO 'az://writes/stats.csv' (HEADER false)",
    );
    let lines: Vec<&str> = write.lines().collect();
    assert_eq!(
        lines[..4],
        [
            "┌─────────────────────────────────────┐",
            "│┌───────────────────────────────────┐│",
            "││          Azure HTTP Stats         ││",
            "││                                   ││",
        ],
        "{write}"
    );
    assert!(lines[5].contains("out: 2."), "{write}");
    assert!(lines[10..13].join("").contains("┘│└"), "{write}");
    assert!(lines[12].starts_with("╭─ Summary"), "{write}");
    // JSON has no such box
    let json = connection
        .query(&format!("EXPLAIN (ANALYZE, FORMAT JSON) {csv}"))
        .unwrap();
    assert!(!json.value(1, 0).try_to_string().unwrap().contains("HTTP Stats"));
}

#[test]
fn requests_are_logged_without_what_the_azure_settings_hide() {
    let server = TestServer::start();
    server.put("public", "x.csv", b"a\n1\n2\n".to_vec());
    server.make_public("public");
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let sum = "SELECT sum(a) FROM 'az://public/x.csv'";
    connection
        .query(&format!(
            "CALL enable_logging('HTTP'); SET enable_http_metadata_cache = false; \
             SET azure_storage_connection_string = '{}'",
            server.connection_string()
        ))
        .unwrap();
    assert_eq!(text(&mut connection, sum), "3");
    let header = |connection: &mut pintaildb::Connection, name: &str| {
        column(
            connection,
            &format!("SELECT DISTINCT request.headers['{name}'] FROM pintaildb_logs_parsed('HTTP')"),
        )
    };
    let version = header(&mut connection, "x-ms-version");
    assert!(version.len() == 1 && version[0].starts_with("20"), "{version:?}");
    assert_eq!(header(&mut connection, "authorization"), ["REDACTED"]);
    assert!(header(&mut connection, "user-agent")[0].starts_with("pintaildb"));
    let statuses = "SELECT bool_and(contains(response.status, '_')) AND bool_and(request.start_time IS NOT NULL) \
                    AND count(*) > 1 FROM pintaildb_logs_parsed('HTTP')";
    assert_eq!(text(&mut connection, statuses), "true");
    // the headers named, of requests and answers, in any case
    connection
        .query(
            "CALL truncate_pintaildb_logs(); SET azure_http_logging_redact_headers = ' X-MS-Version ; last-modified'",
        )
        .unwrap();
    assert_eq!(text(&mut connection, sum), "3");
    assert_eq!(header(&mut connection, "x-ms-version"), ["REDACTED"]);
    assert!(header(&mut connection, "authorization")[0].starts_with("SharedKey "));
    assert_eq!(
        text(
            &mut connection,
            "SELECT max(response.headers['last-modified']) FROM pintaildb_logs_parsed('HTTP')"
        ),
        "REDACTED"
    );
    // a SAS token's signature, and no other part of it, whatever redact_http_logs says
    connection
        .query(&format!(
            "CALL truncate_pintaildb_logs(); SET redact_http_logs = false; \
             CREATE SECRET s (TYPE azure, CONNECTION_STRING 'BlobEndpoint={}/{};SharedAccessSignature=sv=2020&sig=hidden')",
            server.origin(),
            pintaildb_azure::test_server::ACCOUNT
        ))
        .unwrap();
    assert_eq!(text(&mut connection, sum), "3");
    let urls = "SELECT count(*) > 0 AND bool_and(request.url LIKE '%sv=2020&sig=REDACTED') \
                FROM pintaildb_logs_parsed('HTTP')";
    assert_eq!(text(&mut connection, urls), "true");
    // hidden nothing, and logged nothing
    connection
        .query("CALL truncate_pintaildb_logs(); SET azure_http_logging_redact_query_params = ''")
        .unwrap();
    assert_eq!(text(&mut connection, sum), "3");
    assert_eq!(text(&mut connection, &urls.replace("REDACTED", "hidden")), "true");
    connection
        .query("CALL truncate_pintaildb_logs(); SET azure_http_logging = false")
        .unwrap();
    assert_eq!(text(&mut connection, sum), "3");
    assert_eq!(
        text(&mut connection, "SELECT count(*) FROM pintaildb_logs_parsed('HTTP')"),
        "0"
    );
}

#[test]
fn the_secret_of_an_open_remote_database_is_its_files_alone() {
    let dir = std::env::temp_dir().join(format!("pintail-azure-open-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let local = dir.join("sales.pintaildb");
    {
        let database = Database::open(&local, false).unwrap();
        let mut connection = database.connect().unwrap();
        connection
            .query("CREATE TABLE t AS SELECT range AS i FROM range(1000); CHECKPOINT")
            .unwrap();
    }
    let server = TestServer::start();
    server.put("private", "sales.pintaildb", std::fs::read(&local).unwrap());
    server.put("private", "x.csv", b"a\n1\n".to_vec());
    let access = pintaildb::RemoteAccess {
        secret: Some(pintaildb::SecretValues {
            secret_type: "azure".into(),
            provider: "config".into(),
            values: vec![(
                "connection_string".into(),
                pintaildb::Value::varchar(server.connection_string()),
            )],
            ..Default::default()
        }),
        ..Default::default()
    };
    let database = Database::open_remote_with("az://private/sales.pintaildb", true, access).unwrap();
    let mut connection = database.connect().unwrap();
    assert_eq!(text(&mut connection, "SELECT sum(i) FROM t"), "499500");
    // a statement has credentials of its own only: none
    assert_eq!(
        error(&mut connection, "SELECT * FROM 'az://private/x.csv'"),
        "Invalid Input Error: No valid Azure credentials found!"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_granted_container_is_read_with_the_keys_of_the_database() {
    let server = TestServer::start();
    server.put("private", "open/x.csv", b"a\n1\n".to_vec());
    server.put("private", "y.csv", b"a\n1\n".to_vec());
    let access = pintaildb::RemoteAccess {
        secret: Some(pintaildb::SecretValues {
            secret_type: "azure".into(),
            provider: "config".into(),
            values: vec![(
                "connection_string".into(),
                pintaildb::Value::varchar(server.connection_string()),
            )],
            ..Default::default()
        }),
        ..Default::default()
    };
    let database = Database::open_in_memory().unwrap();
    database.refuse_client_credentials();
    database.grant_remote_files("az://private/open", access).unwrap();
    let mut connection = database.connect().unwrap();
    // the client's account and endpoint do not count there
    connection
        .query("SET azure_account_name = 'mine'; SET azure_endpoint = 'example.invalid'")
        .unwrap();
    for path in ["az://private/open/x.csv", "az://private/open/*.csv"] {
        assert_eq!(text(&mut connection, &format!("SELECT sum(a) FROM '{path}'")), "1");
    }
    let refused = error(&mut connection, "COPY (SELECT 1) TO 'az://private/open/new.csv'");
    assert!(refused.contains("may only read"), "{refused}");
    connection.query("RESET azure_account_name").unwrap();
    assert_eq!(
        error(&mut connection, "SELECT * FROM 'az://private/y.csv'"),
        "Invalid Input Error: No valid Azure credentials found!"
    );
}

#[test]
fn reads_and_globs_blobs() {
    let (server, _database, mut connection) = server_with_files("read");
    connection.query("LOAD azure").unwrap();
    // no credentials: C++'s error
    for prefix in ["az://", "azure://"] {
        assert_eq!(
            error(
                &mut connection,
                &format!("SELECT count(*) FROM '{prefix}testing-private/l.parquet'")
            ),
            "Invalid Input Error: No valid Azure credentials found!"
        );
    }
    connection
        .query(&format!(
            "SET azure_storage_connection_string = '{}'",
            server.connection_string()
        ))
        .unwrap();
    for prefix in ["az://", "azure://"] {
        assert_eq!(
            text(
                &mut connection,
                &format!("SELECT sum(i) FROM '{prefix}testing-private/l.parquet'")
            ),
            "4999950000"
        );
        assert_eq!(
            text(
                &mut connection,
                &format!("SELECT count(*) FROM '{prefix}testing-private/lineitem.csv'")
            ),
            "1000"
        );
    }
    // every request was signed with the account's key
    assert!(server.take_log().iter().all(|(_, _, scheme)| scheme == "sharedkey"));

    // globs, over pages of two names
    server.page_size.store(2, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        column(
            &mut connection,
            "SELECT file FROM glob('azure://testing-private/*.*') ORDER BY file"
        ),
        [
            "azure://testing-private/l.csv",
            "azure://testing-private/l.parquet",
            "azure://testing-private/lineitem.csv"
        ]
    );
    assert_eq!(
        column(
            &mut connection,
            "SELECT file FROM glob('az://testing-private/*.csv') ORDER BY file"
        ),
        ["az://testing-private/l.csv", "az://testing-private/lineitem.csv"]
    );
    assert_eq!(
        column(
            &mut connection,
            "SELECT file FROM glob('az://testing-private/**') ORDER BY file"
        )
        .len(),
        5
    );
    assert_eq!(
        text(
            &mut connection,
            "SELECT count(*) FROM read_csv('az://testing-private/partitioned/*/*.csv', hive_partitioning = true) \
             WHERE m = 2"
        ),
        "10"
    );
    // a glob's files open without asking for their properties again
    server.take_log();
    text(&mut connection, "SELECT count(*) FROM 'az://testing-private/*.csv'");
    assert!(!server.take_log().iter().any(|(method, _, _)| method == "HEAD"));

    // the errors of a missing file and container, and of a URL that is none
    assert_eq!(
        error(&mut connection, "SELECT count(*) FROM 'az://testing-private/nope.csv'"),
        "IO Error: No files found that match the pattern \"az://testing-private/nope.csv\""
    );
    // a reader of whole files reads none (as in C++)
    assert_eq!(
        text(
            &mut connection,
            "SELECT count(*) FROM read_text('az://testing-private/nope.txt')"
        ),
        "0"
    );
    assert!(error(&mut connection, "SELECT * FROM read_csv('az://x')").contains(
        "The URL az://x does not match the expected formats: (azure|az)://<container>/[<path>] or the fully \
             qualified one"
    ));
    assert_eq!(
        error(&mut connection, "SELECT * FROM read_blob('az://missing/*.csv')"),
        "IO Error: AzureBlobStorageFileSystem Read to az://missing/*.csv failed with ContainerNotFound Reason \
         Phrase: The specified container does not exist."
    );

    // the transport type is checked when a path is opened
    connection.query("SET azure_transport_option_type = 'foo'").unwrap();
    assert_eq!(
        error(&mut connection, "SELECT count(*) FROM 'az://testing-private/l.csv'"),
        "Invalid Input Error: transport_option_type cannot take value 'foo'"
    );
    connection.query("SET azure_transport_option_type = 'curl'").unwrap();
    assert_eq!(
        text(&mut connection, "SELECT count(*) FROM 'az://testing-private/l.csv'"),
        "1000"
    );

    // the settings and their defaults
    assert_eq!(
        text(
            &mut connection,
            "SELECT current_setting('azure_endpoint') || ',' || current_setting('azure_read_buffer_size') || ',' || \
             current_setting('azure_read_transfer_concurrency') || ',' || current_setting('azure_context_caching')"
        ),
        "blob.core.windows.net,8388608,5,true"
    );
    connection.query("SET azure_write_block_size = 4294967296000").unwrap();
    assert_eq!(
        error(&mut connection, "SELECT count(*) FROM 'az://testing-private/l.csv'"),
        "Invalid Input Error: azure_write_block_size must be at most 4000 MiB"
    );
}

#[test]
fn secrets_choose_the_credentials() {
    let (server, _database, mut connection) = server_with_files("secrets");
    let connection_string = server.connection_string();
    connection
        .query(&format!(
            "CREATE SECRET s1 (TYPE azure, CONNECTION_STRING '{connection_string}')"
        ))
        .unwrap();
    assert_eq!(
        text(&mut connection, "SELECT sum(i) FROM 'az://testing-private/l.parquet'"),
        "4999950000"
    );
    connection.query("DROP SECRET s1").unwrap();
    assert_eq!(
        error(&mut connection, "SELECT count(*) FROM 'az://testing-private/l.csv'"),
        "Invalid Input Error: No valid Azure credentials found!"
    );

    // a scope: only paths under it
    connection
        .query(&format!(
            "CREATE SECRET s1 (TYPE AZURE, PROVIDER CONFIG, SCOPE 'az://testing-private', CONNECTION_STRING \
             '{connection_string}')"
        ))
        .unwrap();
    assert_eq!(
        error(&mut connection, "SELECT count(*) FROM 'azure://testing-private/l.csv'"),
        "Invalid Input Error: No valid Azure credentials found!"
    );
    assert_eq!(
        text(&mut connection, "SELECT count(*) FROM 'az://testing-private/l.csv'"),
        "1000"
    );
    connection.query("DROP SECRET s1").unwrap();

    // a fully qualified path takes the account of the connection string that names it, and no other
    connection
        .query(&format!(
            "CREATE SECRET s1 (TYPE azure, CONNECTION_STRING '{connection_string}')"
        ))
        .unwrap();
    assert_eq!(
        text(
            &mut connection,
            "SELECT count(*) FROM 'azure://devstoreaccount1.blob.core.windows.net/testing-private/l.csv'"
        ),
        "1000"
    );
    assert_eq!(
        error(
            &mut connection,
            "SELECT count(*) FROM 'azure://other.blob.core.windows.net/testing-private/l.csv'"
        ),
        "Invalid Input Error: The provided connection string does not match the storage account named other"
    );
    connection.query("DROP SECRET s1").unwrap();

    // a connection string without a key reads public containers only
    connection
        .query(&format!(
            "CREATE SECRET anonymous (TYPE azure, CONNECTION_STRING 'AccountName=devstoreaccount1;BlobEndpoint={}/\
             devstoreaccount1')",
            server.origin()
        ))
        .unwrap();
    assert_eq!(
        text(&mut connection, "SELECT count(*) FROM 'az://testing-public/l.csv'"),
        "1000"
    );
    assert_eq!(
        error(&mut connection, "SELECT count(*) FROM 'az://testing-private/l.csv'"),
        "IO Error: AzureStorageFileSystem open file 'az://testing-private/l.csv' failed with code \
         'NoAuthenticationInformation', Reason Phrase: 'Server failed to authenticate the request. Please refer to \
         the information in the www-authenticate header.', Message: ''"
    );
    connection.query("DROP SECRET anonymous").unwrap();

    // each provider, and the secret as C++ shows it
    for sql in [
        "CREATE SECRET s2 (TYPE azure, PROVIDER credential_chain, CHAIN 'cli;env', ACCOUNT_NAME 'acc')",
        "CREATE SECRET s3 (TYPE azure, PROVIDER service_principal, TENANT_ID 't', CLIENT_ID 'c', CLIENT_SECRET \
         'sec', ACCOUNT_NAME 'acc', PROXY_PASSWORD 'pw', HTTP_PROXY 'http://p:1')",
        "CREATE SECRET s4 (TYPE azure, PROVIDER access_token, ACCESS_TOKEN 'tok', ACCOUNT_NAME 'acc', SCOPE \
         'az://foo')",
        "CREATE SECRET s5 (TYPE azure, PROVIDER managed_identity, CLIENT_ID 'c', ACCOUNT_NAME 'acc')",
        "CREATE SECRET s6 (TYPE azure, PROVIDER config, ACCOUNT_NAME 'acc', ENDPOINT 'x.net')",
        "CREATE SECRET s9 (TYPE azure, ACCOUNT_NAME 42)",
        "CREATE SECRET s1 (TYPE azure, CONNECTION_STRING 'AccountName=a;AccountKey=a2V5')",
    ] {
        connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    let scope = "azure://|az://|abfss://|abfs://";
    assert_eq!(
        column(
            &mut connection,
            "SELECT concat_ws('|', name, type, provider, persistent, storage, scope, secret_string) FROM \
             pintaildb_secrets() ORDER BY name"
        ),
        [
            format!(
                "s1|azure|config|false|memory|{scope}|name=s1;type=azure;provider=config;serializable=true;\
                 scope=azure://,az://,abfss://,abfs://;connection_string=redacted"
            ),
            format!(
                "s2|azure|credential_chain|false|memory|{scope}|name=s2;type=azure;provider=credential_chain;\
                 serializable=true;scope=azure://,az://,abfss://,abfs://;account_name=acc;chain=cli;env"
            ),
            format!(
                "s3|azure|service_principal|false|memory|{scope}|name=s3;type=azure;provider=service_principal;\
                 serializable=true;scope=azure://,az://,abfss://,abfs://;account_name=acc;client_id=c;\
                 client_secret=redacted;http_proxy=http://p:1;proxy_password=redacted;tenant_id=t"
            ),
            "s4|azure|access_token|false|memory|az://foo|name=s4;type=azure;provider=access_token;\
             serializable=true;scope=az://foo;access_token=redacted;account_name=acc"
                .to_string(),
            format!(
                "s5|azure|managed_identity|false|memory|{scope}|name=s5;type=azure;provider=managed_identity;\
                 serializable=true;scope=azure://,az://,abfss://,abfs://;account_name=acc;client_id=c"
            ),
            format!(
                "s6|azure|config|false|memory|{scope}|name=s6;type=azure;provider=config;serializable=true;\
                 scope=azure://,az://,abfss://,abfs://;account_name=acc;endpoint=x.net"
            ),
            format!(
                "s9|azure|config|false|memory|{scope}|name=s9;type=azure;provider=config;serializable=true;\
                 scope=azure://,az://,abfss://,abfs://;account_name=42"
            ),
        ]
    );
    assert_eq!(
        text(&mut connection, "SELECT name FROM which_secret('az://foo/x', 'azure')"),
        "s4"
    );
    assert_eq!(
        error(&mut connection, "CREATE SECRET s7 (TYPE azure, FOO 'x')"),
        "Binder Error: Unknown parameter \"foo\" for secret type \"azure\" with default provider \"config\""
    );
    assert_eq!(
        error(&mut connection, "CREATE SECRET s8 (TYPE azure, PROVIDER nope)"),
        "Invalid Input Error: Secret provider \"nope\" not found for type \"azure\""
    );
    // a service principal signs in through the secret's proxy (which refuses it, so that nothing leaves this machine)
    let proxy = pintaildb_httpfs::test_server::TestProxy::start();
    *proxy.credentials.lock().unwrap() = Some("a:b".into());
    connection
        .query(&format!(
            "CREATE SECRET proxied (TYPE azure, PROVIDER service_principal, TENANT_ID 't', CLIENT_ID 'c', \
             CLIENT_SECRET 's', ACCOUNT_NAME 'acc', HTTP_PROXY 'http://{}', SCOPE 'az://proxied')",
            proxy.address()
        ))
        .unwrap();
    let message = error(&mut connection, "SELECT count(*) FROM 'az://proxied/x.csv'");
    assert!(message.contains("ClientSecretCredential"), "{message}");
    assert!(!seen(&proxy).is_empty());
}

#[test]
fn writes_blobs_in_blocks() {
    let (server, _database, mut connection) = server_with_files("write");
    connection
        .query(&format!(
            "CREATE SECRET s1 (TYPE azure, CONNECTION_STRING '{}')",
            server.connection_string()
        ))
        .unwrap();
    assert_eq!(
        text(&mut connection, "COPY (SELECT 42 AS id) TO 'az://writes/t/x.csv'"),
        "1"
    );
    assert_eq!(text(&mut connection, "SELECT id FROM 'az://writes/t/x.csv'"), "42");
    assert_eq!(server.file("writes", "t/x.csv").unwrap(), b"id\n42\n");

    // small blocks: many staged, then one block list, or a commit every two blocks
    for per_commit in [0, 2] {
        connection
            .query(&format!(
                "SET azure_write_block_size = 100000; SET azure_write_staged_blocks_per_commit = {per_commit}"
            ))
            .unwrap();
        server.take_log();
        connection
            .query("COPY (SELECT range AS i, range::VARCHAR AS s FROM range(200000)) TO 'az://writes/t/big.parquet'")
            .unwrap();
        let log = server.take_log();
        let blocks = log
            .iter()
            .filter(|(_, target, _)| target.contains("comp=block&"))
            .count();
        let commits = log
            .iter()
            .filter(|(_, target, _)| target.contains("comp=blocklist"))
            .count();
        assert!(blocks > 10, "{blocks} blocks");
        // the empty blob made at the open and the last commit, and with a commit every two blocks those between
        if per_commit == 0 {
            assert_eq!(commits, 2, "{blocks} blocks");
        } else {
            assert!(
                commits > blocks / 2 && commits <= 2 + blocks / 2,
                "{commits} commits of {blocks} blocks"
            );
        }
        assert_eq!(
            text(
                &mut connection,
                "SELECT count(*) || ',' || sum(i) FROM 'az://writes/t/big.parquet'"
            ),
            "200000,19999900000"
        );
    }

    // partitioned, then refused without OVERWRITE, then overwritten
    connection
        .query("COPY (SELECT range AS id, range % 3 AS g FROM range(1000)) TO 'az://writes/p' (FORMAT parquet, PARTITION_BY (g))")
        .unwrap();
    assert_eq!(
        column(
            &mut connection,
            "SELECT file FROM glob('az://writes/p/**') ORDER BY file"
        ),
        [
            "az://writes/p/g=0/data_0.parquet",
            "az://writes/p/g=1/data_0.parquet",
            "az://writes/p/g=2/data_0.parquet"
        ]
    );
    assert_eq!(
        text(
            &mut connection,
            "SELECT count(*) || ',' || sum(id) FROM 'az://writes/p/**/*.parquet'"
        ),
        "1000,499500"
    );
    assert_eq!(
        error(
            &mut connection,
            "COPY (SELECT range AS id, range % 3 AS g FROM range(10)) TO 'az://writes/p' (FORMAT parquet, \
             PARTITION_BY (g))"
        ),
        "IO Error: Directory \"az://writes/p\" is not empty! Enable OVERWRITE option to overwrite files"
    );
    connection
        .query(
            "COPY (SELECT range AS id, range % 3 AS g FROM range(10)) TO 'az://writes/p' (FORMAT parquet, \
             PARTITION_BY (g), OVERWRITE)",
        )
        .unwrap();
    assert_eq!(
        text(&mut connection, "SELECT sum(id) FROM 'az://writes/p/**/*.parquet'"),
        "45"
    );
}

#[test]
fn reads_and_writes_adls_gen2_files() {
    let (server, _database, mut connection) = server_with_files("dfs");
    assert_eq!(
        error(&mut connection, "SELECT count(*) FROM 'abfss://testing-private/l.csv'"),
        "Invalid Input Error: Cannot identify the storage account from path 'abfss://testing-private/l.csv'. To \
         connect anonymously to a storage account easier a fully qualified path has to be provided or secret must \
         be created."
    );
    connection
        .query(&format!(
            "CREATE SECRET s1 (TYPE azure, CONNECTION_STRING '{}')",
            server.connection_string()
        ))
        .unwrap();
    for prefix in ["abfss://", "abfs://"] {
        assert_eq!(
            text(
                &mut connection,
                &format!("SELECT sum(i) FROM '{prefix}testing-private/l.parquet'")
            ),
            "4999950000"
        );
    }
    server.page_size.store(2, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        column(
            &mut connection,
            "SELECT file FROM glob('abfss://testing-private/*.csv') ORDER BY file"
        ),
        ["abfss://testing-private/l.csv", "abfss://testing-private/lineitem.csv"]
    );
    assert_eq!(
        column(
            &mut connection,
            "SELECT file FROM glob('abfss://testing-private/partitioned/*/*.csv') ORDER BY file"
        ),
        [
            "abfss://testing-private/partitioned/m=1/data_0.csv",
            "abfss://testing-private/partitioned/m=2/data_0.csv"
        ]
    );
    assert_eq!(
        column(
            &mut connection,
            "SELECT file FROM glob('abfss://testing-private/partitioned/**') ORDER BY file"
        )
        .len(),
        2
    );
    let message = error(
        &mut connection,
        "SELECT * FROM glob('abfss://testing-private/**/data_0.csv')",
    );
    assert_eq!(
        message,
        "Not implemented Error: abfss do not manage recursive lookup patterns, **/data_0.csv is therefor illegal, \
         only pattern ending by ** are allowed."
    );
    // a file system named in the URL (`<container>@<account>.<endpoint>`)
    assert_eq!(
        text(
            &mut connection,
            "SELECT count(*) FROM 'abfss://testing-private@devstoreaccount1.dfs.core.windows.net/l.csv'"
        ),
        "1000"
    );

    // writes: appends of a block each, one flush
    connection.query("SET azure_write_block_size = 100000").unwrap();
    server.take_log();
    connection
        .query("COPY (SELECT range AS i FROM range(100000)) TO 'abfss://writes/d/x.csv'")
        .unwrap();
    let log = server.take_log();
    assert!(
        log.iter()
            .filter(|(_, target, _)| target.contains("action=append"))
            .count()
            > 3
    );
    assert_eq!(
        log.iter()
            .filter(|(_, target, _)| target.contains("action=flush"))
            .count(),
        1
    );
    assert_eq!(
        text(&mut connection, "SELECT sum(i) FROM 'abfss://writes/d/x.csv'"),
        "4999950000"
    );
    connection
        .query("COPY (SELECT range AS id, range % 2 AS g FROM range(10)) TO 'abfss://writes/p' (FORMAT csv, PARTITION_BY (g))")
        .unwrap();
    assert_eq!(
        text(
            &mut connection,
            "SELECT sum(id) FROM read_csv('abfss://writes/p/*/*.csv')"
        ),
        "45"
    );
}

/// Tokens of a service principal and a managed identity, used to read a blob. (A secret's account URL is always
/// `https://<account>.<endpoint>`, which the test server is not, so this goes below SQL, as C++'s own tests of these
/// providers need a real account.)
#[test]
fn tokens_of_entra_id_and_managed_identities() {
    use pintaildb_azure::credentials::{
        CachedToken, ClientSecret, Credential, IdentityId, ManagedIdentity, TokenSource, set_test_endpoints,
    };
    let (server, _database, _connection) = server_with_files("tokens");
    set_test_endpoints(&server.origin(), &format!("{}/msi", server.origin()));
    let params = pintaildb_httpfs::client::HttpParams::default();
    let url = format!("{}/devstoreaccount1/testing-private/l.csv", server.origin());

    let principal = |secret: &str| ClientSecret {
        tenant_id: "tenant".into(),
        client_id: "app".into(),
        client_secret: secret.into(),
    };
    assert_eq!(
        principal("wrong").get_token(&params).unwrap_err(),
        "ClientSecretCredential authentication failed (HTTP 401): AADSTS7000215: Invalid client secret provided."
    );
    // one token for every request while it is valid
    let credential = Credential::Token(CachedToken::shared(
        format!("test-principal-{}", server.port),
        Box::new(principal(CLIENT_SECRET)),
    ));
    for _ in 0..3 {
        let response = pintaildb_azure::rest::send(
            pintaildb_httpfs::client::Method::Head,
            &url,
            &[],
            bytes::Bytes::new(),
            &credential,
            &params,
        )
        .unwrap();
        assert_eq!(response.status, 200);
    }
    assert_eq!(server.token_requests.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(server.take_log().iter().all(|(_, _, scheme)| scheme == "bearer"));

    let token = ManagedIdentity(IdentityId::ClientId("mi".into()))
        .get_token(&params)
        .unwrap();
    assert!(token.token.starts_with("token-mi-"), "{}", token.token);
    let token = ManagedIdentity(IdentityId::System).get_token(&params).unwrap();
    assert!(token.token.starts_with("token-system-"), "{}", token.token);

    // a service principal's token is asked for through the proxy, a managed identity's of the machine itself
    let proxy = pintaildb_httpfs::test_server::TestProxy::start();
    let through = pintaildb_httpfs::client::HttpParams {
        keep_alive: false,
        proxy: Some(pintaildb_httpfs::client::Proxy {
            host: "127.0.0.1".into(),
            port: proxy.port,
            username: String::new(),
            password: String::new(),
        }),
        ..params.clone()
    };
    principal(CLIENT_SECRET).get_token(&through).unwrap();
    assert!(seen(&proxy)[0].starts_with(&format!("POST {}/tenant/oauth2/v2.0/token ", server.origin())));
    ManagedIdentity(IdentityId::System).get_token(&through).unwrap();
    assert!(seen(&proxy).is_empty());

    // a token that the account does not know
    let stale = Credential::Token(CachedToken::shared(
        format!("test-static-{}", server.port),
        Box::new(pintaildb_azure::credentials::StaticToken("nope".into())),
    ));
    let failure = pintaildb_azure::rest::send(
        pintaildb_httpfs::client::Method::Get,
        &url,
        &[],
        bytes::Bytes::new(),
        &stale,
        &params,
    )
    .unwrap_err();
    assert!(
        matches!(&failure, pintaildb_azure::rest::RequestFailure::Storage(error) if error.code == "InvalidAuthenticationInfo"),
        "{failure:?}"
    );
}

/// A filter on a hive partition lists only the directories it allows, where the types are known before every file is
/// found: `abfss://` goes into no other, and `az://` lists the directories beside the one a page ends in. The rows are
/// those of the whole listing, which a `LIMIT` does not wait for either.
#[test]
fn a_partition_filter_lists_only_the_directories_it_allows() {
    let server = TestServer::start();
    // 10 years of 2 months of 150 files, `i` the number of the file
    for file in 0..3000 {
        let (year, month) = (2000 + file / 300, 1 + file % 300 / 150);
        server.put(
            "c",
            &format!("csv/y={year}/m={month}/f{file:04}.csv"),
            format!("i\n{file}\n").into_bytes(),
        );
    }
    server.page_size.store(100, std::sync::atomic::Ordering::SeqCst);
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "CREATE SECRET s (TYPE azure, CONNECTION_STRING '{}'); SET threads = 2",
            server.connection_string()
        ))
        .unwrap();
    let mut run = |query: &str| {
        server.take_log();
        let result = connection
            .query(query)
            .unwrap_or_else(|error| panic!("{query}: {error}"));
        let lists = server
            .take_log()
            .iter()
            .filter(|(_, target, _)| target.contains("comp=list&") || target.contains("resource=filesystem"))
            .count();
        let rows: Vec<String> = (0..result.row_count())
            .map(|row| {
                let columns: Vec<String> = (0..result.column_count())
                    .map(|column| result.value(column, row).try_to_string().unwrap())
                    .collect();
                columns.join(" ")
            })
            .collect();
        (rows.join(","), lists)
    };
    let sums = "count(*), min(i), max(i)";
    // the requests of the whole listing: 30 pages, or a directory, its 10 and their 20 of 2 pages each
    for (scheme, whole) in [("az", 30), ("abfss", 51)] {
        let csv = format!("read_csv('{scheme}://c/csv/*/*/*.csv', hive_types = {{'y': 'INTEGER', 'm': 'INTEGER'}})");
        assert_eq!(
            run(&format!("SELECT {sums} FROM {csv}")),
            ("3000 0 2999".to_string(), whole),
            "{scheme}"
        );
        for (filter, rows, most) in [
            ("y = 2005", "300 1500 1799", 9),
            ("y = 2005 AND m = 2", "150 1650 1799", 7),
            ("y IN (2001, 2003)", "600 300 1199", 14),
            ("y = 2000 AND m = 1", "150 0 149", 6),
            ("y = 1999", "0 NULL NULL", 4),
            // in every year, where too little is left out to save a request: the first two years tell
            ("m = 2", "1500 150 2999", 33),
            // filters that rule out no directory
            ("y + i = 2005", "1 5 5", whole),
            ("y = 2009 OR i = 3", "301 3 2999", whole),
        ] {
            let (result, lists) = run(&format!("SELECT {sums} FROM {csv} WHERE {filter}"));
            assert_eq!(result, rows, "{scheme}: {filter}");
            assert!(lists <= most, "{scheme}: {filter}: {lists} lists");
        }
        // two scans of one query, each with a filter of its own or none
        let (result, _) = run(&format!(
            "WITH t AS NOT MATERIALIZED (FROM {csv}) SELECT (SELECT count(*) FROM t WHERE y = 2001), \
             (SELECT count(*) FROM t), (SELECT count(*) FROM t WHERE y = 2002 AND m = 1)"
        ));
        assert_eq!(result, "300 3000 150", "{scheme}");
        // the first page or directories alone
        let (result, lists) = run(&format!("SELECT i FROM {csv} LIMIT 1"));
        assert_eq!(result, "0", "{scheme}");
        assert!(lists <= 4, "{scheme}: {lists}");
        // types not given take every file
        let untyped = format!("SELECT {sums} FROM read_csv('{scheme}://c/csv/*/*/*.csv') WHERE y = 2005");
        assert_eq!(run(&untyped), ("300 1500 1799".to_string(), whole), "{scheme}");
        let (plan, _) = run(&format!("EXPLAIN SELECT i FROM {csv} WHERE y = 2005"));
        assert!(
            plan.contains("File Filters") && plan.contains("300") && !plan.contains("300/"),
            "{plan}"
        );
    }
    // what is under a final `**` is listed as blobs are
    let (result, lists) = run(
        "SELECT count(*), min(i), max(i) FROM read_csv('abfss://c/csv/**', hive_partitioning = true, \
         hive_types = {'y': 'INTEGER', 'm': 'INTEGER'}) WHERE y = 2005",
    );
    assert_eq!(result, "300 1500 1799");
    assert!(lists <= 9, "{lists}");
}

/// What a request of an account is signed with, or the secret a token is asked for with, is not sent to another server
/// that a redirect names; a public blob is read from there.
#[test]
fn a_redirect_to_another_server_gets_no_credentials() {
    use pintaildb_azure::credentials::{CachedToken, Credential, StaticToken};
    use pintaildb_httpfs::client::{HttpParams, Method};
    use pintaildb_httpfs::test_server::TestServer;
    let (server, other) = (TestServer::start(), TestServer::start());
    other.put("account/c/f", b"hello".to_vec());
    let redirects = &server.behaviour.redirects;
    redirects
        .lock()
        .unwrap()
        .insert("/account/c/f".into(), other.url("account/c/f"));
    let send = |method, body: &'static [u8], credential: &Credential| {
        pintaildb_azure::rest::send(
            method,
            &server.url("account/c/f"),
            &[],
            bytes::Bytes::from_static(body),
            credential,
            &HttpParams::default(),
        )
    };
    let token = CachedToken::shared(
        format!("test-redirect-{}", server.port),
        Box::new(StaticToken("the-token".into())),
    );
    for credential in [
        Credential::Token(token),
        Credential::SharedKey {
            account: "account".into(),
            key: b"the-key".to_vec(),
        },
        Credential::Anonymous,
    ] {
        let signed = credential != Credential::Anonymous;
        let answer = send(Method::Get, b"", &credential).unwrap();
        assert_eq!(&answer.body[..], b"hello");
        let first = std::mem::take(&mut *server.behaviour.requests.lock().unwrap());
        let there = std::mem::take(&mut *other.behaviour.requests.lock().unwrap());
        let authorized = |requests: &[(String, Vec<(String, String)>)]| {
            let mut headers = requests.iter().flat_map(|(_, headers)| headers);
            headers.any(|(name, _)| name == "authorization")
        };
        assert_eq!((first.len(), there.len()), (1, 1));
        assert_eq!((authorized(&first), authorized(&there)), (signed, false));
        // what is written is for the account alone
        assert!(send(Method::Put, b"data", &credential).is_err());
        assert!(other.behaviour.requests.lock().unwrap().is_empty());
        server.behaviour.requests.lock().unwrap().clear();
    }
}
