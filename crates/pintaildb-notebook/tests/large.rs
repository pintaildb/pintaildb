//! Results too large to hold, and stopping what runs: paging to the end, cancel, close.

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

use std::time::{Duration, Instant};

fn rows(r: &Response) -> usize {
    r.batches().iter().map(|b| b.num_rows()).sum()
}

/// Reads a result of millions of rows to its end, page by page, as the grid does when scrolled to the bottom.
#[tokio::test]
async fn a_result_of_millions_of_rows_reads_to_its_end() {
    let address = start().await;
    let total = 3_000_000;
    let first = run(address, &format!("SELECT range AS n FROM range({total})"), 2000).await;
    assert!(rows(&first) >= 2000);
    let id = first.header("x-result-id").to_string();
    let mut seen = rows(&first);
    let mut last = *first.first_column().last().unwrap();
    let mut size = 5000;
    let mut done = first.header("x-done") == "true";
    let mut pages = 1;
    while !done {
        let page = request(address, "GET", &format!("/api/results/{id}?rows={size}"), None).await;
        assert_eq!(page.status, 200, "{}", String::from_utf8_lossy(&page.body));
        let values = page.first_column();
        // the rows come in order, none lost or repeated
        assert_eq!(values.first().copied(), Some(last + 1));
        last = *values.last().unwrap();
        seen += values.len();
        done = page.header("x-done") == "true";
        size = (size * 2).min(100_000);
        pages += 1;
    }
    assert_eq!(seen, total);
    assert_eq!(last, total as i64 - 1);
    assert!(pages < 60, "{pages} pages");
    // the result is gone once read to its end
    assert_eq!(
        request(address, "GET", &format!("/api/results/{id}?rows=10"), None)
            .await
            .status,
        410
    );
}

/// A query that would stream rows forever: its first rows come at once; cancel stops it between pages.
#[tokio::test]
async fn cancel_stops_a_result_being_read() {
    let address = start().await;
    let first = run(address, "SELECT range AS n FROM range(1000000000000)", 1000).await;
    assert_eq!(first.header("x-done"), "false");
    let id = first.header("x-result-id").to_string();
    assert_eq!(request(address, "POST", "/api/cancel", None).await.status, 204);
    let page = tokio::time::timeout(Duration::from_secs(20), async {
        // the query may have made a few chunks before the cancel landed
        loop {
            let page = request(address, "GET", &format!("/api/results/{id}?rows=100000"), None).await;
            if page.header("x-sql-error") == "true" || page.status != 200 {
                return page;
            }
        }
    })
    .await
    .expect("the query stopped");
    assert_eq!(page.json()["kind"], "INTERRUPT");
    assert_eq!(run(address, "SELECT 1::BIGINT", 10).await.first_column(), vec![1]);
}

/// Closing an endless result stops its query: the next cell runs at once.
#[tokio::test]
async fn closing_an_endless_result_frees_the_kernel() {
    let address = start().await;
    let first = run(address, "SELECT range AS n FROM range(1000000000000)", 10).await;
    let id = first.header("x-result-id").to_string();
    assert_eq!(
        request(address, "DELETE", &format!("/api/results/{id}"), None)
            .await
            .status,
        204
    );
    let started = Instant::now();
    assert_eq!(run(address, "SELECT 2::BIGINT", 10).await.first_column(), vec![2]);
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
}

/// A cancel with nothing running is not kept for the next query.
#[tokio::test]
async fn a_cancel_with_nothing_running_is_forgotten() {
    let address = start().await;
    assert_eq!(request(address, "POST", "/api/cancel", None).await.status, 204);
    let answer = run(address, "SELECT sum(range)::BIGINT FROM range(5000000)", 10).await;
    assert_eq!(answer.first_column(), vec![12_499_997_500_000]);
}

/// An export and an EXPLAIN ANALYZE can be stopped too; the export leaves no file behind.
#[tokio::test]
async fn cancel_stops_an_export_and_a_plan() {
    let address = start().await;
    let endless = "SELECT range AS n FROM range(1000000000000)";
    for (path, body) in [
        ("/api/export", serde_json::json!({ "sql": endless, "format": "csv" })),
        (
            "/api/explain",
            serde_json::json!({ "sql": "SELECT count(*) FROM range(1000000000000)", "analyze": true }),
        ),
    ] {
        let slow = tokio::spawn(async move { request(address, "POST", path, Some(body)).await });
        tokio::time::sleep(Duration::from_millis(400)).await;
        request(address, "POST", "/api/cancel", None).await;
        let answer = tokio::time::timeout(Duration::from_secs(20), slow)
            .await
            .expect(path)
            .unwrap();
        assert_eq!(
            answer.header("x-sql-error"),
            "true",
            "{path}: {}",
            String::from_utf8_lossy(&answer.body)
        );
        assert_eq!(answer.json()["kind"], "INTERRUPT", "{path}");
    }
    assert_eq!(run(address, "SELECT 3::BIGINT", 10).await.first_column(), vec![3]);
    let leftovers: Vec<_> = std::fs::read_dir(std::env::temp_dir())
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(&format!("pintail-notebook-{}-", std::process::id()))
        })
        .flat_map(|dir| std::fs::read_dir(dir.path()).into_iter().flatten().flatten())
        .filter(|f| f.file_name().to_string_lossy().ends_with(".csv"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

/// A result exactly as long as the first page is done with that page, not after one more request. The page waits only
/// a moment for the result to say that it ended, which a busy machine may miss: the next page is then empty and done.
#[tokio::test]
async fn a_result_that_fills_its_page_exactly_is_done() {
    const TRIES: usize = 20;
    let address = start().await;
    for total in [2000, 2048, 4096] {
        let mut done_at_once = false;
        for _ in 0..TRIES {
            let page = run(address, &format!("SELECT range AS n FROM range({total})"), total).await;
            assert_eq!(rows(&page), total);
            if page.header("x-done") == "true" {
                done_at_once = true;
                break;
            }
            let id = page.header("x-result-id");
            let next = request(address, "GET", &format!("/api/results/{id}?rows={total}"), None).await;
            assert_eq!(rows(&next), 0, "{total} rows");
            assert_eq!(next.header("x-done"), "true", "{total} rows");
        }
        assert!(
            done_at_once,
            "{total} rows: never done with the first page in {TRIES} runs"
        );
    }
}
