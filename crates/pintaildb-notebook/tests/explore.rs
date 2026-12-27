//! The schema, a cell's plan, and exports.

use pintaildb::Database;
use pintaildb_notebook::{App, serve};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const TOKEN: &str = "t0ken";

struct Response {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl Response {
    fn header(&self, name: &str) -> &str {
        self.headers.get(name).map(String::as_str).unwrap_or("")
    }
    fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&self.body)))
    }
}

async fn start() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Arc::new(App::new(Database::open_in_memory().unwrap(), ":memory:", TOKEN).unwrap());
    tokio::spawn(serve(app, listener, std::future::pending()));
    address
}

async fn request(address: SocketAddr, method: &str, path: &str, body: Option<serde_json::Value>) -> Response {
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
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap()[9..12].parse().unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(": "))
        .map(|(k, v)| (k.to_ascii_lowercase(), v.to_string()))
        .collect();
    Response {
        status,
        headers,
        body: raw[split + 4..].to_vec(),
    }
}

async fn run(address: SocketAddr, sql: &str, rows: usize) -> Response {
    request(
        address,
        "POST",
        "/api/run",
        Some(serde_json::json!({ "sql": sql, "rows": rows })),
    )
    .await
}

#[tokio::test]
async fn the_schema_has_tables_views_columns_and_functions() {
    let address = start().await;
    run(address, "CREATE TABLE trips (id INTEGER, fare DECIMAL(9,2), started TIMESTAMP); CREATE VIEW cheap AS SELECT id FROM trips WHERE fare < 5", 10).await;
    let schema = request(address, "GET", "/api/schema", None).await.json();
    let tables = schema["tables"].as_array().unwrap();
    let trips = tables.iter().find(|t| t["name"] == "trips").expect("trips is listed");
    assert_eq!(trips["view"], false);
    assert_eq!(trips["schema"], "main");
    let columns: Vec<(&str, &str)> = trips["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["name"].as_str().unwrap(), c["type"].as_str().unwrap()))
        .collect();
    assert_eq!(
        columns,
        [("id", "INTEGER"), ("fare", "DECIMAL(9,2)"), ("started", "TIMESTAMP")]
    );
    let cheap = tables
        .iter()
        .find(|t| t["name"] == "cheap")
        .expect("the view is listed");
    assert_eq!(cheap["view"], true);
    let functions: Vec<&str> = schema["functions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().unwrap())
        .collect();
    assert!(
        functions.contains(&"sum") && functions.contains(&"strftime"),
        "{functions:?}"
    );
    assert!(!functions.iter().any(|f| f.starts_with("__") || f.starts_with('+')));
}

#[tokio::test]
async fn the_plan_is_of_the_last_statement_in_the_session() {
    let address = start().await;
    let sql = "CREATE TEMP TABLE t AS SELECT range AS x FROM range(1000);\nSELECT sum(x) FROM t WHERE x > 10";
    run(address, sql, 10).await;
    let plan = request(address, "POST", "/api/explain", Some(serde_json::json!({ "sql": sql }))).await;
    assert_eq!(plan.status, 200, "{}", String::from_utf8_lossy(&plan.body));
    let text = plan.json()["plan"].as_str().unwrap().to_string();
    assert!(
        text.to_lowercase().contains("aggregate") && text.contains('│'),
        "{text}"
    );
    let analyzed = request(
        address,
        "POST",
        "/api/explain",
        Some(serde_json::json!({ "sql": sql, "analyze": true })),
    )
    .await
    .json();
    let text = analyzed["plan"].as_str().unwrap();
    assert!(text.contains("Total Time") || text.contains("Rows"), "{text}");
    // a statement that fails says why, as a run does
    let bad = request(
        address,
        "POST",
        "/api/explain",
        Some(serde_json::json!({ "sql": "SELECT nope" })),
    )
    .await;
    assert_eq!(bad.status, 400);
    assert_eq!(bad.header("x-sql-error"), "true");
}

#[tokio::test]
async fn an_export_downloads_once() {
    let address = start().await;
    let sql = "CREATE TEMP TABLE t AS SELECT range AS x, 'it''s' AS s FROM range(3);\nSELECT * FROM t ORDER BY x";
    run(address, sql, 10).await;
    let made = request(
        address,
        "POST",
        "/api/export",
        Some(serde_json::json!({ "sql": sql, "format": "csv", "name": "my nb.pnb" })),
    )
    .await;
    assert_eq!(made.status, 200, "{}", String::from_utf8_lossy(&made.body));
    let url = made.json()["url"].as_str().unwrap().to_string();
    assert!(url.starts_with("/download/"));
    let file = request(address, "GET", &url, None).await;
    assert_eq!(file.status, 200);
    assert_eq!(file.header("content-disposition"), "attachment; filename=\"my_nb.csv\"");
    assert_eq!(String::from_utf8_lossy(&file.body), "x,s\n0,it's\n1,it's\n2,it's\n");
    // once only
    assert_eq!(request(address, "GET", &url, None).await.status, 404);
    // parquet comes back as parquet
    let made = request(
        address,
        "POST",
        "/api/export",
        Some(serde_json::json!({ "sql": sql, "format": "parquet" })),
    )
    .await
    .json();
    let file = request(address, "GET", made["url"].as_str().unwrap(), None).await;
    assert!(file.body.starts_with(b"PAR1") && file.body.ends_with(b"PAR1"));
    assert_eq!(
        file.header("content-disposition"),
        "attachment; filename=\"result.parquet\""
    );
    // an unknown format, a guessed ticket
    let bad = request(
        address,
        "POST",
        "/api/export",
        Some(serde_json::json!({ "sql": sql, "format": "xlsx" })),
    )
    .await;
    assert_eq!(bad.status, 422);
    assert_eq!(request(address, "GET", "/download/0123", None).await.status, 404);
}

#[tokio::test]
async fn an_export_takes_a_statement_with_a_semicolon_or_a_comment_after_it() {
    let address = start().await;
    for sql in [
        "SELECT 42 AS x;",
        "SELECT 42 AS x -- the answer",
        "SELECT 42 AS x;\n-- done\n",
    ] {
        let made = request(
            address,
            "POST",
            "/api/export",
            Some(serde_json::json!({ "sql": sql, "format": "csv" })),
        )
        .await;
        assert_eq!(made.status, 200, "{sql}: {}", String::from_utf8_lossy(&made.body));
        let file = request(address, "GET", made.json()["url"].as_str().unwrap(), None).await;
        assert_eq!(String::from_utf8_lossy(&file.body), "x\n42\n", "{sql}");
    }
    // a statement that isn't a query has no rows to export
    let made = request(
        address,
        "POST",
        "/api/export",
        Some(serde_json::json!({ "sql": "CREATE TEMP TABLE e(x INT)", "format": "csv" })),
    )
    .await;
    assert_eq!(made.status, 400, "{}", String::from_utf8_lossy(&made.body));
}

async fn run_named(address: SocketAddr, sql: &str, view: &str, forget: Option<&str>) -> Response {
    request(
        address,
        "POST",
        "/api/run",
        Some(serde_json::json!({ "sql": sql, "rows": 100, "view": view, "forget": forget })),
    )
    .await
}

#[tokio::test]
async fn a_named_cell_is_read_by_its_name_in_later_cells() {
    let address = start().await;
    // the statements before the last run first: the view reads what they made
    let first = run_named(
        address,
        "CREATE TEMP TABLE t AS SELECT range AS x FROM range(10);\nSELECT x, x * 2 AS y FROM t WHERE x < 5;",
        "doubled",
        None,
    )
    .await;
    assert_eq!(first.status, 200, "{}", String::from_utf8_lossy(&first.body));
    assert_eq!((first.header("x-view"), first.header("x-rows")), ("doubled", "5"));
    let later = run(address, "SELECT sum(y) AS s FROM doubled", 10).await;
    assert_eq!(later.status, 200, "{}", String::from_utf8_lossy(&later.body));
    assert_eq!(later.header("x-rows"), "1");

    // named again: the old name is gone, the new one reads the same
    let renamed = run_named(address, "SELECT 1 AS one", "single", Some("doubled")).await;
    assert_eq!(renamed.header("x-view"), "single");
    assert_eq!(run(address, "SELECT * FROM single", 10).await.status, 200);
    let gone = run(address, "SELECT * FROM doubled", 10).await;
    assert_eq!(gone.status, 400);

    // its name taken away: the view goes with the next run
    let plain = request(
        address,
        "POST",
        "/api/run",
        Some(serde_json::json!({ "sql": "SELECT 2", "rows": 10, "forget": "single" })),
    )
    .await;
    assert_eq!((plain.status, plain.header("x-view")), (200, ""));
    assert_eq!(run(address, "SELECT * FROM single", 10).await.status, 400);

    // a statement makes no view; the run is as it was
    let statement = run_named(address, "CREATE TEMP TABLE u (a INT)", "made", None).await;
    assert_eq!((statement.status, statement.header("x-view")), (200, ""));

    // an error is placed in the cell's SQL, not in the script around it
    let bad = run_named(address, "SELECT 1;\nSELECT nope FROM t", "broken", None).await;
    assert_eq!(bad.status, 400);
    let error = bad.json();
    assert_eq!(
        (error["line"].as_u64(), error["column"].as_u64()),
        (Some(2), Some(8)),
        "{error}"
    );
    assert_eq!(error["position"], 17);
    assert!(!error["message"].as_str().unwrap().contains("CREATE"), "{error}");

    // a name that isn't plain is refused before anything runs
    assert_eq!(run_named(address, "SELECT 1", "no name", None).await.status, 400);
}

#[tokio::test]
async fn format_lays_the_sql_out_and_keeps_its_tokens() {
    let address = start().await;
    let formatted = request(
        address,
        "POST",
        "/api/format",
        Some(serde_json::json!({ "sql": "select a, 'from' as b from t where x = 1 -- done" })),
    )
    .await;
    assert_eq!(formatted.status, 200);
    assert_eq!(
        formatted.json()["sql"],
        "SELECT a, 'from' AS b\nFROM t\nWHERE x = 1 -- done"
    );
}

#[tokio::test]
async fn a_peek_shows_the_first_rows_and_a_tables_count() {
    let address = start().await;
    run(
        address,
        "CREATE TABLE \"my t\" AS SELECT range AS n, CASE WHEN range = 1 THEN NULL ELSE 'x' END AS s FROM range(25); \
         CREATE VIEW v AS SELECT n FROM \"my t\" WHERE n < 3",
        10,
    )
    .await;
    let table = request(
        address,
        "GET",
        "/api/peek?database=memory&schema=main&name=my%20t",
        None,
    )
    .await;
    assert_eq!(table.status, 200, "{}", String::from_utf8_lossy(&table.body));
    let peek = table.json();
    assert_eq!(peek["count"], 25);
    assert_eq!(peek["rows"].as_array().unwrap().len(), 10);
    assert_eq!(peek["columns"][1]["type"], "VARCHAR");
    assert_eq!(peek["rows"][1], serde_json::json!(["1", null]));
    let view = request(
        address,
        "GET",
        "/api/peek?database=memory&schema=main&name=v&view=true",
        None,
    )
    .await
    .json();
    assert_eq!(
        (view["count"].is_null(), view["rows"].as_array().unwrap().len()),
        (true, 3)
    );
    let missing = request(address, "GET", "/api/peek?database=memory&schema=main&name=nope", None).await;
    assert_eq!((missing.status, missing.header("x-sql-error")), (400, "true"));
}

#[tokio::test]
async fn the_schema_says_keys_nulls_defaults_comments_and_row_counts() {
    let address = start().await;
    run(
        address,
        "CREATE TABLE k (id INTEGER PRIMARY KEY, code VARCHAR UNIQUE, name VARCHAR NOT NULL DEFAULT 'x', note VARCHAR); \
         COMMENT ON TABLE k IS 'keys'; COMMENT ON COLUMN k.note IS 'free text'; \
         INSERT INTO k VALUES (1, 'a', 'one', NULL), (2, 'b', 'two', 'hi'); CREATE VIEW kv AS SELECT id FROM k",
        10,
    )
    .await;
    let schema = request(address, "GET", "/api/schema", None).await.json();
    let tables = schema["tables"].as_array().unwrap();
    let k = tables.iter().find(|t| t["name"] == "k").unwrap();
    assert_eq!(
        (&k["rows"], &k["comment"]),
        (&serde_json::json!(2), &serde_json::json!("keys"))
    );
    let column = |name: &str| {
        k["columns"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(
        column("id"),
        serde_json::json!({ "name": "id", "type": "INTEGER", "not_null": true, "key": "primary key" })
    );
    assert_eq!(column("code")["key"], "unique");
    assert_eq!(column("code").get("not_null"), None);
    assert_eq!(
        (&column("name")["not_null"], &column("name")["default"]),
        (&serde_json::json!(true), &serde_json::json!("'x'"))
    );
    assert_eq!(column("note")["comment"], "free text");
    let kv = tables.iter().find(|t| t["name"] == "kv").unwrap();
    assert_eq!((kv["view"].as_bool(), kv.get("rows")), (Some(true), None));
}

async fn profile(address: SocketAddr, column: &str) -> Response {
    let path = format!("/api/profile?database=memory&schema=main&name=p&column={column}");
    request(address, "GET", &path, None).await
}

#[tokio::test]
async fn a_column_profile_counts_nulls_and_values_and_spreads_numbers() {
    let address = start().await;
    run(
        address,
        "CREATE TABLE p AS SELECT range AS n, CASE WHEN range % 10 = 0 THEN NULL ELSE (range % 3)::VARCHAR END AS s \
         FROM range(1000)",
        10,
    )
    .await;
    let n = profile(address, "n").await;
    assert_eq!(n.status, 200, "{}", String::from_utf8_lossy(&n.body));
    let n = n.json();
    assert_eq!((n["rows"].as_u64(), n["nulls"].as_u64()), (Some(1000), Some(0)));
    assert_eq!(
        (n["min"].as_f64(), n["max"].as_f64(), n["mean"].as_f64()),
        (Some(0.0), Some(999.0), Some(499.5))
    );
    let bars = n["histogram"].as_array().unwrap();
    assert_eq!(bars.len(), 20);
    assert_eq!(bars.iter().map(|b| b["count"].as_u64().unwrap()).sum::<u64>(), 1000);
    assert!(n.get("sampled_from").is_none());

    let s = profile(address, "s").await.json();
    assert_eq!((s["nulls"].as_u64(), s["distinct"].as_u64()), (Some(100), Some(3)));
    assert!(s["histogram"].is_null());
    let top: Vec<(&str, u64)> = s["top"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| (t["value"].as_str().unwrap(), t["count"].as_u64().unwrap()))
        .collect();
    assert_eq!(top, [("0", 300), ("1", 300), ("2", 300)]);
    assert_eq!(
        (s["min"].as_str(), s["max"].as_str(), s["other"].as_u64()),
        (Some("0"), Some("2"), Some(0))
    );

    let missing = profile(address, "nope").await;
    assert_eq!((missing.status, missing.header("x-sql-error")), (400, "true"));
}

#[tokio::test]
async fn an_inputs_choices_are_read_on_a_connection_of_their_own() {
    let address = start().await;
    request(
        address,
        "POST",
        "/api/run",
        Some(serde_json::json!({ "sql": "CREATE TABLE picks AS SELECT range % 3 AS n, range AS i FROM range(10)", "rows": 10 })),
    )
    .await;
    // a result open on the notebook's connection
    let open = request(
        address,
        "POST",
        "/api/run",
        Some(serde_json::json!({ "sql": "SELECT * FROM range(100000)", "rows": 10 })),
    )
    .await;
    let id = open.header("x-result-id").to_string();
    let read = request(
        address,
        "POST",
        "/api/values",
        Some(serde_json::json!({
            "sql": "SELECT n FROM picks WHERE i >= $low ORDER BY i",
            "params": [{ "name": "low", "type": "number", "value": "4" }],
        })),
    )
    .await
    .json();
    assert_eq!(read["values"], serde_json::json!(["1", "2", "0"]), "{read}");
    assert_eq!(read["type"], "BIGINT");
    assert_eq!(read["more"], false);
    // the open result is still there to read
    assert_eq!(
        request(address, "GET", &format!("/api/results/{id}?rows=10"), None)
            .await
            .status,
        200
    );
    let missing = request(
        address,
        "POST",
        "/api/values",
        Some(serde_json::json!({ "sql": "SELECT x FROM nope" })),
    )
    .await;
    assert_eq!((missing.status, missing.header("x-sql-error")), (400, "true"));
}

#[tokio::test]
async fn the_schema_has_the_temporary_tables_and_the_open_transaction() {
    let address = start().await;
    let run = |sql: &'static str| {
        request(
            address,
            "POST",
            "/api/run",
            Some(serde_json::json!({ "sql": sql, "rows": 10 })),
        )
    };
    let schema = || async { request(address, "GET", "/api/schema", None).await.json() };
    assert_eq!(schema().await["transaction"], serde_json::Value::Null);
    let begun = "CREATE TABLE a (x INTEGER); BEGIN; INSERT INTO a VALUES (1); CREATE TEMP TABLE t AS SELECT 1 AS y; \
                 FROM range(1000000)";
    assert_eq!(run(begun).await.status, 200);
    let open = schema().await;
    assert_eq!(
        open["transaction"],
        serde_json::json!({ "aborted": false, "changed": true })
    );
    let tables = open["tables"].as_array().unwrap();
    let t = tables.iter().find(|t| t["name"] == "t").unwrap();
    assert_eq!(
        (&t["database"], &t["view"], &t["rows"]),
        (&"temp".into(), &false.into(), &1.into())
    );
    assert_eq!(t["columns"][0], serde_json::json!({ "name": "y", "type": "INTEGER" }));
    assert_eq!(run("SELECT nope").await.status, 400);
    assert_eq!(schema().await["transaction"]["aborted"], true);
    assert_eq!(run("ROLLBACK").await.status, 200);
    assert_eq!(schema().await["transaction"], serde_json::Value::Null);
}

#[tokio::test]
async fn a_statement_that_writes_after_with_is_not_run_again() {
    let address = start().await;
    run(address, "CREATE TABLE w (x INTEGER)", 10).await;
    let writes = [
        "WITH c AS (SELECT 1 AS x) INSERT INTO w SELECT x FROM c",
        "WITH c AS (SELECT 2 AS x) UPDATE w SET x = x + 1",
        "WITH c AS (SELECT 1 AS x) DELETE FROM w WHERE x IN (SELECT x FROM c)",
        "WITH i AS (INSERT INTO w VALUES (3) RETURNING x) SELECT * FROM i",
        "-- note\n(WITH i AS (INSERT INTO w VALUES (4) RETURNING x) SELECT * FROM i)",
    ];
    for sql in writes {
        for (path, body) in [
            ("/api/explain", serde_json::json!({ "sql": sql, "analyze": true })),
            ("/api/export", serde_json::json!({ "sql": sql, "format": "csv" })),
        ] {
            let again = request(address, "POST", path, Some(body)).await;
            assert_ne!(again.status, 200, "{path} ran {sql}");
        }
    }
    // no row came of it
    let export = request(
        address,
        "POST",
        "/api/export",
        Some(serde_json::json!({ "sql": "SELECT count(*) AS n FROM w", "format": "csv" })),
    )
    .await
    .json();
    let file = request(address, "GET", export["url"].as_str().unwrap(), None).await;
    assert_eq!(String::from_utf8_lossy(&file.body).trim(), "n\n0");
    // a query after WITH still is one
    let plan = request(
        address,
        "POST",
        "/api/explain",
        Some(serde_json::json!({ "sql": "WITH c AS (SELECT 1 AS x) SELECT * FROM c", "analyze": true })),
    )
    .await;
    assert_eq!(plan.status, 200, "{}", String::from_utf8_lossy(&plan.body));
}
