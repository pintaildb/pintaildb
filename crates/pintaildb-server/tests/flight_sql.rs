//! A real Arrow Flight SQL client (`arrow-flight`'s `FlightSqlServiceClient`) against an in-process `pintaildb-server`:
//! login, updates, queries streamed as record batches, errors, sessions, TLS and the metrics.

use arrow_flight::sql::client::FlightSqlServiceClient;
use futures::TryStreamExt;
use pintaildb::arrow::array::{Array, Date32Array, Decimal128Array, Int64Array, StringArray};
use pintaildb::arrow::datatypes::DataType;
use pintaildb::arrow::record_batch::RecordBatch;
use pintaildb_server::config::{Config, Flight, Limits, Tls, User, to_hex};
use pintaildb_server::{Server, hash_password};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint};

const PASSWORD: &str = "correct horse";

fn config() -> Config {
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
        notebook: None,
        flight: Some(Flight {
            listen: "127.0.0.1:0".parse().unwrap(),
            session_idle_secs: 600,
            max_message_mb: 256,
            compression: Default::default(),
        }),
        users: vec![
            User {
                name: "alice".into(),
                salt: to_hex(&salt),
                salted_password: to_hex(&salted),
                databases: vec!["sales".into()],
            },
            User {
                name: "bob".into(),
                salt: to_hex(&salt),
                salted_password: to_hex(&salted),
                databases: vec!["sales".into(), "hr".into()],
            },
        ],
    }
}

/// The server of `config` with its Flight SQL listener on a free port, and that port's address.
async fn start(config: Config) -> (Arc<Server>, SocketAddr) {
    config.check().unwrap();
    let server = Server::new(config).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(pintaildb_server::flight::serve(server.clone(), listener));
    (server, address)
}

async fn client(address: SocketAddr) -> FlightSqlServiceClient<Channel> {
    let channel = Endpoint::from_shared(format!("http://{address}"))
        .unwrap()
        .connect()
        .await
        .unwrap();
    FlightSqlServiceClient::new(channel)
}

async fn logged_in(address: SocketAddr) -> FlightSqlServiceClient<Channel> {
    let mut client = client(address).await;
    client.handshake("alice", PASSWORD).await.unwrap();
    client
}

/// The batches of `sql`, and the schema its FlightInfo announced.
async fn query(
    client: &mut FlightSqlServiceClient<Channel>,
    sql: &str,
) -> Result<(pintaildb::arrow::datatypes::Schema, Vec<RecordBatch>), String> {
    let info = client.execute(sql.into(), None).await.map_err(|e| e.to_string())?;
    let schema = info.clone().try_decode_schema().map_err(|e| e.to_string())?;
    let mut batches = Vec::new();
    for endpoint in info.endpoint {
        let ticket = endpoint.ticket.unwrap();
        let stream = client.do_get(ticket).await.map_err(|e| e.to_string())?;
        batches.extend(stream.try_collect::<Vec<_>>().await.map_err(|e| e.to_string())?);
    }
    Ok((schema, batches))
}

fn column<T: 'static>(batch: &RecordBatch, index: usize) -> &T {
    batch.column(index).as_any().downcast_ref::<T>().unwrap()
}

#[tokio::test]
async fn queries_stream_record_batches_and_updates_count_rows() {
    let (server, address) = start(config()).await;
    let mut client = logged_in(address).await;
    client
        .execute_update(
            "CREATE TABLE t (i BIGINT, s VARCHAR, d DATE, m DECIMAL(9, 2))".into(),
            None,
        )
        .await
        .unwrap();
    let inserted = client
        .execute_update(
            "INSERT INTO t SELECT range, CASE WHEN range % 10 = 0 THEN NULL ELSE 'row ' || range END, \
             DATE '2026-01-01' + (range % 30)::INTEGER, range / 4 FROM range(10000)"
                .into(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(inserted, 10000);
    assert_eq!(
        client
            .execute_update("DELETE FROM t WHERE i >= 9000".into(), None)
            .await
            .unwrap(),
        1000
    );

    let (schema, batches) = query(&mut client, "SELECT i, s, d, m FROM t ORDER BY i").await.unwrap();
    let types: Vec<&DataType> = schema.fields().iter().map(|field| field.data_type()).collect();
    assert_eq!(
        types,
        [
            &DataType::Int64,
            &DataType::Utf8,
            &DataType::Date32,
            &DataType::Decimal128(9, 2)
        ]
    );
    assert!(batches.len() > 1, "a batch per chunk, not one for everything");
    assert_eq!(batches.iter().map(RecordBatch::num_rows).sum::<usize>(), 9000);
    let first = &batches[0];
    assert_eq!(first.schema().as_ref(), &schema);
    assert_eq!(column::<Int64Array>(first, 0).value(3), 3);
    assert!(column::<StringArray>(first, 1).is_null(0));
    assert_eq!(column::<StringArray>(first, 1).value(3), "row 3");
    assert_eq!(column::<Date32Array>(first, 2).value(1), 20454 + 1);
    assert_eq!(column::<Decimal128Array>(first, 3).value(3), 75);
    let sum: i64 = batches
        .iter()
        .map(|batch| column::<Int64Array>(batch, 0).values().iter().sum::<i64>())
        .sum();
    assert_eq!(sum, 8999 * 9000 / 2);

    // an empty result still has its schema
    let (schema, batches) = query(&mut client, "SELECT s FROM t WHERE false").await.unwrap();
    assert_eq!(schema.field(0).name(), "s");
    assert_eq!(batches.iter().map(RecordBatch::num_rows).sum::<usize>(), 0);

    let error = query(&mut client, "SELECT * FROM nope").await.unwrap_err();
    assert!(error.contains("nope"), "{error}");
    let error = client
        .execute_update("INSERT INTO t VALUES ('x')".into(), None)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("Conversion") || error.to_string().contains("column"),
        "{error}"
    );

    let metrics = server.render_metrics();
    assert!(
        metrics.contains("pintaildb_queries_total{outcome=\"ok\"} 5\n"),
        "{metrics}"
    );
    assert!(
        metrics.contains("pintaildb_queries_total{outcome=\"error\"} 1\n"),
        "{metrics}"
    );
    assert!(metrics.contains("pintaildb_result_rows_total 9000\n"), "{metrics}");
    assert!(metrics.contains("pintaildb_sessions 1\n"), "{metrics}");
}

#[tokio::test]
async fn clients_cannot_give_credentials() {
    let mut config = config();
    config.external_access = true;
    let (_server, address) = start(config).await;
    let mut client = logged_in(address).await;
    for sql in [
        "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'hidden')",
        "CREATE PERSISTENT SECRET s (TYPE s3, KEY_ID 'key', SECRET 'hidden')",
        "DROP SECRET IF EXISTS s",
        "SET s3_secret_access_key = 'hidden'",
        "SELECT 1; CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'hidden')",
    ] {
        let mut errors = vec![query(&mut client, sql).await.unwrap_err()];
        errors.push(client.execute_update(sql.into(), None).await.unwrap_err().to_string());
        if !sql.contains(';') {
            errors.push(match client.prepare(sql.into(), None).await {
                Err(error) => error.to_string(),
                Ok(mut prepared) => prepared.execute_update().await.unwrap_err().to_string(),
            });
        }
        for error in errors {
            // where several statements in one request are not taken, that is the reason
            let several = sql.contains(';') && error.contains("multiple statements");
            assert!(several || error.contains("takes no credentials"), "{sql}: {error}");
            assert!(!error.contains("hidden"), "{sql}: {error}");
        }
    }
    let secrets = scalar(&mut client, "SELECT count(*) FROM pintaildb_secrets()").await;
    assert_eq!(secrets.unwrap(), "0");
}

#[tokio::test]
async fn listed_folders_are_read_with_the_servers_keys() {
    use pintaildb_httpfs::test_server::{S3Credentials, TestServer};
    use std::os::unix::fs::PermissionsExt;
    let store = TestServer::start();
    store.put("bucket/open/t.csv", b"i\n1\n2\n".to_vec());
    *store.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "hidden".into(),
        region: "eu-west-1".into(),
    });
    let keys = std::env::temp_dir().join(format!("pintail-flight-keys-{}.toml", std::process::id()));
    std::fs::write(&keys, "access_key_id = \"key\"\nsecret_access_key = \"hidden\"\n").unwrap();
    std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut config = config();
    config.s3 = Some(pintaildb_server::config::S3 {
        region: Some("eu-west-1".into()),
        endpoint: Some(format!("127.0.0.1:{}", store.port)),
        url_style: Some("path".into()),
        use_ssl: Some(false),
        credentials_file: Some(keys.clone()),
    });
    config.remote_files = vec![pintaildb_server::config::RemoteFiles {
        paths: vec!["s3://bucket/open".into()],
        databases: vec!["sales".into()],
    }];
    let (_server, address) = start(config).await;
    let mut client = logged_in(address).await;
    let sum = scalar(&mut client, "SELECT sum(i)::VARCHAR FROM 's3://bucket/open/t.csv'").await;
    assert_eq!(sum.unwrap(), "3");
    let write = "COPY (SELECT 1) TO 's3://bucket/open/new.csv'";
    let error = client.execute_update(write.into(), None).await.unwrap_err().to_string();
    assert!(error.contains("may only read"), "{error}");
    let _ = std::fs::remove_file(&keys);
}

#[tokio::test]
async fn logins_are_checked_and_sessions_are_their_own() {
    let mut config = config();
    config.flight.as_mut().unwrap().session_idle_secs = 1;
    let (_server, address) = start(config).await;

    let mut stranger = client(address).await;
    assert!(stranger.handshake("alice", "wrong").await.is_err());
    assert!(stranger.handshake("mallory", PASSWORD).await.is_err());
    let error = query(&mut stranger, "SELECT 1").await.unwrap_err();
    assert!(error.contains("log in"), "{error}");

    // bob may open two databases, so he must say which; never one he may not open
    let mut bob = client(address).await;
    assert!(bob.handshake("bob", PASSWORD).await.is_err());
    bob.set_header("database", "payroll");
    assert!(bob.handshake("bob", PASSWORD).await.is_err());
    bob.set_header("database", "hr");
    bob.handshake("bob", PASSWORD).await.unwrap();
    bob.execute_update("CREATE TABLE salaries AS SELECT 1 AS x".into(), None)
        .await
        .unwrap();

    // a session keeps its own state; the database is shared
    let mut alice = logged_in(address).await;
    alice
        .execute_update("CREATE TEMP TABLE mine AS SELECT 1 AS x".into(), None)
        .await
        .unwrap();
    alice
        .execute_update("CREATE TABLE shared AS SELECT 2 AS y".into(), None)
        .await
        .unwrap();
    let mut alice_too = logged_in(address).await;
    assert!(query(&mut alice_too, "SELECT x FROM mine").await.is_err());
    assert!(query(&mut alice_too, "SELECT y FROM shared").await.is_ok());
    // bob's table is in hr, not in sales
    assert!(query(&mut alice_too, "SELECT x FROM salaries").await.is_err());
    assert!(query(&mut bob, "SELECT x FROM salaries").await.is_ok());

    // unused past session_idle_secs, a session is closed
    tokio::time::sleep(Duration::from_millis(1300)).await;
    let error = query(&mut alice, "SELECT 1").await.unwrap_err();
    assert!(error.contains("log in again"), "{error}");
}

#[tokio::test]
async fn sessions_count_against_max_connections() {
    let mut config = config();
    config.limits.max_connections = 1;
    let (_server, address) = start(config).await;
    let _first = logged_in(address).await;
    let error = client(address).await.handshake("alice", PASSWORD).await.unwrap_err();
    assert!(error.to_string().contains("max_connections"), "{error}");
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/tls").join(name)
}

#[tokio::test]
async fn flight_takes_the_tls_of_the_server() {
    let mut config = config();
    config.plaintext = false;
    config.tls = Some(Tls {
        cert: fixture("server.crt"),
        key: fixture("server.key"),
    });
    let (_server, address) = start(config).await;
    let ca = Certificate::from_pem(std::fs::read(fixture("ca.crt")).unwrap());
    let channel = Endpoint::from_shared(format!("https://localhost:{}", address.port()))
        .unwrap()
        .tls_config(ClientTlsConfig::new().ca_certificate(ca).domain_name("localhost"))
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut client = FlightSqlServiceClient::new(channel);
    client.handshake("alice", PASSWORD).await.unwrap();
    let (_, batches) = query(&mut client, "SELECT 42 AS answer").await.unwrap();
    assert_eq!(batches[0].num_rows(), 1);
    // without TLS, nothing gets through
    let plain = Endpoint::from_shared(format!("http://127.0.0.1:{}", address.port()))
        .unwrap()
        .connect()
        .await;
    if let Ok(channel) = plain {
        assert!(
            FlightSqlServiceClient::new(channel)
                .handshake("alice", PASSWORD)
                .await
                .is_err()
        );
    }
}

/// A client that stops reading a result stops its query: the session is free for the next one at once.
/// A client that has a query's result or its error can run the next one at once, where none may wait.
#[tokio::test]
async fn a_query_gives_its_turn_back_before_its_client_has_the_end() {
    let mut config = config();
    config.limits.max_running_queries = 1;
    config.limits.queue_timeout_ms = 0;
    let (_server, address) = start(config).await;
    let mut client = logged_in(address).await;
    for i in 0..20 {
        let (_, batches) = query(&mut client, "SELECT i FROM range(3) t(i)").await.unwrap();
        assert_eq!(batches.iter().map(RecordBatch::num_rows).sum::<usize>(), 3, "{i}");
        // it fails while it runs, not when it is planned
        let error = query(&mut client, "SELECT error('no' || i) FROM range(3) t(i)")
            .await
            .unwrap_err();
        assert!(!error.contains("too many queries"), "{i}: {error}");
    }
}

#[tokio::test]
async fn a_result_left_unread_stops_its_query() {
    let (server, address) = start(config()).await;
    let mut client = logged_in(address).await;
    let info = client
        .execute("SELECT range AS i FROM range(1000000000000)".into(), None)
        .await
        .unwrap();
    let ticket = info.endpoint[0].ticket.clone().unwrap();
    let mut stream = client.do_get(ticket).await.unwrap();
    assert!(stream.try_next().await.unwrap().is_some());
    drop(stream);
    let started = std::time::Instant::now();
    let (_, batches) = tokio::time::timeout(Duration::from_secs(20), query(&mut client, "SELECT 7 AS x"))
        .await
        .expect("the session was let go")
        .unwrap();
    assert_eq!(
        column::<pintaildb::arrow::array::Int32Array>(&batches[0], 0).value(0),
        7
    );
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    assert!(
        server
            .render_metrics()
            .contains("pintaildb_queries_total{outcome=\"interrupted\"} 1\n")
    );
}

/// Prepared statements: the schemas they announce, parameters bound from Arrow, a query per binding and an update per
/// row of values; and their handles are the session's own.
#[tokio::test]
async fn prepared_statements_bind_arrow_parameters() {
    use pintaildb::arrow::array::{Float64Array, Int32Array, TimestampMicrosecondArray};
    use pintaildb::arrow::datatypes::{Field, Schema};
    let (_server, address) = start(config()).await;
    let mut client = logged_in(address).await;
    client
        .execute_update(
            "CREATE TABLE p (id INTEGER, name VARCHAR, score DOUBLE, seen TIMESTAMP)".into(),
            None,
        )
        .await
        .unwrap();

    let mut insert = client
        .prepare("INSERT INTO p VALUES ($1, $2, $3, $4)".into(), None)
        .await
        .unwrap();
    assert_eq!(insert.parameter_schema().unwrap().fields().len(), 4);
    let values = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("1", DataType::Int32, true),
            Field::new("2", DataType::Utf8, true),
            Field::new("3", DataType::Float64, true),
            Field::new(
                "4",
                DataType::Timestamp(pintaildb::arrow::datatypes::TimeUnit::Microsecond, None),
                true,
            ),
        ])),
        vec![
            Arc::new(Int32Array::from(vec![1, 2, 3])),
            Arc::new(StringArray::from(vec![Some("ann"), None, Some("o'brien")])),
            Arc::new(Float64Array::from(vec![1.5, 2.5, 3.5])),
            Arc::new(TimestampMicrosecondArray::from(vec![0, 86_400_000_000, 1_000_000])),
        ],
    )
    .unwrap();
    insert.set_parameters(values).unwrap();
    assert_eq!(insert.execute_update().await.unwrap(), 3, "an update per row of values");

    let mut select = client
        .prepare("SELECT name, score FROM p WHERE id >= $1 ORDER BY id".into(), None)
        .await
        .unwrap();
    let schema = select.dataset_schema().unwrap();
    assert_eq!(schema.field(0).name(), "name");
    assert_eq!(schema.field(1).data_type(), &DataType::Float64);
    for (from, names) in [(2, vec![None, Some("o'brien")]), (3, vec![Some("o'brien")])] {
        let bound = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new("1", DataType::Int32, false)])),
            vec![Arc::new(Int32Array::from(vec![from]))],
        )
        .unwrap();
        select.set_parameters(bound).unwrap();
        let info = select.execute().await.unwrap();
        let ticket = info.endpoint[0].ticket.clone().unwrap();
        let batches: Vec<RecordBatch> = client.do_get(ticket).await.unwrap().try_collect().await.unwrap();
        let got: Vec<Option<&str>> = batches
            .iter()
            .flat_map(|batch| column::<StringArray>(batch, 0).iter())
            .collect();
        assert_eq!(got, names);
    }
    let (_, batches) = query(&mut client, "SELECT count(*), sum(epoch(seen)) FROM p")
        .await
        .unwrap();
    assert_eq!(column::<Int64Array>(&batches[0], 0).value(0), 3);

    // a statement of one session is not another's
    let mut other = logged_in(address).await;
    let info = select.execute().await.unwrap();
    let ticket = info.endpoint[0].ticket.clone().unwrap();
    let error = match other.do_get(ticket).await {
        Ok(stream) => stream.try_collect::<Vec<_>>().await.unwrap_err().to_string(),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("no such prepared statement"), "{error}");
    let info = select.execute().await.unwrap();
    let ticket = info.endpoint[0].ticket.clone().unwrap();
    select.close().await.unwrap();
    let closed = match client.do_get(ticket).await {
        Ok(stream) => stream.try_collect::<Vec<_>>().await.is_err(),
        Err(_) => true,
    };
    assert!(closed, "a closed statement runs no more");
}

/// The metadata ADBC asks for: the server, the databases, their schemas, tables and views, and the table types.
#[tokio::test]
async fn metadata_lists_the_session_database() {
    use arrow_flight::sql::{CommandGetDbSchemas, CommandGetTables, SqlInfo};
    let (_server, address) = start(config()).await;
    let mut client = logged_in(address).await;
    client
        .execute_update("CREATE TABLE orders (id INTEGER, total DECIMAL(9, 2))".into(), None)
        .await
        .unwrap();
    client
        .execute_update("CREATE VIEW big AS SELECT * FROM orders WHERE total > 100".into(), None)
        .await
        .unwrap();
    client
        .execute_update("CREATE SCHEMA staging".into(), None)
        .await
        .unwrap();
    client
        .execute_update("CREATE TABLE staging.raw (line VARCHAR)".into(), None)
        .await
        .unwrap();

    async fn fetch(client: &mut FlightSqlServiceClient<Channel>, info: arrow_flight::FlightInfo) -> Vec<RecordBatch> {
        let ticket = info.endpoint[0].ticket.clone().unwrap();
        client.do_get(ticket).await.unwrap().try_collect().await.unwrap()
    }
    let strings = |batches: &[RecordBatch], index: usize| -> Vec<String> {
        batches
            .iter()
            .flat_map(|batch| {
                column::<StringArray>(batch, index)
                    .iter()
                    .map(|v| v.unwrap_or("").to_string())
            })
            .collect()
    };

    let info = client.get_sql_info(vec![SqlInfo::FlightSqlServerName]).await.unwrap();
    let batches = fetch(&mut client, info).await;
    assert_eq!(batches[0].num_rows(), 1);
    assert!(format!("{:?}", batches[0].column(1)).contains("PintailDB"));

    let info = client.get_catalogs().await.unwrap();
    let catalogs = strings(&fetch(&mut client, info).await, 0);
    assert_eq!(catalogs, ["memory"]);

    let info = client
        .get_db_schemas(CommandGetDbSchemas {
            catalog: None,
            db_schema_filter_pattern: None,
        })
        .await
        .unwrap();
    let schemas = strings(&fetch(&mut client, info).await, 1);
    assert!(
        schemas.contains(&"main".to_string()) && schemas.contains(&"staging".to_string()),
        "{schemas:?}"
    );
    assert!(!schemas.contains(&"pg_catalog".to_string()), "{schemas:?}");

    let info = client
        .get_tables(CommandGetTables {
            catalog: None,
            db_schema_filter_pattern: None,
            table_name_filter_pattern: None,
            table_types: vec![],
            include_schema: true,
        })
        .await
        .unwrap();
    let batches = fetch(&mut client, info).await;
    let tables: Vec<(String, String, String)> = strings(&batches, 1)
        .into_iter()
        .zip(strings(&batches, 2))
        .zip(strings(&batches, 3))
        .map(|((schema, table), kind)| (schema, table, kind))
        .collect();
    assert_eq!(
        tables,
        [
            ("main".to_string(), "big".to_string(), "VIEW".to_string()),
            ("main".to_string(), "orders".to_string(), "TABLE".to_string()),
            ("staging".to_string(), "raw".to_string(), "TABLE".to_string()),
        ]
    );
    // each table's schema, as an IPC message
    let ipc = batches[0]
        .column(4)
        .as_any()
        .downcast_ref::<pintaildb::arrow::array::BinaryArray>()
        .unwrap();
    let schema = arrow_ipc::convert::try_schema_from_ipc_buffer(ipc.value(1)).unwrap();
    assert_eq!(schema.field(1).data_type(), &DataType::Decimal128(9, 2));

    // patterns and types filter
    let info = client
        .get_tables(CommandGetTables {
            catalog: None,
            db_schema_filter_pattern: Some("stag%".into()),
            table_name_filter_pattern: None,
            table_types: vec!["TABLE".into()],
            include_schema: false,
        })
        .await
        .unwrap();
    assert_eq!(strings(&fetch(&mut client, info).await, 2), ["raw"]);

    let info = client.get_table_types().await.unwrap();
    assert_eq!(strings(&fetch(&mut client, info).await, 0), ["TABLE", "VIEW"]);
}

/// The rows of `SELECT count(*) FROM t` as the client sees it, in transaction `transaction` if one.
async fn count(client: &mut FlightSqlServiceClient<Channel>, transaction: Option<bytes::Bytes>) -> Result<i64, String> {
    let info = client
        .execute("SELECT count(*) FROM t".into(), transaction)
        .await
        .map_err(|e| e.to_string())?;
    let ticket = info.endpoint[0].ticket.clone().unwrap();
    let batches: Vec<RecordBatch> = client
        .do_get(ticket)
        .await
        .map_err(|e| e.to_string())?
        .try_collect()
        .await
        .map_err(|e| e.to_string())?;
    Ok(column::<Int64Array>(&batches[0], 0).value(0))
}

/// Transactions: what they change is seen only inside them until they commit, a rollback undoes it, a session has one
/// at a time, and while one is open a statement must name it.
#[tokio::test]
async fn transactions_commit_roll_back_and_guard_their_statements() {
    use arrow_flight::sql::EndTransaction;
    let (_server, address) = start(config()).await;
    let mut client = logged_in(address).await;
    let mut other = logged_in(address).await;
    client
        .execute_update("CREATE TABLE t (i INTEGER)".into(), None)
        .await
        .unwrap();

    let first = client.begin_transaction().await.unwrap();
    let error = client.begin_transaction().await.unwrap_err().to_string();
    assert!(error.contains("transaction open"), "{error}");
    assert_eq!(
        client
            .execute_update("INSERT INTO t VALUES (1), (2)".into(), Some(first.clone()))
            .await
            .unwrap(),
        2
    );
    let error = client
        .execute_update("INSERT INTO t VALUES (3)".into(), None)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("transaction open"), "{error}");
    let error = count(&mut client, None).await.unwrap_err();
    assert!(error.contains("transaction open"), "{error}");
    assert_eq!(count(&mut client, Some(first.clone())).await.unwrap(), 2);
    // a statement of another session's transaction is not this one's
    let error = count(&mut other, Some(first.clone())).await.unwrap_err();
    assert!(error.contains("no such transaction"), "{error}");
    assert_eq!(
        count(&mut other, None).await.unwrap(),
        0,
        "uncommitted rows are the transaction's own"
    );
    client
        .end_transaction(first.clone(), EndTransaction::Rollback)
        .await
        .unwrap();
    assert_eq!(count(&mut client, None).await.unwrap(), 0);
    let error = client
        .end_transaction(first.clone(), EndTransaction::Commit)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("no such transaction"), "{error}");
    let error = count(&mut client, Some(first)).await.unwrap_err();
    assert!(error.contains("no such transaction"), "{error}");

    // a statement prepared in a transaction runs in it, and only while it is open
    let second = client.begin_transaction().await.unwrap();
    let mut insert = client
        .prepare("INSERT INTO t VALUES (10)".into(), Some(second.clone()))
        .await
        .unwrap();
    assert_eq!(insert.execute_update().await.unwrap(), 1);
    assert_eq!(insert.execute_update().await.unwrap(), 1);
    client.end_transaction(second, EndTransaction::Commit).await.unwrap();
    assert_eq!(count(&mut other, None).await.unwrap(), 2);
    let error = insert.execute_update().await.unwrap_err().to_string();
    assert!(error.contains("no such transaction"), "{error}");

    // a commit that fails leaves the session free for the next transaction
    client
        .execute_update("CREATE TABLE u (k INTEGER PRIMARY KEY)".into(), None)
        .await
        .unwrap();
    let third = client.begin_transaction().await.unwrap();
    client
        .execute_update("INSERT INTO u VALUES (1)".into(), Some(third.clone()))
        .await
        .unwrap();
    other
        .execute_update("INSERT INTO u VALUES (1)".into(), None)
        .await
        .unwrap();
    let error = client
        .end_transaction(third, EndTransaction::Commit)
        .await
        .unwrap_err()
        .to_string();
    assert!(!error.is_empty());
    assert_eq!(count(&mut client, None).await.unwrap(), 2);
    let fourth = client.begin_transaction().await.unwrap();
    client.end_transaction(fourth, EndTransaction::Rollback).await.unwrap();
}

/// `CancelFlightInfo` interrupts the query of the FlightInfo it names while the session runs it, and nothing else.
#[tokio::test]
async fn cancel_flight_info_interrupts_the_running_query() {
    use arrow_flight::{Action, CancelFlightInfoRequest, CancelFlightInfoResult, CancelStatus};
    use prost::Message;
    let (_server, address) = start(config()).await;
    let mut client = logged_in(address).await;
    let cancel = |client: &mut FlightSqlServiceClient<Channel>, info: arrow_flight::FlightInfo| {
        let mut client = client.clone();
        async move {
            let action = Action::new("CancelFlightInfo", CancelFlightInfoRequest::new(info).encode_to_vec());
            let mut answers = client.do_action(action).await.unwrap();
            let answer = answers.message().await.unwrap().unwrap();
            CancelFlightInfoResult::decode(answer.body).unwrap().status()
        }
    };
    let long = client
        .execute("SELECT count(*) FROM range(1000000000000)".into(), None)
        .await
        .unwrap();
    // a query that does not run is not cancelled
    assert_eq!(cancel(&mut client, long.clone()).await, CancelStatus::NotCancellable);

    let mut reader = client.clone();
    let ticket = long.endpoint[0].ticket.clone().unwrap();
    let running = tokio::spawn(async move {
        match reader.do_get(ticket).await {
            Ok(stream) => stream
                .try_collect::<Vec<_>>()
                .await
                .map(drop)
                .map_err(|e| e.to_string()),
            Err(error) => Err(error.to_string()),
        }
    });
    let mut status = CancelStatus::NotCancellable;
    for _ in 0..100 {
        status = cancel(&mut client, long.clone()).await;
        if status == CancelStatus::Cancelling {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(status, CancelStatus::Cancelling);
    let error = tokio::time::timeout(Duration::from_secs(20), running)
        .await
        .expect("the query stopped")
        .unwrap()
        .unwrap_err();
    assert!(error.contains("Interrupted"), "{error}");
    assert_eq!(cancel(&mut client, long).await, CancelStatus::NotCancellable);
    // the interruption ends with its query
    let (_, batches) = query(&mut client, "SELECT 7 AS x").await.unwrap();
    assert_eq!(
        column::<pintaildb::arrow::array::Int32Array>(&batches[0], 0).value(0),
        7
    );
}

/// A bulk ingest of `batches` into `table`, created or appended to as `if_missing` and `if_exists` say.
async fn ingest(
    client: &mut FlightSqlServiceClient<Channel>,
    table: &str,
    modes: (
        arrow_flight::sql::TableNotExistOption,
        arrow_flight::sql::TableExistsOption,
    ),
    temporary: bool,
    transaction: Option<bytes::Bytes>,
    batches: Vec<RecordBatch>,
) -> Result<i64, String> {
    use arrow_flight::sql::{CommandStatementIngest, TableDefinitionOptions};
    let command = CommandStatementIngest {
        table_definition_options: Some(TableDefinitionOptions {
            if_not_exist: modes.0 as i32,
            if_exists: modes.1 as i32,
        }),
        table: table.into(),
        schema: None,
        catalog: None,
        temporary,
        transaction_id: transaction,
        options: Default::default(),
    };
    client
        .execute_ingest(command, futures::stream::iter(batches.into_iter().map(Ok)))
        .await
        .map_err(|e| e.to_string())
}

/// `rows` rows of events: an id, a name (NULL every tenth), a time in UTC, an amount and a dictionary-encoded tag.
fn events(first: i64, rows: i64) -> RecordBatch {
    use pintaildb::arrow::array::{DictionaryArray, TimestampMicrosecondArray};
    use pintaildb::arrow::datatypes::{Field, Int8Type, Schema, TimeUnit};
    let ids = Int64Array::from((first..first + rows).collect::<Vec<_>>());
    let names = StringArray::from(
        (first..first + rows)
            .map(|i| (i % 10 != 0).then(|| format!("event {i}")))
            .collect::<Vec<_>>(),
    );
    let at = TimestampMicrosecondArray::from((first..first + rows).map(|i| i * 1_000_000).collect::<Vec<_>>())
        .with_timezone("UTC");
    let amounts = Decimal128Array::from((first..first + rows).map(i128::from).collect::<Vec<_>>())
        .with_precision_and_scale(9, 2)
        .unwrap();
    let tags: DictionaryArray<Int8Type> = (first..first + rows)
        .map(|i| if i % 2 == 0 { "even" } else { "odd" })
        .collect();
    let schema = Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("name", DataType::Utf8, true),
        Field::new(
            "at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            true,
        ),
        Field::new("amount", DataType::Decimal128(9, 2), true),
        Field::new("tag", tags.data_type().clone(), true),
    ]);
    RecordBatch::try_new(
        Arc::new(schema),
        vec![
            Arc::new(ids),
            Arc::new(names),
            Arc::new(at),
            Arc::new(amounts),
            Arc::new(tags),
        ],
    )
    .unwrap()
}

/// The one value of `sql`, as text.
async fn scalar(client: &mut FlightSqlServiceClient<Channel>, sql: &str) -> Result<String, String> {
    let (_, batches) = query(client, sql).await?;
    let column = batches[0].column(0);
    Ok(pintaildb::arrow::util::display::array_value_to_string(column, 0).unwrap())
}

/// Bulk ingest: it creates, appends to and replaces tables from Arrow streams, typed as C++ reads Arrow, and it is
/// all or nothing.
#[tokio::test]
async fn ingest_creates_appends_and_replaces_tables() {
    use arrow_flight::sql::{TableExistsOption as Exists, TableNotExistOption as Missing};
    let (_server, address) = start(config()).await;
    let mut client = logged_in(address).await;
    let mut other = logged_in(address).await;
    let create = (Missing::Create, Exists::Fail);
    let append = (Missing::Fail, Exists::Append);

    let inserted = ingest(
        &mut client,
        "events",
        create,
        false,
        None,
        vec![events(0, 3000), events(3000, 2)],
    )
    .await
    .unwrap();
    assert_eq!(inserted, 3002);
    assert_eq!(
        scalar(
            &mut other,
            "SELECT string_agg(column_name || ' ' || data_type, ', ' ORDER BY ordinal_position) \
             FROM information_schema.columns WHERE table_name = 'events'"
        )
        .await
        .unwrap(),
        "id BIGINT, name VARCHAR, at TIMESTAMP WITH TIME ZONE, amount DECIMAL(9,2), tag VARCHAR"
    );
    assert_eq!(
        scalar(
            &mut other,
            "SELECT count(*) || ' ' || count(name) || ' ' || sum(amount) || ' ' || max(events.at) || ' ' || \
             count(*) FILTER (WHERE tag = 'odd') FROM events"
        )
        .await
        .unwrap(),
        "3002 2701 45045.01 1970-01-01 00:50:01+00 1501"
    );
    let error = ingest(&mut client, "events", create, false, None, vec![events(0, 1)])
        .await
        .unwrap_err();
    assert!(error.contains("already exists"), "{error}");
    assert_eq!(
        ingest(&mut client, "events", append, false, None, vec![events(5000, 10)])
            .await
            .unwrap(),
        10
    );
    assert_eq!(scalar(&mut other, "SELECT count(*) FROM events").await.unwrap(), "3012");

    // a batch the table refuses undoes the batches before it
    client
        .execute_update(
            "CREATE TABLE keyed (id BIGINT PRIMARY KEY, name VARCHAR, \"at\" TIMESTAMPTZ, amount DECIMAL(9, 2), \
             tag VARCHAR)"
                .into(),
            None,
        )
        .await
        .unwrap();
    let error = ingest(
        &mut client,
        "keyed",
        append,
        false,
        None,
        vec![events(0, 5), events(3, 5)],
    )
    .await
    .unwrap_err();
    assert!(
        error.contains("PRIMARY KEY") || error.contains("Duplicate key"),
        "{error}"
    );
    assert_eq!(scalar(&mut other, "SELECT count(*) FROM keyed").await.unwrap(), "0");

    let error = ingest(&mut client, "missing", append, false, None, vec![events(0, 1)])
        .await
        .unwrap_err();
    assert!(error.contains("does not exist"), "{error}");
    assert_eq!(
        ingest(
            &mut client,
            "events",
            (Missing::Create, Exists::Replace),
            false,
            None,
            vec![events(0, 4)]
        )
        .await
        .unwrap(),
        4
    );
    assert_eq!(scalar(&mut other, "SELECT count(*) FROM events").await.unwrap(), "4");
    // a stream with no rows still creates its table
    assert_eq!(
        ingest(&mut client, "empty", create, false, None, vec![events(0, 0)])
            .await
            .unwrap(),
        0
    );
    assert_eq!(scalar(&mut other, "SELECT count(*) FROM empty").await.unwrap(), "0");

    // a temporary table is the session's own
    assert_eq!(
        ingest(&mut client, "scratch", create, true, None, vec![events(0, 3)])
            .await
            .unwrap(),
        3
    );
    assert_eq!(scalar(&mut client, "SELECT count(*) FROM scratch").await.unwrap(), "3");
    assert!(scalar(&mut other, "SELECT count(*) FROM scratch").await.is_err());

    // in a transaction it is the transaction's
    let transaction = client.begin_transaction().await.unwrap();
    assert_eq!(
        ingest(
            &mut client,
            "later",
            create,
            false,
            Some(transaction.clone()),
            vec![events(0, 2)]
        )
        .await
        .unwrap(),
        2
    );
    client
        .end_transaction(transaction, arrow_flight::sql::EndTransaction::Rollback)
        .await
        .unwrap();
    assert!(scalar(&mut other, "SELECT count(*) FROM later").await.is_err());

    // nested types go in as LIST, STRUCT and MAP columns
    let nested = {
        use pintaildb::arrow::array::builder::Int32Builder;
        use pintaildb::arrow::array::{ListArray, MapBuilder, StringBuilder, StructArray};
        use pintaildb::arrow::datatypes::{Field, Int32Type, Schema};
        let list = ListArray::from_iter_primitive::<Int32Type, _, _>(vec![Some(vec![Some(1), None]), None]);
        let point = StructArray::from(vec![
            (
                Arc::new(Field::new("x", DataType::Int64, true)),
                Arc::new(Int64Array::from(vec![1, 2])) as pintaildb::arrow::array::ArrayRef,
            ),
            (
                Arc::new(Field::new("label", DataType::Utf8, true)),
                Arc::new(StringArray::from(vec![Some("a"), None])),
            ),
        ]);
        let mut map = MapBuilder::new(None, StringBuilder::new(), Int32Builder::new());
        map.keys().append_value("k");
        map.values().append_value(7);
        map.append(true).unwrap();
        map.append(false).unwrap();
        let map = map.finish();
        let schema = Schema::new(vec![
            Field::new("l", list.data_type().clone(), true),
            Field::new("point", point.data_type().clone(), true),
            Field::new("m", map.data_type().clone(), true),
        ]);
        RecordBatch::try_new(Arc::new(schema), vec![Arc::new(list), Arc::new(point), Arc::new(map)]).unwrap()
    };
    assert_eq!(
        ingest(&mut client, "nested", create, false, None, vec![nested])
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        scalar(
            &mut other,
            "SELECT string_agg(column_name || ' ' || data_type, ', ' ORDER BY ordinal_position) \
             FROM information_schema.columns WHERE table_name = 'nested'"
        )
        .await
        .unwrap(),
        // `label` is a keyword, quoted as C++ quotes it
        "l INTEGER[], point STRUCT(x BIGINT, \"label\" VARCHAR), m MAP(VARCHAR, INTEGER)"
    );
    assert_eq!(
        scalar(
            &mut other,
            "SELECT string_agg(coalesce(l::VARCHAR, '-') || ' ' || point::VARCHAR || ' ' || coalesce(m::VARCHAR, '-'), \
             '; ' ORDER BY point.x) FROM nested"
        )
        .await
        .unwrap(),
        "[1, NULL] {'x': 1, 'label': a} {k=7}; - {'x': 2, 'label': NULL} -"
    );

    // a type no column can have is refused, not guessed
    let untyped = {
        use pintaildb::arrow::array::NullArray;
        use pintaildb::arrow::datatypes::{Field, Schema};
        let schema = Schema::new(vec![Field::new("n", DataType::Null, true)]);
        RecordBatch::try_new(Arc::new(schema), vec![Arc::new(NullArray::new(1))]).unwrap()
    };
    let error = ingest(&mut client, "untyped", create, false, None, vec![untyped])
        .await
        .unwrap_err();
    assert!(error.contains("can not be read yet"), "{error}");
}

/// The one batch a metadata FlightInfo's ticket gives.
async fn metadata_batch(client: &mut FlightSqlServiceClient<Channel>, info: arrow_flight::FlightInfo) -> RecordBatch {
    let schema = Arc::new(info.clone().try_decode_schema().unwrap());
    let ticket = info.endpoint[0].ticket.clone().unwrap();
    let batches: Vec<RecordBatch> = client.do_get(ticket).await.unwrap().try_collect().await.unwrap();
    // an answer of no rows comes as no batches
    pintaildb::arrow::compute::concat_batches(&schema, &batches).unwrap()
}

/// The text of the rows of `batch`, a row per line, its columns separated by `|`.
fn lines(batch: &RecordBatch) -> Vec<String> {
    use pintaildb::arrow::util::display::array_value_to_string;
    (0..batch.num_rows())
        .map(|row| {
            batch
                .columns()
                .iter()
                .map(|column| array_value_to_string(column, row).unwrap())
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

/// Keys and types: primary keys, the foreign keys of a table, those that reference it and those between two, and
/// the types JDBC and ODBC drivers map.
#[tokio::test]
async fn metadata_gives_keys_and_types() {
    use arrow_flight::sql::{
        CommandGetCrossReference, CommandGetExportedKeys, CommandGetImportedKeys, CommandGetPrimaryKeys,
        CommandGetXdbcTypeInfo, XdbcDataType,
    };
    let (_server, address) = start(config()).await;
    let mut client = logged_in(address).await;
    for sql in [
        "CREATE TABLE a (id INTEGER PRIMARY KEY, x INTEGER UNIQUE)",
        "CREATE TABLE b (k INTEGER, j INTEGER, PRIMARY KEY (k, j))",
        "CREATE TABLE c (id INTEGER PRIMARY KEY, ak INTEGER REFERENCES a(id), ax INTEGER REFERENCES a(x), \
         bk INTEGER, bj INTEGER, FOREIGN KEY (bk, bj) REFERENCES b(k, j))",
    ] {
        client.execute_update(sql.into(), None).await.unwrap();
    }
    let primary = |table: &str| CommandGetPrimaryKeys {
        catalog: None,
        db_schema: None,
        table: table.into(),
    };
    let info = client.get_primary_keys(primary("b")).await.unwrap();
    assert_eq!(
        info.clone().try_decode_schema().unwrap().field(5).name(),
        "key_sequence"
    );
    let batch = metadata_batch(&mut client, info).await;
    assert_eq!(
        lines(&batch),
        ["memory|main|b|k|b_k_j_pkey|1", "memory|main|b|j|b_k_j_pkey|2"]
    );
    let info = client.get_primary_keys(primary("missing")).await.unwrap();
    assert_eq!(metadata_batch(&mut client, info).await.num_rows(), 0);

    let info = client
        .get_imported_keys(CommandGetImportedKeys {
            catalog: Some("memory".into()),
            db_schema: Some("main".into()),
            table: "c".into(),
        })
        .await
        .unwrap();
    let batch = metadata_batch(&mut client, info).await;
    assert_eq!(
        lines(&batch),
        [
            "memory|main|a|id|memory|main|c|ak|1|c_ak_id_fkey|a_id_pkey|3|3",
            "memory|main|a|x|memory|main|c|ax|1|c_ax_x_fkey|a_x_key|3|3",
            "memory|main|b|k|memory|main|c|bk|1|c_bk_bj_k_j_fkey|b_k_j_pkey|3|3",
            "memory|main|b|j|memory|main|c|bj|2|c_bk_bj_k_j_fkey|b_k_j_pkey|3|3",
        ]
    );
    let info = client
        .get_exported_keys(CommandGetExportedKeys {
            catalog: None,
            db_schema: None,
            table: "a".into(),
        })
        .await
        .unwrap();
    assert_eq!(metadata_batch(&mut client, info).await.num_rows(), 2);
    let info = client
        .get_cross_reference(CommandGetCrossReference {
            pk_catalog: None,
            pk_db_schema: None,
            pk_table: "b".into(),
            fk_catalog: None,
            fk_db_schema: Some("main".into()),
            fk_table: "c".into(),
        })
        .await
        .unwrap();
    let batch = metadata_batch(&mut client, info).await;
    assert_eq!(batch.num_rows(), 2);
    assert_eq!(batch.schema().field(12).name(), "delete_rule");

    let info = client
        .get_xdbc_type_info(CommandGetXdbcTypeInfo { data_type: None })
        .await
        .unwrap();
    let types = metadata_batch(&mut client, info).await;
    let names = column::<StringArray>(&types, 0);
    assert!(names.iter().any(|name| name == Some("DECIMAL")));
    assert!(names.iter().any(|name| name == Some("TIMESTAMP WITH TIME ZONE")));
    let info = client
        .get_xdbc_type_info(CommandGetXdbcTypeInfo {
            data_type: Some(XdbcDataType::XdbcVarchar as i32),
        })
        .await
        .unwrap();
    let varchar = metadata_batch(&mut client, info).await;
    assert_eq!(varchar.num_rows(), 1);
    assert_eq!(column::<StringArray>(&varchar, 0).value(0), "VARCHAR");
}

/// Parameters are read as ingest reads Arrow: times, intervals, dates in milliseconds, lists, structs and typed
/// NULLs bind as well as numbers and text.
#[tokio::test]
async fn prepared_statements_bind_every_arrow_type_ingest_reads() {
    use pintaildb::arrow::array::{
        ArrayRef, Date64Array, Int32Array, IntervalMonthDayNanoArray, ListArray, StructArray, Time64MicrosecondArray,
    };
    use pintaildb::arrow::datatypes::{Field, Int32Type, IntervalMonthDayNano, Schema};
    let (_server, address) = start(config()).await;
    let mut client = logged_in(address).await;
    client
        .execute_update(
            "CREATE TABLE q (t TIME, iv INTERVAL, d DATE, l INTEGER[], s STRUCT(a INTEGER, b VARCHAR))".into(),
            None,
        )
        .await
        .unwrap();
    let mut insert = client
        .prepare("INSERT INTO q VALUES ($1, $2, $3, $4, $5)".into(), None)
        .await
        .unwrap();
    let point = StructArray::from(vec![
        (
            Arc::new(Field::new("a", DataType::Int32, true)),
            Arc::new(Int32Array::from(vec![Some(1), None])) as ArrayRef,
        ),
        (
            Arc::new(Field::new("b", DataType::Utf8, true)),
            Arc::new(StringArray::from(vec![Some("x"), Some("y")])) as ArrayRef,
        ),
    ]);
    let columns: Vec<ArrayRef> = vec![
        Arc::new(Time64MicrosecondArray::from(vec![Some(3_600_000_001), None])),
        Arc::new(IntervalMonthDayNanoArray::from(vec![
            IntervalMonthDayNano::new(1, 2, 3_000),
            IntervalMonthDayNano::new(0, 0, 0),
        ])),
        Arc::new(Date64Array::from(vec![86_400_000 * 3, 0])),
        Arc::new(ListArray::from_iter_primitive::<Int32Type, _, _>(vec![
            Some(vec![Some(1), Some(2)]),
            Some(vec![]),
        ])),
        Arc::new(point),
    ];
    let fields: Vec<Field> = columns
        .iter()
        .enumerate()
        .map(|(i, column)| Field::new((i + 1).to_string(), column.data_type().clone(), true))
        .collect();
    let values = RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap();
    insert.set_parameters(values).unwrap();
    assert_eq!(insert.execute_update().await.unwrap(), 2);
    assert_eq!(
        scalar(
            &mut client,
            "SELECT string_agg(coalesce(t::VARCHAR, '-') || ' ' || iv::VARCHAR || ' ' || d::VARCHAR || ' ' || l::VARCHAR || ' ' \
             || s::VARCHAR, '; ' \
             ORDER BY d) FROM q"
        )
        .await
        .unwrap(),
        "- 00:00:00 1970-01-01 [] {'a': NULL, 'b': y}; 01:00:00.000001 1 month 2 days 00:00:00.000003 1970-01-04 [1, 2] \
         {'a': 1, 'b': x}"
    );

    // a list parameter of a query
    let mut select = client
        .prepare("SELECT count(*) FROM q WHERE l = $1".into(), None)
        .await
        .unwrap();
    let list = ListArray::from_iter_primitive::<Int32Type, _, _>(vec![Some(vec![Some(1), Some(2)])]);
    let bound = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new("1", list.data_type().clone(), true)])),
        vec![Arc::new(list)],
    )
    .unwrap();
    select.set_parameters(bound).unwrap();
    let info = select.execute().await.unwrap();
    let batch = metadata_batch(&mut client, info).await;
    assert_eq!(column::<Int64Array>(&batch, 0).value(0), 1);
}

/// What a JDBC driver's `DatabaseMetaData` reads of the SQL: keywords and functions from the engine, how names and
/// NULLs behave, the limits the server sets.
#[tokio::test]
async fn sql_info_describes_the_sql() {
    use arrow_flight::sql::{SqlInfo, SqlNullOrdering};
    use pintaildb::arrow::array::{BooleanArray, Int32Array, ListArray, UInt32Array, UnionArray};
    let mut config = config();
    config.limits.max_connections = 7;
    let (_server, address) = start(config).await;
    let mut client = logged_in(address).await;
    let asked = [
        SqlInfo::SqlKeywords,
        SqlInfo::SqlNumericFunctions,
        SqlInfo::SqlNullOrdering,
        SqlInfo::SqlSearchStringEscape,
        SqlInfo::SqlMaxConnections,
        SqlInfo::SqlSupportsColumnAliasing,
    ];
    let info = client.get_sql_info(asked.to_vec()).await.unwrap();
    let ticket = info.endpoint[0].ticket.clone().unwrap();
    let batches: Vec<RecordBatch> = client.do_get(ticket).await.unwrap().try_collect().await.unwrap();
    let batch = &batches[0];
    assert_eq!(batch.num_rows(), asked.len());
    let names = batch.column(0).as_any().downcast_ref::<UInt32Array>().unwrap();
    let values = batch.column(1).as_any().downcast_ref::<UnionArray>().unwrap();
    // each answer, by the SqlInfo it answers
    let answer = |info: SqlInfo| -> Arc<dyn Array> {
        let row = (0..batch.num_rows())
            .find(|&row| names.value(row) == info as u32)
            .unwrap();
        values.value(row)
    };
    let list = |info: SqlInfo| -> Vec<String> {
        let items = answer(info).as_any().downcast_ref::<ListArray>().unwrap().value(0);
        let items = items.as_any().downcast_ref::<StringArray>().unwrap();
        items.iter().map(|item| item.unwrap().to_string()).collect()
    };
    let text = |info: SqlInfo| {
        answer(info)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap()
            .value(0)
            .to_string()
    };

    let keywords = list(SqlInfo::SqlKeywords);
    assert!(keywords.contains(&"SELECT".to_string()) && keywords.contains(&"PIVOT".to_string()));
    let numeric = list(SqlInfo::SqlNumericFunctions);
    assert!(
        numeric.contains(&"ABS".to_string()) && numeric.contains(&"ATAN2".to_string()),
        "{numeric:?}"
    );
    let ordering = answer(SqlInfo::SqlNullOrdering);
    assert_eq!(
        ordering.as_any().downcast_ref::<Int32Array>().unwrap().value(0),
        SqlNullOrdering::SqlNullsSortedAtEnd as i32
    );
    assert_eq!(text(SqlInfo::SqlSearchStringEscape), "\\");
    let connections = answer(SqlInfo::SqlMaxConnections);
    assert_eq!(connections.as_any().downcast_ref::<Int64Array>().unwrap().value(0), 7);
    let aliasing = answer(SqlInfo::SqlSupportsColumnAliasing);
    assert!(aliasing.as_any().downcast_ref::<BooleanArray>().unwrap().value(0));
}

/// `GetSchema` gives a query's schema without running it, and `PollFlightInfo` the query's `FlightInfo`, complete:
/// the calls ADBC's `ExecuteSchema` and incremental execution make.
#[tokio::test]
async fn get_schema_and_poll_flight_info_answer_for_a_query() {
    use arrow_flight::sql::{CommandStatementQuery, ProstMessageExt};
    use arrow_flight::{FlightDescriptor, IpcMessage};
    use pintaildb::arrow::datatypes::Schema;
    use prost::Message;
    let (_server, address) = start(config()).await;
    let mut client = logged_in(address).await;
    client
        .execute_update("CREATE TABLE t (id INTEGER, name VARCHAR)".into(), None)
        .await
        .unwrap();
    let bearer = format!("Bearer {}", client.token().unwrap());
    let descriptor = |sql: &str| {
        let command = CommandStatementQuery {
            query: sql.into(),
            transaction_id: None,
        };
        let mut request = tonic::Request::new(FlightDescriptor::new_cmd(command.as_any().encode_to_vec()));
        request.metadata_mut().insert("authorization", bearer.parse().unwrap());
        request
    };

    // a query that would fail if it ran: the schema comes from preparing it alone
    let sql = "SELECT id, name, error('ran') AS e FROM t";
    let result = client
        .inner_mut()
        .get_schema(descriptor(sql))
        .await
        .unwrap()
        .into_inner();
    let schema = Schema::try_from(IpcMessage(result.schema)).unwrap();
    let names: Vec<&str> = schema.fields().iter().map(|field| field.name().as_str()).collect();
    assert_eq!(names, ["id", "name", "e"]);
    assert_eq!(schema.field(0).data_type(), &DataType::Int32);

    let poll = client
        .inner_mut()
        .poll_flight_info(descriptor("SELECT 42 AS answer"))
        .await
        .unwrap()
        .into_inner();
    assert!(poll.flight_descriptor.is_none(), "complete at once");
    assert_eq!(poll.progress, Some(1.0));
    let info = poll.info.unwrap();
    assert_eq!(info.clone().try_decode_schema().unwrap().field(0).name(), "answer");
    let ticket = info.endpoint[0].ticket.clone().unwrap();
    let batches: Vec<RecordBatch> = client.do_get(ticket).await.unwrap().try_collect().await.unwrap();
    assert_eq!(
        column::<pintaildb::arrow::array::Int32Array>(&batches[0], 0).value(0),
        42
    );

    // the session's token is still needed
    let mut anonymous = tonic::Request::new(FlightDescriptor::new_cmd(
        CommandStatementQuery {
            query: "SELECT 1".into(),
            transaction_id: None,
        }
        .as_any()
        .encode_to_vec(),
    ));
    anonymous
        .metadata_mut()
        .insert("authorization", "Bearer nobody".parse().unwrap());
    let error = client.inner_mut().get_schema(anonymous).await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::Unauthenticated, "{error}");
}

/// Flight's session actions, with their messages written out here as `Flight.proto` has them (apart from the
/// server's own), so the test checks the wire form too.
mod session_messages {
    use std::collections::HashMap;

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Value {
        #[prost(oneof = "Kind", tags = "1, 2")]
        pub kind: Option<Kind>,
    }
    #[derive(Clone, PartialEq, prost::Oneof)]
    pub enum Kind {
        #[prost(string, tag = "1")]
        Text(String),
        #[prost(bool, tag = "2")]
        Bool(bool),
    }
    /// `SetSessionOptionsRequest` and `GetSessionOptionsResult`
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Options {
        #[prost(map = "string, message", tag = "1")]
        pub options: HashMap<String, Value>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Error {
        #[prost(int32, tag = "1")]
        pub value: i32,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct SetResult {
        #[prost(map = "string, message", tag = "1")]
        pub errors: HashMap<String, Error>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct CloseResult {
        #[prost(int32, tag = "1")]
        pub status: i32,
    }
}

/// ADBC's current catalog and schema are the session's options, and `CloseSession` ends the session at once.
#[tokio::test]
async fn session_options_set_the_schema_and_close_session_ends_it() {
    use arrow_flight::Action;
    use prost::Message;
    use session_messages::{CloseResult, Kind, Options, SetResult, Value};
    use std::collections::HashMap;
    let (_server, address) = start(config()).await;
    let mut client = logged_in(address).await;
    client
        .execute_update("CREATE SCHEMA staging".into(), None)
        .await
        .unwrap();
    client
        .execute_update("CREATE TABLE staging.raw AS SELECT 7 AS n".into(), None)
        .await
        .unwrap();
    async fn act(client: &mut FlightSqlServiceClient<Channel>, kind: &str, body: Vec<u8>) -> Vec<u8> {
        let action = Action {
            r#type: kind.into(),
            body: body.into(),
        };
        let results: Vec<arrow_flight::Result> = client.do_action(action).await.unwrap().try_collect().await.unwrap();
        results[0].body.to_vec()
    }
    let text = |value: &str| Value {
        kind: Some(Kind::Text(value.into())),
    };
    let current = |bytes: Vec<u8>| -> HashMap<String, String> {
        Options::decode(&*bytes)
            .unwrap()
            .options
            .into_iter()
            .map(|(name, value)| match value.kind {
                Some(Kind::Text(text)) => (name, text),
                other => panic!("{name}: {other:?}"),
            })
            .collect()
    };

    let options = current(act(&mut client, "GetSessionOptions", Vec::new()).await);
    assert_eq!(options["catalog"], "memory");
    assert_eq!(options["schema"], "main");

    let set = Options {
        options: HashMap::from([("schema".to_string(), text("staging"))]),
    };
    let result = SetResult::decode(&*act(&mut client, "SetSessionOptions", set.encode_to_vec()).await).unwrap();
    assert!(result.errors.is_empty(), "{result:?}");
    assert_eq!(
        current(act(&mut client, "GetSessionOptions", Vec::new()).await)["schema"],
        "staging"
    );
    // a table of the schema, unqualified
    let (_, batches) = query(&mut client, "SELECT n FROM raw").await.unwrap();
    assert_eq!(
        column::<pintaildb::arrow::array::Int32Array>(&batches[0], 0).value(0),
        7
    );

    // a schema there isn't, a value that is no string, an option there isn't: each named, with why
    let set = Options {
        options: HashMap::from([
            ("schema".to_string(), text("nowhere")),
            (
                "catalog".to_string(),
                Value {
                    kind: Some(Kind::Bool(true)),
                },
            ),
            ("timezone".to_string(), text("UTC")),
        ]),
    };
    let result = SetResult::decode(&*act(&mut client, "SetSessionOptions", set.encode_to_vec()).await).unwrap();
    let why = |name: &str| result.errors[name].value;
    // INVALID_VALUE 2, INVALID_NAME 1
    assert_eq!((why("schema"), why("catalog"), why("timezone")), (2, 2, 1));
    assert_eq!(
        current(act(&mut client, "GetSessionOptions", Vec::new()).await)["schema"],
        "staging"
    );

    // CLOSED 1; the token then opens nothing
    let closed = CloseResult::decode(&*act(&mut client, "CloseSession", Vec::new()).await).unwrap();
    assert_eq!(closed.status, 1);
    let error = client.execute("SELECT 1".into(), None).await.unwrap_err();
    assert!(error.to_string().contains("no such session"), "{error}");
}

/// A client that sends a batch as one message, as Arrow C++'s Flight client does, may send one past gRPC's usual 4 MiB:
/// the server takes messages up to `[flight] max_message_mb`, and refuses a bigger one.
#[tokio::test]
async fn ingest_takes_a_batch_sent_as_one_large_message() {
    use arrow_flight::FlightDescriptor;
    use arrow_flight::encode::FlightDataEncoderBuilder;
    use arrow_flight::sql::{
        CommandStatementIngest, ProstMessageExt, TableDefinitionOptions, TableExistsOption, TableNotExistOption,
    };
    use pintaildb::arrow::datatypes::{Field, Schema};
    use prost::Message;
    let mut config = config();
    config.flight.as_mut().unwrap().max_message_mb = 32;
    let (_server, address) = start(config).await;
    let mut client = logged_in(address).await;
    let bearer = format!("Bearer {}", client.token().unwrap());
    // one batch of `rows` BIGINTs, sent unsplit
    let put = |rows: i64| {
        let schema = Arc::new(Schema::new(vec![Field::new("n", DataType::Int64, false)]));
        let batch = RecordBatch::try_new(schema, vec![Arc::new(Int64Array::from_iter_values(0..rows))]).unwrap();
        let command = CommandStatementIngest {
            table_definition_options: Some(TableDefinitionOptions {
                if_not_exist: TableNotExistOption::Create as i32,
                if_exists: TableExistsOption::Append as i32,
            }),
            table: "big".into(),
            ..Default::default()
        };
        let stream = FlightDataEncoderBuilder::new()
            .with_max_flight_data_size(usize::MAX)
            .with_flight_descriptor(Some(FlightDescriptor::new_cmd(command.as_any().encode_to_vec())))
            .build(futures::stream::iter([Ok(batch)]))
            .map(|data| data.unwrap());
        let mut request = tonic::Request::new(stream);
        request.metadata_mut().insert("authorization", bearer.parse().unwrap());
        request
    };
    use futures::StreamExt;
    // 12 MB of values in one message
    let results: Vec<arrow_flight::PutResult> = client
        .inner_mut()
        .do_put(put(1_500_000))
        .await
        .unwrap()
        .into_inner()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(results.len(), 1);
    let (_, batches) = query(&mut client, "SELECT count(*) AS c FROM big").await.unwrap();
    assert_eq!(column::<Int64Array>(&batches[0], 0).value(0), 1_500_000);

    // 40 MB, past the 32 MiB set
    let refused = client.inner_mut().do_put(put(5_000_000)).await;
    let error = match refused {
        Err(error) => error,
        Ok(response) => response.into_inner().try_collect::<Vec<_>>().await.unwrap_err(),
    };
    assert!(error.message().contains("too large"), "{error}");
}

/// A client that gives up on a call (its deadline passes) stops the statement the call runs, so the session's
/// connection is free for its next statement; a query that stops being read already did. (Should this regress, the
/// test hangs rather than fails: the count that is not interrupted keeps its runtime from shutting down.)
#[tokio::test]
async fn an_update_whose_client_gives_up_is_interrupted() {
    let (_server, address) = start(config()).await;
    let mut client = logged_in(address).await;
    let token = client.token().unwrap().clone();
    // the same session, over a channel whose calls give up after half a second
    let hasty = Endpoint::from_shared(format!("http://{address}"))
        .unwrap()
        .timeout(Duration::from_millis(500))
        .connect()
        .await
        .unwrap();
    let mut hasty = FlightSqlServiceClient::new(hasty);
    hasty.set_token(token);
    let error = hasty
        .execute_update(
            "CREATE TABLE slow AS SELECT count(*) AS c FROM range(1000000000000)".into(),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        error.to_string().to_lowercase().contains("timeout") || error.to_string().contains("deadline"),
        "{error}"
    );
    // without the interrupt, this waits for the count, which does not end
    let next = tokio::time::timeout(Duration::from_secs(20), query(&mut client, "SELECT 7 AS x")).await;
    let (_, batches) = next.expect("the session's connection is still busy").unwrap();
    assert_eq!(
        column::<pintaildb::arrow::array::Int32Array>(&batches[0], 0).value(0),
        7
    );
    // the interrupted statement left nothing, and the interrupt did not stop the statement after it
    let error = query(&mut client, "SELECT * FROM slow").await.unwrap_err();
    assert!(error.contains("slow"), "{error}");
}

/// A statement that returns no query rows (DDL, an update) runs when its `FlightInfo` is asked for, as ADBC's
/// `execute` expects: it reads the ticket later, or never. Its result is given once, by its ticket's `DoGet`.
#[tokio::test]
async fn statements_without_query_rows_run_at_get_flight_info() {
    use pintaildb::arrow::array::Int32Array;
    use pintaildb::arrow::datatypes::{Field, Schema};
    let (_server, address) = start(config()).await;
    let mut client = logged_in(address).await;
    // neither ticket is read
    client.execute("CREATE SCHEMA staging".into(), None).await.unwrap();
    client
        .execute("CREATE TABLE staging.raw (n INTEGER)".into(), None)
        .await
        .unwrap();
    let info = client
        .execute("INSERT INTO staging.raw VALUES (1), (2), (3)".into(), None)
        .await
        .unwrap();
    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM staging.raw").await.unwrap(),
        "3"
    );
    // the insert's ticket gives its count, once
    let ticket = info.endpoint[0].ticket.clone().unwrap();
    let batches: Vec<RecordBatch> = client
        .do_get(ticket.clone())
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(batches.iter().map(RecordBatch::num_rows).sum::<usize>(), 1);
    let error = match client.do_get(ticket).await {
        Ok(stream) => stream.try_collect::<Vec<_>>().await.unwrap_err().to_string(),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("read already"), "{error}");

    // a prepared statement with one row of parameters runs with its FlightInfo too
    let mut insert = client
        .prepare("INSERT INTO staging.raw VALUES ($1)".into(), None)
        .await
        .unwrap();
    let values = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new("1", DataType::Int32, true)])),
        vec![Arc::new(Int32Array::from(vec![40]))],
    )
    .unwrap();
    insert.set_parameters(values).unwrap();
    insert.execute().await.unwrap();
    assert_eq!(
        scalar(&mut client, "SELECT sum(n) FROM staging.raw").await.unwrap(),
        "46"
    );

    // a query still runs only when its ticket is read: one never read leaves the session free
    client
        .execute("SELECT count(*) FROM range(1000000000000)".into(), None)
        .await
        .unwrap();
    assert_eq!(scalar(&mut client, "SELECT 7").await.unwrap(), "7");
}

/// With `[flight] compression`, a query's batches come with their buffers compressed by that codec, and read back the
/// same; a batch a client sends compressed is read too, whatever the setting.
#[tokio::test]
async fn results_are_compressed_as_set_and_compressed_batches_are_read() {
    use arrow_flight::encode::FlightDataEncoderBuilder;
    use arrow_flight::sql::{
        CommandStatementIngest, ProstMessageExt, TableDefinitionOptions, TableExistsOption, TableNotExistOption,
    };
    use arrow_flight::{FlightData, FlightDescriptor};
    use arrow_ipc::{CompressionType, root_as_message};
    use futures::StreamExt;
    use pintaildb::arrow::datatypes::{Field, Schema};
    use pintaildb_server::config::Compression;
    use prost::Message;

    // the codec of each record batch message of a result, and the bytes of their bodies
    async fn fetch(compression: Compression) -> (Vec<Option<CompressionType>>, usize, i64) {
        let mut config = config();
        config.flight.as_mut().unwrap().compression = compression;
        let (_server, address) = start(config).await;
        let mut client = logged_in(address).await;
        let sql = "SELECT i % 100 AS small, 'text ' || (i % 7) AS label FROM range(200000) t(i)";
        let info = client.execute(sql.into(), None).await.unwrap();
        let ticket = info.endpoint[0].ticket.clone().unwrap();
        let mut request = tonic::Request::new(ticket.clone());
        let bearer = format!("Bearer {}", client.token().unwrap());
        request.metadata_mut().insert("authorization", bearer.parse().unwrap());
        let messages: Vec<FlightData> = client
            .inner_mut()
            .do_get(request)
            .await
            .unwrap()
            .into_inner()
            .try_collect()
            .await
            .unwrap();
        let mut codecs = Vec::new();
        let mut bytes = 0;
        for data in &messages {
            let message = root_as_message(&data.data_header).unwrap();
            if let Some(batch) = message.header_as_record_batch() {
                codecs.push(batch.compression().map(|compression| compression.codec()));
                bytes += data.data_body.len();
            }
        }
        // and the rows read back
        let batches: Vec<RecordBatch> = client.do_get(ticket).await.unwrap().try_collect().await.unwrap();
        let sum: i64 = batches
            .iter()
            .map(|batch| {
                pintaildb::arrow::compute::sum(batch.column(0).as_any().downcast_ref::<Int64Array>().unwrap())
                    .unwrap_or(0)
            })
            .sum();
        (codecs, bytes, sum)
    }

    let (plain, plain_bytes, plain_sum) = fetch(Compression::None).await;
    assert!(!plain.is_empty() && plain.iter().all(Option::is_none), "{plain:?}");
    for (compression, codec) in [
        (Compression::Lz4, CompressionType::LZ4_FRAME),
        (Compression::Zstd, CompressionType::ZSTD),
    ] {
        let (codecs, bytes, sum) = fetch(compression).await;
        assert!(codecs.iter().all(|c| *c == Some(codec)), "{compression:?}: {codecs:?}");
        assert!(bytes * 3 < plain_bytes, "{compression:?}: {bytes} of {plain_bytes}");
        assert_eq!(sum, plain_sum);
    }

    // a client that sends its batch compressed, to a server that compresses nothing
    let (_server, address) = start(config()).await;
    let mut client = logged_in(address).await;
    let schema = Arc::new(Schema::new(vec![Field::new("n", DataType::Int64, false)]));
    let batch = RecordBatch::try_new(schema, vec![Arc::new(Int64Array::from_iter_values(0..10_000))]).unwrap();
    let command = CommandStatementIngest {
        table_definition_options: Some(TableDefinitionOptions {
            if_not_exist: TableNotExistOption::Create as i32,
            if_exists: TableExistsOption::Append as i32,
        }),
        table: "sent".into(),
        ..Default::default()
    };
    let options = arrow_ipc::writer::IpcWriteOptions::default()
        .try_with_compression(Some(CompressionType::ZSTD))
        .unwrap();
    let stream = FlightDataEncoderBuilder::new()
        .with_options(options)
        .with_flight_descriptor(Some(FlightDescriptor::new_cmd(command.as_any().encode_to_vec())))
        .build(futures::stream::iter([Ok(batch)]))
        .map(|data| data.unwrap());
    let mut request = tonic::Request::new(stream);
    let bearer = format!("Bearer {}", client.token().unwrap());
    request.metadata_mut().insert("authorization", bearer.parse().unwrap());
    let _: Vec<arrow_flight::PutResult> = client
        .inner_mut()
        .do_put(request)
        .await
        .unwrap()
        .into_inner()
        .try_collect()
        .await
        .unwrap();
    let (_, batches) = query(&mut client, "SELECT sum(n) AS s FROM sent").await.unwrap();
    let sum = batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<Decimal128Array>()
        .unwrap()
        .value(0);
    assert_eq!(sum, (0..10_000i128).sum::<i128>());
}

/// Phase 2's check, as phase 1's is TPC-H over psql: TPC-H Q1–Q22 over Flight SQL give, from several sessions at once,
/// the Arrow batches the engine gives in-process for the same data (`CALL dbgen` is deterministic).
#[tokio::test(flavor = "multi_thread")]
async fn tpch_over_flight_matches_the_engine() {
    use pintaildb::arrow::compute::concat_batches;
    const CLIENTS: usize = 8;
    let (_server, address) = start(config()).await;
    let mut client = logged_in(address).await;
    client
        .execute_update("CALL dbgen(sf = 0.01)".into(), None)
        .await
        .unwrap();

    // the engine's answers, in-process
    let database = pintaildb::Database::open_in_memory().unwrap();
    let mut local = database.connect().unwrap();
    local.query("CALL dbgen(sf = 0.01)").unwrap();
    let queries: Vec<String> = {
        let result = local
            .query("SELECT query FROM tpch_queries() ORDER BY query_nr")
            .unwrap();
        (0..result.row_count())
            .map(|row| result.value(0, row).try_to_string().unwrap())
            .collect()
    };
    assert_eq!(queries.len(), 22);
    let expected: Vec<RecordBatch> = queries
        .iter()
        .map(|sql| {
            let batches = local.query_arrow(sql, 2048).unwrap();
            concat_batches(&batches[0].schema(), &batches).unwrap()
        })
        .collect();
    let expected = Arc::new(expected);
    let queries = Arc::new(queries);

    // every client runs every query, each starting at another one
    let mut runs = Vec::new();
    for first in 0..CLIENTS {
        let (queries, expected) = (queries.clone(), expected.clone());
        // a session (and connection) of its own
        let mut client = logged_in(address).await;
        runs.push(tokio::spawn(async move {
            for step in 0..queries.len() {
                let number = (first * 3 + step) % queries.len();
                let (schema, batches) = query(&mut client, &queries[number]).await.unwrap();
                let got = concat_batches(&Arc::new(schema), &batches).unwrap();
                let want = &expected[number];
                assert_eq!(got.schema(), want.schema(), "Q{} schema", number + 1);
                assert_eq!(&got, want, "Q{} from client {first}", number + 1);
            }
        }));
    }
    for run in runs {
        run.await.unwrap();
    }
}

/// With `[audit]`, Flight SQL logins (failed ones too), statements with their text and `CloseSession` are written to
/// the audit file, as Postgres ones are.
#[tokio::test]
async fn the_audit_log_has_flight_logins_statements_and_sessions() {
    use pintaildb_server::config::{Audit, AuditStatements};
    let path = std::env::temp_dir().join(format!("pintail-flight-audit-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut config = config();
    config.audit = Some(Audit {
        path: path.clone(),
        statements: AuditStatements::All,
    });
    let (_server, address) = start(config).await;
    assert!(client(address).await.handshake("bob", "wrong").await.is_err());
    let mut client = logged_in(address).await;
    client
        .execute_update("CREATE TABLE audited AS SELECT 1 AS n".into(), None)
        .await
        .unwrap();
    assert_eq!(scalar(&mut client, "SELECT sum(n) FROM audited").await.unwrap(), "1");
    let action = arrow_flight::Action {
        r#type: "CloseSession".into(),
        body: Default::default(),
    };
    let _: Vec<_> = client.do_action(action).await.unwrap().try_collect().await.unwrap();

    let text = std::fs::read_to_string(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    let lines: Vec<serde_json::Value> = text.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    let summary: Vec<String> = lines
        .iter()
        .map(|line| {
            let what = line["sql"].as_str().or(line["outcome"].as_str()).unwrap_or("");
            format!("{} {} {} {what}", line["event"], line["protocol"], line["user"])
        })
        .collect();
    assert_eq!(
        summary,
        [
            r#""login" "flight" "bob" failed"#,
            r#""login" "flight" "alice" ok"#,
            r#""statement" "flight" "alice" CREATE TABLE audited AS SELECT 1 AS n"#,
            r#""statement" "flight" "alice" SELECT sum(n) FROM audited"#,
            r#""session closed" "flight" "alice" "#,
        ]
    );
    assert_eq!(lines[1]["database"], "sales");
    assert_eq!(lines[3]["rows"], 1);
    assert_eq!(lines[4]["statements"], 2);
    assert_eq!(lines[4]["ended"], "client");
}

/// A Flight session closed for being idle, or by shutdown, says so in its audit line.
#[tokio::test]
async fn flight_audit_lines_say_why_a_session_ended() {
    use pintaildb_server::config::{Audit, AuditStatements};
    let path = std::env::temp_dir().join(format!("pintail-flight-ended-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut config = config();
    config.flight.as_mut().unwrap().session_idle_secs = 1;
    config.audit = Some(Audit {
        path: path.clone(),
        statements: AuditStatements::None,
    });
    let (server, address) = start(config).await;
    let mut idle = logged_in(address).await;
    assert!(query(&mut idle, "SELECT 1").await.is_ok());
    tokio::time::sleep(Duration::from_millis(1300)).await;
    // the next call closes the sessions idle too long
    let mut stays = logged_in(address).await;
    assert!(query(&mut stays, "SELECT 1").await.is_ok());
    server.shutdown(Duration::from_millis(100)).await;

    let text = std::fs::read_to_string(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    let ended: Vec<String> = text
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|line| line["event"] == "session closed")
        .map(|line| line["ended"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ended, ["idle", "shutdown"]);
}

/// A database's `[tenants]` `max_connections` refuses a Flight SQL login past it; other databases still take one, and
/// a session closed gives its place back.
#[tokio::test]
async fn a_tenants_session_quota_holds_for_flight_logins() {
    use arrow_flight::Action;
    let mut config = config();
    config.tenants.insert(
        "sales".into(),
        pintaildb_server::config::Tenant {
            max_connections: Some(1),
            ..Default::default()
        },
    );
    let (_server, address) = start(config).await;
    let mut first = logged_in(address).await;
    let error = client(address).await.handshake("alice", PASSWORD).await.unwrap_err();
    assert!(error.to_string().contains("tenants.sales.max_connections"), "{error}");
    let mut bob = client(address).await;
    bob.set_header("database", "hr");
    bob.handshake("bob", PASSWORD).await.unwrap();
    assert_eq!(scalar(&mut bob, "SELECT 1").await.unwrap(), "1");

    let close = Action {
        r#type: "CloseSession".into(),
        body: Default::default(),
    };
    let _: Vec<_> = first.do_action(close).await.unwrap().try_collect().await.unwrap();
    logged_in(address).await;
}

/// An ES256 key of a test identity provider, its JWKS document, and JWTs it signs.
struct Provider {
    key: ring::signature::EcdsaKeyPair,
    kid: &'static str,
}

impl Provider {
    fn new(kid: &'static str) -> (Self, String) {
        use base64::Engine;
        use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
        let random = ring::rand::SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &random).unwrap();
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &random).unwrap();
        let point = key.public_key().as_ref().to_vec();
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let jwks = serde_json::json!({"keys": [{"kty": "EC", "crv": "P-256", "kid": kid,
            "x": b64.encode(&point[1..33]), "y": b64.encode(&point[33..65])}]});
        (Provider { key, kid }, jwks.to_string())
    }

    /// A token for `email`, valid for `seconds` more.
    fn token(&self, email: &str, seconds: i64) -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let claims = serde_json::json!({"iss": "https://id.example", "aud": "pintaildb", "exp": now + seconds,
                                        "email": email});
        self.sign(&claims)
    }

    /// A token for `email`, valid for 300 s more, with the claims of `more` too.
    fn token_with(&self, email: &str, more: serde_json::Value) -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut claims =
            serde_json::json!({"iss": "https://id.example", "aud": "pintaildb", "exp": now + 300, "email": email});
        for (name, value) in more.as_object().unwrap() {
            claims[name] = value.clone();
        }
        self.sign(&claims)
    }

    /// `claims` as a JWT signed by the provider's key.
    fn sign(&self, claims: &serde_json::Value) -> String {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let header = serde_json::json!({"alg": "ES256", "kid": self.kid});
        let message = format!("{}.{}", b64.encode(header.to_string()), b64.encode(claims.to_string()));
        let signature = self
            .key
            .sign(&ring::rand::SystemRandom::new(), message.as_bytes())
            .unwrap();
        format!("{message}.{}", b64.encode(signature.as_ref()))
    }
}

/// With `[oidc]`, a client logs in with a JWT: in the handshake, or by sending it as the bearer token of every call
/// (as ADBC's and JDBC's token options do), whose first call opens its session. The token's claim names one of
/// `[[users]]`, who may have no password. A session of a JWT ends when the token expires.
#[tokio::test]
async fn jwts_of_the_identity_provider_log_users_in() {
    let (provider, jwks) = Provider::new("k1");
    let jwks_path = std::env::temp_dir().join(format!("pintail-flight-jwks-{}.json", std::process::id()));
    std::fs::write(&jwks_path, jwks).unwrap();
    let mut config = config();
    config.oidc = Some(pintaildb_server::config::Oidc {
        issuer: "https://id.example".into(),
        audience: "pintaildb".into(),
        jwks_path: Some(jwks_path.clone()),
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
    config.check().unwrap();
    let (_server, address) = start(config).await;

    // the handshake takes a JWT in place of Basic credentials, and gives a session token
    let channel = Endpoint::from_shared(format!("http://{address}"))
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut raw = arrow_flight::flight_service_client::FlightServiceClient::new(channel.clone());
    let mut request = tonic::Request::new(futures::stream::iter([arrow_flight::HandshakeRequest::default()]));
    let bearer = format!("Bearer {}", provider.token("carol@example.com", 300));
    request.metadata_mut().insert("authorization", bearer.parse().unwrap());
    let response = raw.handshake(request).await.unwrap();
    let session = response
        .metadata()
        .get("authorization")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let mut carol = FlightSqlServiceClient::new(channel);
    carol.set_token(session.strip_prefix("Bearer ").unwrap().to_string());
    assert_eq!(scalar(&mut carol, "SELECT 1").await.unwrap(), "1");

    // or every call sends the JWT, and the first opens the session
    let mut by_token = client(address).await;
    by_token.set_token(provider.token("carol@example.com", 300));
    assert_eq!(
        scalar(&mut by_token, "CREATE TABLE t AS SELECT 5 AS n").await.unwrap(),
        "1"
    );
    assert_eq!(
        scalar(&mut by_token, "SELECT n FROM t").await.unwrap(),
        "5",
        "the same session"
    );

    // refused: a token for a user the server doesn't know, an expired one, a forged one, a password for carol
    let refused = async |token: String| {
        let mut client = client(address).await;
        client.set_token(token);
        scalar(&mut client, "SELECT 1").await.unwrap_err()
    };
    assert!(
        refused(provider.token("mallory@example.com", 300))
            .await
            .contains("not one of the server's users")
    );
    assert!(
        refused(provider.token("carol@example.com", -120))
            .await
            .contains("expired")
    );
    let (other, _) = Provider::new("k1");
    assert!(
        refused(other.token("carol@example.com", 300))
            .await
            .contains("signature")
    );
    let error = client(address)
        .await
        .handshake("carol@example.com", "")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("wrong user name or password"), "{error}");
    // a password still logs alice in
    let mut alice = logged_in(address).await;
    assert_eq!(scalar(&mut alice, "SELECT 2").await.unwrap(), "2");

    // a session of a token that expires ends with it
    let mut brief = client(address).await;
    brief.set_token(provider.token("carol@example.com", 2));
    assert_eq!(scalar(&mut brief, "SELECT 3").await.unwrap(), "3");
    tokio::time::sleep(Duration::from_millis(3_100)).await;
    let error = scalar(&mut brief, "SELECT 4").await.unwrap_err();
    assert!(
        error.contains("no longer valid") && error.contains("expired"),
        "{error}"
    );
    std::fs::remove_file(jwks_path).unwrap();
}

/// An HTTPS server of a JWKS document, with the test certificate: what it serves can be changed, and it counts the
/// requests it answers.
async fn jwks_server(jwks: Arc<std::sync::Mutex<String>>, served: Arc<std::sync::atomic::AtomicUsize>) -> SocketAddr {
    use rustls_pki_types::pem::PemObject;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::rustls;
    let cert = rustls_pki_types::CertificateDer::pem_file_iter(fixture("server.crt"))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let key = rustls_pki_types::PrivateKeyDer::from_pem_file(fixture("server.key")).unwrap();
    #[allow(
        deprecated,
        reason = "ring is the provider the build has; rustls advises against it for lack of post-quantum keys"
    )]
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(cert, key)
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let (acceptor, jwks, served) = (acceptor.clone(), jwks.clone(), served.clone());
            tokio::spawn(async move {
                let Ok(mut stream) = acceptor.accept(socket).await else {
                    return;
                };
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buffer).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => request.extend_from_slice(&buffer[..n]),
                    }
                }
                assert!(
                    request.starts_with(b"GET /keys HTTP/1.1\r\n"),
                    "{}",
                    String::from_utf8_lossy(&request)
                );
                let body = jwks.lock().unwrap().clone();
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                served.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    address
}

/// With `[oidc] jwks_uri`, the server fetches the provider's keys over HTTPS when it starts serving, and again when
/// a token names a key id it lacks, so a rotated key logs users in without a restart, from its first token; the old
/// key then logs in nobody.
#[tokio::test]
async fn the_keys_of_jwks_uri_are_fetched_and_rotated() {
    let (old, old_jwks) = Provider::new("k1");
    let jwks = Arc::new(std::sync::Mutex::new(old_jwks));
    let served = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let provider_address = jwks_server(jwks.clone(), served.clone()).await;
    let mut config = config();
    config.oidc = Some(pintaildb_server::config::Oidc {
        issuer: "https://id.example".into(),
        audience: "pintaildb".into(),
        jwks_path: None,
        jwks_uri: Some(format!("https://localhost:{}/keys", provider_address.port())),
        jwks_ca_path: Some(fixture("ca.crt")),
        jwks_refresh_secs: 3_600,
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
    // the test retries logins until the keys are fetched: more failures than max_failed_logins allows
    config.limits.max_failed_logins = 0;
    config.check().unwrap();
    let (_server, address) = start(config).await;
    let login = async |provider: &Provider| {
        let mut client = client(address).await;
        client.set_token(provider.token("carol@example.com", 300));
        scalar(&mut client, "SELECT 1").await
    };
    let until_ok = async |provider: &Provider, seconds: u64| {
        let deadline = std::time::Instant::now() + Duration::from_secs(seconds);
        loop {
            match login(provider).await {
                Ok(one) => return one,
                Err(error) => assert!(std::time::Instant::now() < deadline, "{error}"),
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    assert_eq!(until_ok(&old, 10).await, "1");
    assert_eq!(
        served.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "fetched once, not per login"
    );

    // the provider rotates its key: the first token of the new key id makes the server fetch again, and waits for
    // that fetch (due 10 s after the last at most) instead of failing
    let (new, new_jwks) = Provider::new("k2");
    *jwks.lock().unwrap() = new_jwks;
    let started = std::time::Instant::now();
    assert_eq!(login(&new).await.unwrap(), "1");
    assert!(started.elapsed() < Duration::from_secs(12), "{:?}", started.elapsed());
    assert_eq!(served.load(std::sync::atomic::Ordering::Relaxed), 2);
    assert!(
        login(&old).await.unwrap_err().contains("signature"),
        "the old key is gone"
    );
}

/// Over Flight too, a database past `max_database_size` refuses what would grow it.
#[tokio::test]
async fn a_database_at_its_storage_quota_refuses_flight_updates() {
    let dir = std::env::temp_dir().join(format!("pintail-flight-quota-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut config = config();
    config.data_dir = Some(dir.clone());
    config.tenants.insert(
        "sales".into(),
        pintaildb_server::config::Tenant {
            max_database_size: Some("1500KB".into()),
            ..Default::default()
        },
    );
    let (_server, address) = start(config).await;
    let mut client = logged_in(address).await;
    client
        .execute_update(
            "CREATE TABLE t AS SELECT md5(i::VARCHAR) AS s FROM range(200000) r(i)".into(),
            None,
        )
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let refused = loop {
        match client.execute_update("INSERT INTO t VALUES ('x')".into(), None).await {
            Err(error) => break error.to_string(),
            Ok(_) if started.elapsed() < Duration::from_secs(15) => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Ok(_) => panic!("a database past its quota still grows"),
        }
    };
    assert!(refused.contains("max_database_size"), "{refused}");
    assert!(
        refused.contains("exhausted") || refused.contains("Exhausted"),
        "{refused}"
    );
    assert_eq!(scalar(&mut client, "SELECT count(*) > 0 FROM t").await.unwrap(), "true");
    drop(client);
    let _ = std::fs::remove_dir_all(&dir);
}

/// With `[oidc] databases_claim`, a JWT logs in over Flight a user `[[users]]` lacks, to the databases its token lists.
#[tokio::test]
async fn a_token_lists_the_databases_of_a_flight_user_the_configuration_lacks() {
    let (provider, jwks) = Provider::new("k1");
    let jwks_path = std::env::temp_dir().join(format!("pintail-flight-claim-jwks-{}.json", std::process::id()));
    std::fs::write(&jwks_path, jwks).unwrap();
    let mut config = config();
    config.oidc = Some(pintaildb_server::config::Oidc {
        issuer: "https://id.example".into(),
        audience: "pintaildb".into(),
        jwks_path: Some(jwks_path.clone()),
        jwks_uri: None,
        jwks_ca_path: None,
        jwks_refresh_secs: 300,
        user_claim: "email".into(),
        leeway_secs: 0,
        databases_claim: Some("groups".into()),
        postgres_auth: Default::default(),
        scope: "openid".into(),
    });
    config.check().unwrap();
    let (_server, address) = start(config).await;
    let erin = "erin@example.com";

    // its only database is the one its session opens
    let mut only = client(address).await;
    only.set_token(provider.token_with(erin, serde_json::json!({"groups": ["hr"]})));
    assert_eq!(
        scalar(&mut only, "CREATE TABLE in_hr AS SELECT 7 AS x").await.unwrap(),
        "1"
    );

    // of several, the call names one, and only one the token lists
    // one token, a session per database it is sent with
    let token = provider.token_with(erin, serde_json::json!({"groups": "hr,sales"}));
    let mut hr = client(address).await;
    hr.set_token(token.clone());
    hr.set_header("database", "hr");
    assert_eq!(scalar(&mut hr, "SELECT x FROM in_hr").await.unwrap(), "7");
    let mut sales = client(address).await;
    sales.set_token(token.clone());
    sales.set_header("database", "sales");
    assert!(scalar(&mut sales, "SELECT x FROM in_hr").await.is_err());
    assert_eq!(scalar(&mut hr, "SELECT x FROM in_hr").await.unwrap(), "7");
    // a database the token does not list is refused, though the token has sessions already
    let mut finance = client(address).await;
    finance.set_token(token);
    finance.set_header("database", "finance");
    let error = scalar(&mut finance, "SELECT 1").await.unwrap_err();
    assert!(error.contains("may not open"), "{error}");
    let mut other = client(address).await;
    other.set_token(provider.token_with(erin, serde_json::json!({"groups": ["hr"]})));
    other.set_header("database", "sales");
    let error = scalar(&mut other, "SELECT 1").await.unwrap_err();
    assert!(error.contains("may not open"), "{error}");

    // a token without the claim logs in no user the configuration lacks
    let mut none = client(address).await;
    none.set_token(provider.token(erin, 300));
    let error = scalar(&mut none, "SELECT 1").await.unwrap_err();
    assert!(error.contains("not one of the server's users"), "{error}");
    let _ = std::fs::remove_file(&jwks_path);
}

#[tokio::test]
async fn a_flight_session_ends_when_its_user_is_reloaded_away() {
    let (server, address) = start(config()).await;
    let mut alice = logged_in(address).await;
    let mut bob = client(address).await;
    bob.set_header("database", "hr");
    bob.handshake("bob", PASSWORD).await.unwrap();
    assert!(query(&mut alice, "SELECT 1").await.is_ok());

    // alice removed, bob kept to sales
    let mut config = config();
    config.users.remove(0);
    config.users[0].databases = vec!["sales".into()];
    let report = server.reload_users(&config).unwrap();
    assert_eq!(report, "1 users; added: none; removed: alice; changed: bob");
    let error = query(&mut alice, "SELECT 1").await.unwrap_err();
    assert!(error.contains("may no longer open"), "{error}");
    // the session is gone, and so is the login
    let error = query(&mut alice, "SELECT 1").await.unwrap_err();
    assert!(error.contains("log in again"), "{error}");
    assert!(client(address).await.handshake("alice", PASSWORD).await.is_err());
    // bob's session on hr ends; he may still open sales
    let error = query(&mut bob, "SELECT 1").await.unwrap_err();
    assert!(
        error.contains("may no longer open database") && error.contains("hr"),
        "{error}"
    );
    let mut bob = client(address).await;
    bob.handshake("bob", PASSWORD).await.unwrap();
    assert!(query(&mut bob, "SELECT 1").await.is_ok());
}

#[tokio::test]
async fn a_flight_client_with_too_many_failed_logins_is_refused_for_a_while() {
    let mut config = config();
    config.limits.max_failed_logins = 2;
    config.limits.failed_login_window_secs = 2;
    let (_server, address) = start(config).await;
    for _ in 0..2 {
        assert!(client(address).await.handshake("alice", "wrong").await.is_err());
    }
    let refused = client(address).await.handshake("alice", PASSWORD).await.unwrap_err();
    assert!(refused.to_string().contains("too many failed logins"), "{refused}");
    tokio::time::sleep(Duration::from_millis(2_100)).await;
    let mut alice = logged_in(address).await;
    assert!(query(&mut alice, "SELECT 1").await.is_ok());
}
