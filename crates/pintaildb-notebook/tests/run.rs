//! Running SQL through the notebook's API: pages of rows as Arrow, errors with their place, one open result at a time,
//! and cancel.

use pintaildb::Database;
use pintaildb::arrow::array::{Array, Int64Array, RecordBatch};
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
    fn batches(&self) -> Vec<RecordBatch> {
        assert_eq!(self.status, 200, "{}", String::from_utf8_lossy(&self.body));
        let reader = arrow_ipc::reader::StreamReader::try_new(std::io::Cursor::new(&self.body), None).unwrap();
        reader.map(Result::unwrap).collect()
    }
    fn first_column(&self) -> Vec<i64> {
        let mut values = Vec::new();
        for batch in self.batches() {
            let column = batch.column(0).as_any().downcast_ref::<Int64Array>().unwrap();
            values.extend((0..column.len()).map(|i| column.value(i)));
        }
        values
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
async fn a_result_comes_a_page_at_a_time() {
    let address = start().await;
    let first = run(address, "SELECT range AS i FROM range(10000)", 3000).await;
    assert_eq!(first.header("x-done"), "false");
    let id = first.header("x-result-id").to_string();
    let schema = first.batches()[0].schema();
    assert_eq!(schema.field(0).name(), "i");
    assert_eq!(schema.field(0).metadata()["pintaildb.type"], "BIGINT");
    let mut values = first.first_column();
    assert!(values.len() >= 3000 && values.len() < 10000, "{}", values.len());
    let rest = request(address, "GET", &format!("/api/results/{id}?rows=100000"), None).await;
    assert_eq!(rest.header("x-done"), "true");
    values.extend(rest.first_column());
    assert_eq!(values, (0..10000).collect::<Vec<i64>>());
    // read to its end, the result is closed
    assert_eq!(
        request(address, "GET", &format!("/api/results/{id}"), None)
            .await
            .status,
        410
    );
}

#[tokio::test]
async fn cells_share_one_session() {
    let address = start().await;
    let created = run(address, "CREATE TEMP TABLE t AS SELECT 42::BIGINT AS x; SELECT 1", 10).await;
    assert_eq!(created.header("x-done"), "true");
    assert_eq!(run(address, "SELECT x FROM t", 10).await.first_column(), vec![42]);
}

#[tokio::test]
async fn errors_say_where_they_are() {
    let address = start().await;
    let failed = run(address, "SELECT 1;\nSELECT nope FROM range(1)", 10).await;
    assert_eq!(failed.status, 400);
    assert_eq!(failed.header("x-sql-error"), "true");
    let body = failed.json();
    assert_eq!(body["kind"], "Binder", "{body}");
    assert!(body["error"].as_str().unwrap().starts_with("Binder Error: "), "{body}");
    assert_eq!(body["line"], 2, "{body}");
    assert_eq!(body["column"], 8, "{body}");
    assert_eq!(body["position"], 17, "{body}");
    // the session goes on after an error
    assert_eq!(run(address, "SELECT 7::BIGINT", 10).await.first_column(), vec![7]);
}

/// The rows of a result not yet read are kept when another cell runs: both read to their ends, in order.
#[tokio::test]
async fn running_a_cell_keeps_the_result_before_it() {
    let address = start().await;
    let first = run(address, "SELECT range FROM range(300000)", 100).await;
    assert_eq!(first.header("x-done"), "false");
    let id = first.header("x-result-id").to_string();
    let mut last = *first.first_column().last().unwrap();
    let mut seen = first.first_column().len();
    assert_eq!(run(address, "SELECT 5::BIGINT", 10).await.first_column(), vec![5]);
    loop {
        let page = request(address, "GET", &format!("/api/results/{id}?rows=50000"), None).await;
        assert_eq!(page.status, 200, "{}", String::from_utf8_lossy(&page.body));
        let values = page.first_column();
        assert_eq!(values.first().copied(), Some(last + 1));
        last = *values.last().unwrap();
        seen += values.len();
        if page.header("x-done") == "true" {
            break;
        }
    }
    assert_eq!(seen, 300_000);
    // read to its end, it is gone
    assert_eq!(
        request(address, "GET", &format!("/api/results/{id}"), None)
            .await
            .status,
        410
    );
    // and closing one by hand, kept or open
    let second = run(address, "SELECT range FROM range(1000000)", 100).await;
    let id = second.header("x-result-id").to_string();
    assert_eq!(run(address, "SELECT 6::BIGINT", 10).await.first_column(), vec![6]);
    assert_eq!(
        request(address, "DELETE", &format!("/api/results/{id}"), None)
            .await
            .status,
        204
    );
    assert_eq!(
        request(address, "GET", &format!("/api/results/{id}"), None)
            .await
            .status,
        410
    );
    assert_eq!(run(address, "SELECT 7::BIGINT", 10).await.first_column(), vec![7]);
}

#[tokio::test]
async fn cancel_stops_a_running_query() {
    let address = start().await;
    let slow = tokio::spawn(async move { run(address, "SELECT count(*) FROM range(1000000000000)", 10).await });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(request(address, "POST", "/api/cancel", None).await.status, 204);
    let answer = tokio::time::timeout(std::time::Duration::from_secs(20), slow)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer.header("x-sql-error"), "true");
    assert_eq!(answer.json()["kind"], "INTERRUPT");
    assert_eq!(run(address, "SELECT 8::BIGINT", 10).await.first_column(), vec![8]);
}

#[tokio::test]
async fn empty_sql_is_refused() {
    let address = start().await;
    assert_eq!(run(address, "  \n ", 10).await.status, 400);
}

async fn run_as(address: SocketAddr, sql: &str, id: &str) -> Response {
    request(
        address,
        "POST",
        "/api/run",
        Some(serde_json::json!({ "sql": sql, "rows": 10, "run": id })),
    )
    .await
}

#[tokio::test]
async fn a_keyed_cancel_stops_only_its_run() {
    let address = start().await;
    let slow = "SELECT count(*) FROM range(1000000000000)";
    let first = tokio::spawn(async move { run_as(address, slow, "a").await });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    // b waits for its turn behind a; stopping it takes it out of the line and leaves a running
    let second = tokio::spawn(async move { run_as(address, "SELECT 2::BIGINT", "b").await });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let stop = |id: &'static str| request(address, "POST", "/api/cancel", Some(serde_json::json!({ "run": id })));
    assert_eq!(stop("b").await.status, 204);
    let second = tokio::time::timeout(std::time::Duration::from_secs(5), second)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.json()["kind"], "INTERRUPT");
    assert!(!first.is_finished(), "stopping b stopped a");
    assert_eq!(stop("a").await.status, 204);
    let first = tokio::time::timeout(std::time::Duration::from_secs(20), first)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.json()["kind"], "INTERRUPT");
    // a stop of a run that is over, or never was, stops no other run
    assert_eq!(stop("gone").await.status, 204);
    assert_eq!(run(address, "SELECT 9::BIGINT", 10).await.first_column(), vec![9]);
    // a stop that comes before its run (the page's request was slower, or the run runs a statement at a time and
    // was between two) stops it when it asks for its turn
    assert_eq!(stop("early").await.status, 204);
    let early = tokio::time::timeout(std::time::Duration::from_secs(5), run_as(address, slow, "early"))
        .await
        .unwrap();
    assert_eq!(early.json()["kind"], "INTERRUPT");
    assert_eq!(run(address, "SELECT 10::BIGINT", 10).await.first_column(), vec![10]);
}

#[tokio::test]
async fn time_with_time_zone_keeps_its_offset() {
    use pintaildb::arrow::array::UInt64Array;
    let address = start().await;
    let answer = run(address, "SELECT TIMETZ '12:34:56+05:30' AS t, NULL::TIMETZ AS n", 10).await;
    let batches = answer.batches();
    let field = batches[0].schema().field(0).clone();
    assert_eq!(field.metadata()["pintaildb.type"], "TIME WITH TIME ZONE");
    let bits = batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<UInt64Array>()
        .unwrap()
        .value(0);
    // the time of day in micros above 24 bits of offset, stored as 15:59:59 minus it
    assert_eq!(bits >> 24, (12 * 3600 + 34 * 60 + 56) * 1_000_000);
    assert_eq!(57599 - (bits & 0xff_ffff) as i64, 5 * 3600 + 30 * 60);
    assert!(batches[0].column(1).is_null(0));
}

async fn run_with(address: SocketAddr, body: serde_json::Value) -> Response {
    request(address, "POST", "/api/run", Some(body)).await
}

#[tokio::test]
async fn inputs_are_read_as_dollar_names_and_follow_into_a_named_view() {
    let address = start().await;
    let params = |n: &str| {
        serde_json::json!([
            { "name": "low", "type": "number", "value": n },
            { "name": "word", "type": "text", "value": "it's" },
        ])
    };
    // `$low` reads the input; `$word` too, quoted by the server; `'$low'` is a string
    let ran = run_with(
        address,
        serde_json::json!({
            "sql": "SELECT range::BIGINT AS n FROM range(10) WHERE range >= $low AND $word = 'it''s' AND '$low' = '$low'",
            "view": "above",
            "params": params("7"),
        }),
    )
    .await;
    assert_eq!(ran.first_column(), vec![7, 8, 9]);
    // a later cell reads the view, which follows the input when it changes
    let read = run_with(
        address,
        serde_json::json!({ "sql": "SELECT count(*)::BIGINT FROM above", "params": params("2") }),
    )
    .await;
    assert_eq!(read.first_column(), vec![8]);
    // a value that isn't of its kind is refused before anything runs
    let bad = run_with(
        address,
        serde_json::json!({ "sql": "SELECT $low", "params": params("1; DROP TABLE x") }),
    )
    .await;
    assert_eq!(bad.status, 400);
    assert!(bad.json()["error"].as_str().unwrap().contains("$low is not a number"));
    // an error after a `$name` is marked where it is in the cell as written
    let failed = run_with(
        address,
        serde_json::json!({ "sql": "SELECT $low,\n  nope", "params": params("1") }),
    )
    .await;
    let body = failed.json();
    assert_eq!(
        (body["line"].clone(), body["column"].clone(), body["position"].clone()),
        (2.into(), 3.into(), 15.into()),
        "{body}"
    );
    // a `$name` no input has is the engine's to report
    let unknown = run_with(
        address,
        serde_json::json!({ "sql": "SELECT $missing", "params": params("1") }),
    )
    .await;
    assert!(unknown.json()["error"].as_str().unwrap().contains("missing"));
}

/// What a cell expects of its result is checked on the server: its rows (counted to the end when the first page isn't
/// all of them, which the page then reads on as before) or its first value.
#[tokio::test]
async fn a_cell_expectation_is_checked_on_the_server() {
    let address = start().await;
    let expect = |sql: &str, of: &str, op: &str, value: &str| serde_json::json!({ "sql": sql, "rows": 100, "expect": { "of": of, "op": op, "value": value } });
    let r = run_with(address, expect("SELECT 1 WHERE false", "rows", "=", "0")).await;
    assert_eq!(r.header("x-expect"), "pass");
    assert_eq!(r.header("x-expect-text"), "Expected rows = 0: 0 rows.");

    // 10,000 rows, the first page 100 of them: all counted
    let r = run_with(
        address,
        expect("SELECT range AS i FROM range(10000)", "rows", "<", "10000"),
    )
    .await;
    assert_eq!(r.header("x-expect"), "fail");
    assert_eq!(r.header("x-done"), "false");
    assert_eq!(
        r.header("x-expect-text"),
        "Expected rows < 10000, but there are 10,000 rows."
    );
    let first = r.first_column().len();
    let id = r.header("x-result-id").to_string();
    let rest = request(address, "GET", &format!("/api/results/{id}?rows=100000"), None).await;
    assert_eq!(rest.header("x-done"), "true");
    // the rows the count read on are all still there for the page
    assert_eq!(first + rest.first_column().len(), 10000);

    let r = run_with(address, expect("SELECT 812 AS total", "value", ">=", "1000")).await;
    assert_eq!(r.header("x-expect"), "fail");
    // ≥ is not ASCII: sent as %XX
    assert_eq!(
        r.header("x-expect-text"),
        "Expected the first value %E2%89%A5 1000, but it is 812."
    );
    let r = run_with(address, expect("SELECT 'ok' AS s", "value", "=", "ok")).await;
    assert_eq!(r.header("x-expect"), "pass");
    // no expectation, no header; a wrong one is refused
    assert_eq!(run(address, "SELECT 1", 10).await.header("x-expect"), "");
    let r = run_with(address, expect("SELECT 1", "rows", "=", "many")).await;
    assert_eq!(r.status, 400);
}

/// The Connections panel: a connection is a persistent secret, made from the options the server lists, shown with its
/// secret values redacted, matched to the URLs of its scope, and removed.
#[tokio::test]
async fn connections_are_persistent_secrets_listed_redacted() {
    let address = start().await;
    let dir = std::env::temp_dir().join(format!("pintail-notebook-secrets-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // before the secret manager starts, so the test keeps its secrets to itself
    let set = request(
        address,
        "POST",
        "/api/run",
        Some(serde_json::json!({ "sql": format!("SET secret_directory = '{}'", dir.display()), "rows": 10 })),
    )
    .await;
    assert_eq!(set.status, 200, "{}", String::from_utf8_lossy(&set.body));

    let listed = request(address, "GET", "/api/connections", None).await.json();
    assert_eq!(listed["connections"], serde_json::json!([]));
    assert_eq!(listed["directory"], dir.display().to_string());
    let kinds: Vec<&str> = listed["kinds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| k["type"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["s3", "r2", "gcs", "azure", "http"]);

    let made = request(
        address,
        "POST",
        "/api/connections",
        Some(serde_json::json!({
            "name": "api", "type": "http", "scope": ["https://api.example.com/"],
            "options": { "bearer_token": "very-secret-token" },
        })),
    )
    .await;
    assert_eq!(made.status, 204, "{}", String::from_utf8_lossy(&made.body));
    // refused before any SQL: an option the way has no
    let refused = request(
        address,
        "POST",
        "/api/connections",
        Some(serde_json::json!({ "name": "x", "type": "http", "options": { "bearer_token": "t", "secret')--": "y" } })),
    )
    .await;
    assert_eq!(refused.status, 400, "{}", String::from_utf8_lossy(&refused.body));
    assert!(String::from_utf8_lossy(&refused.body).contains("no option"));

    let listed = request(address, "GET", "/api/connections", None).await.json();
    let api = &listed["connections"][0];
    assert_eq!(api["name"], "api");
    assert_eq!(api["type"], "http");
    assert_eq!(api["persistent"], true);
    assert_eq!(api["scope"], serde_json::json!(["https://api.example.com/"]));
    assert!(!listed.to_string().contains("very-secret-token"), "{listed}");
    // on disk, for its owner alone
    let file = dir.join("api.pintaildb_secret");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    }

    let checked = request(
        address,
        "POST",
        "/api/connections/check",
        Some(serde_json::json!({ "path": "https://api.example.com/v1/data.csv" })),
    )
    .await
    .json();
    assert_eq!(checked["type"], "http");
    assert_eq!(checked["connection"], "api");
    let checked = request(
        address,
        "POST",
        "/api/connections/check",
        Some(serde_json::json!({ "path": "/data/x.parquet" })),
    )
    .await
    .json();
    assert!(checked["error"].as_str().unwrap().starts_with("Give a URL"));

    assert_eq!(
        request(address, "DELETE", "/api/connections/api", None).await.status,
        204
    );
    assert_eq!(
        request(address, "DELETE", "/api/connections/api", None).await.status,
        404
    );
    assert!(!file.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_restart_forgets_what_the_cells_set_up() {
    let address = start().await;
    assert_eq!(run(address, "CREATE TABLE kept AS SELECT 1 AS a", 10).await.status, 200);
    let temporary = "CREATE TEMP TABLE gone AS SELECT 1 AS a";
    assert_eq!(run(address, temporary, 10).await.status, 200);
    assert_eq!(request(address, "POST", "/api/restart", None).await.status, 204);
    assert_eq!(run(address, "FROM gone", 10).await.status, 400);
    assert_eq!(run(address, "FROM kept", 10).await.status, 200);
}
