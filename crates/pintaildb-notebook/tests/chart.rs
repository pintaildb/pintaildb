//! Charts worked out by the engine: of every row of a result, not only those the page has read.

use pintaildb::Database;
use pintaildb::arrow::array::{Array, Float64Array, Int64Array, RecordBatch, StringArray};
use pintaildb::arrow::compute::concat_batches;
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
    fn table(&self) -> RecordBatch {
        assert_eq!(self.status, 200, "{}", String::from_utf8_lossy(&self.body));
        let reader = arrow_ipc::reader::StreamReader::try_new(std::io::Cursor::new(&self.body), None).unwrap();
        let schema = reader.schema();
        let batches: Vec<RecordBatch> = reader.map(Result::unwrap).collect();
        concat_batches(&schema, &batches).unwrap()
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

async fn chart(address: SocketAddr, sql: &str, chart: serde_json::Value) -> Response {
    request(
        address,
        "POST",
        "/api/chart",
        Some(serde_json::json!({ "sql": sql, "chart": chart })),
    )
    .await
}

fn ints(table: &RecordBatch, name: &str) -> Vec<i64> {
    let column = table.column_by_name(name).unwrap_or_else(|| panic!("no column {name}"));
    column.as_any().downcast_ref::<Int64Array>().unwrap().values().to_vec()
}

fn doubles(table: &RecordBatch, name: &str) -> Vec<f64> {
    let column = table.column_by_name(name).unwrap_or_else(|| panic!("no column {name}"));
    column
        .as_any()
        .downcast_ref::<Float64Array>()
        .unwrap()
        .values()
        .to_vec()
}

/// A sum over three million rows, of which the page read a few: every row counts, and the page's result reads on.
#[tokio::test]
async fn an_aggregate_is_of_every_row_and_the_result_stays_open() {
    let address = start().await;
    let sql = "SELECT range % 3 AS k, range AS n FROM range(3000000)";
    let first = run(address, sql, 100).await;
    assert_eq!(first.header("x-done"), "false");
    let id = first.header("x-result-id").to_string();
    let table = chart(
        address,
        sql,
        serde_json::json!({ "x": 0, "y": [1], "aggregate": "sum" }),
    )
    .await
    .table();
    // in the order the result first has each x
    assert_eq!(ints(&table, "x"), vec![0, 1, 2]);
    let total: f64 = doubles(&table, "y0").iter().sum();
    assert_eq!(total, (0..3_000_000u64).sum::<u64>() as f64);
    assert_eq!(ints(&table, "pintail_rows"), vec![3_000_000; 3]);
    assert_eq!(ints(&table, "pintail_groups"), vec![3; 3]);
    let page = request(address, "GET", &format!("/api/results/{id}?rows=10"), None).await;
    assert_eq!(page.status, 200, "{}", String::from_utf8_lossy(&page.body));
}

/// Counts with two columns of one name, split by a column of 20 values: the first 12 get a series.
#[tokio::test]
async fn a_split_chart_counts_the_first_values_that_come() {
    let address = start().await;
    let sql = "SELECT range % 2 AS a, range % 20 AS a, 'v' || (range % 20) AS s FROM range(100000)";
    let table = chart(
        address,
        sql,
        serde_json::json!({ "x": 0, "y": [], "by": 2, "aggregate": "count" }),
    )
    .await
    .table();
    // range % 2 follows from range % 20: each value of s has one x
    assert_eq!(table.num_rows(), 12);
    let by = table
        .column_by_name("by")
        .unwrap()
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    let mut seen: Vec<&str> = (0..by.len()).map(|i| by.value(i)).collect();
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 12);
    assert!(seen.contains(&"v0") && seen.contains(&"v11") && !seen.contains(&"v12"));
    assert_eq!(ints(&table, "y0").iter().sum::<i64>(), 60000);
    assert_eq!(ints(&table, "pintail_lines")[0], 20);
}

/// Every row a point: an even sample of the rows, in the result's order.
#[tokio::test]
async fn each_row_a_point_is_a_sample_in_order() {
    let address = start().await;
    let sql = "SELECT range AS x, range * 2 AS y FROM range(1000000)";
    let table = chart(
        address,
        sql,
        serde_json::json!({ "x": 0, "y": [1], "aggregate": "none" }),
    )
    .await
    .table();
    assert_eq!(table.num_rows(), 50_000);
    let xs = ints(&table, "x");
    assert!(xs.windows(2).all(|w| w[0] < w[1]));
    let ys = doubles(&table, "y0");
    assert!(xs.iter().zip(&ys).all(|(x, y)| (*x * 2) as f64 == *y));
    assert_eq!(ints(&table, "pintail_groups")[0], 1_000_000);
}

#[tokio::test]
async fn a_chart_of_a_statement_or_a_wrong_spec_is_refused() {
    let address = start().await;
    let refused = chart(
        address,
        "CREATE TABLE t AS SELECT 1 AS a",
        serde_json::json!({ "x": 0, "y": [0], "aggregate": "sum" }),
    )
    .await;
    assert_eq!(refused.header("x-sql-error"), "true");
    assert!(refused.json()["message"].as_str().unwrap().contains("works on a query"));
    let refused = chart(
        address,
        "SELECT 1 AS a, 2 AS b",
        serde_json::json!({ "x": 0, "y": [1], "aggregate": "median" }),
    )
    .await;
    assert!(
        refused.json()["message"]
            .as_str()
            .unwrap()
            .contains("no aggregate median")
    );
    let refused = chart(
        address,
        "SELECT 1 AS a, 2 AS b",
        serde_json::json!({ "x": 0, "y": [], "aggregate": "sum" }),
    )
    .await;
    assert!(
        refused.json()["message"]
            .as_str()
            .unwrap()
            .contains("pick a number column")
    );
}

/// The chart is of the grid's filter, and of the cell's inputs.
#[tokio::test]
async fn a_chart_follows_the_filter_and_the_inputs() {
    let address = start().await;
    let body = serde_json::json!({
        "sql": "SELECT 'n' || range AS label, range AS n FROM range(1000) WHERE range < $limit",
        "params": [{ "name": "limit", "type": "number", "value": "500" }],
        "filter": { "text": "n9", "columns": ["label"] },
        "chart": { "x": 0, "y": [1], "aggregate": "count" },
    });
    let table = request(address, "POST", "/api/chart", Some(body)).await.table();
    // n9, n90..n99, n900.. are filtered out by the input: 11 labels
    assert_eq!(ints(&table, "pintail_rows")[0], 11);
}
