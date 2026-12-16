//! `Connection::query_stream` / `execute_stream`: a result handed over a chunk at a time while the query runs
//! (`StreamQueryResult`).

use pintaildb::{Connection, Database, ErrorKind, LogicalType, StreamItem, Value};
use std::time::{Duration, Instant};

/// What a stream gave: the columns it announced (each time it did) and its rows as text.
#[derive(Debug, Default)]
struct Streamed {
    columns: Vec<(Vec<String>, Vec<LogicalType>)>,
    chunks: usize,
    rows: Vec<Vec<String>>,
}

impl Streamed {
    fn take(&mut self, item: StreamItem) {
        match item {
            StreamItem::Columns { names, types } => {
                assert!(self.rows.is_empty(), "the columns come before the rows");
                self.columns.push((names, types));
            }
            StreamItem::Chunk(chunk) => {
                assert!(!chunk.is_empty(), "a stream gives no empty chunks");
                self.chunks += 1;
                for row in 0..chunk.len() {
                    self.rows.push(
                        (0..chunk.column_count())
                            .map(|column| text(&chunk.get_value(column, row)))
                            .collect(),
                    );
                }
            }
        }
    }
}

fn text(value: &Value) -> String {
    if value.is_null() {
        "NULL".to_string()
    } else {
        value.try_to_string().unwrap()
    }
}

fn stream(connection: &mut Connection, sql: &str) -> Streamed {
    let mut streamed = Streamed::default();
    connection
        .query_stream(sql, |item| {
            streamed.take(item);
            Ok(())
        })
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    streamed
}

fn gathered(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| text(&result.value(column, row)))
                .collect()
        })
        .collect()
}

fn connect(threads: usize) -> (Database, Connection) {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query(&format!("SET threads = {threads}")).unwrap();
    (database, connection)
}

#[test]
fn a_select_streams_its_columns_then_its_rows_in_order() {
    for threads in [1, 4] {
        let (_database, mut connection) = connect(threads);
        let sql = "SELECT i, i * 2 AS twice FROM range(300000) t(i)";
        let streamed = stream(&mut connection, sql);
        assert_eq!(streamed.columns.len(), 1, "threads = {threads}");
        let (names, types) = &streamed.columns[0];
        assert_eq!(names, &["i", "twice"]);
        assert_eq!(types, &[LogicalType::BIGINT, LogicalType::BIGINT]);
        assert!(streamed.chunks > 1, "more than one chunk");
        assert_eq!(streamed.rows, gathered(&mut connection, sql), "threads = {threads}");
    }
}

#[test]
fn a_parallel_query_streams_the_order_one_thread_gives() {
    let (_database, mut connection) = connect(4);
    connection
        .query("CREATE TABLE t AS SELECT i, i % 97 AS g FROM range(500000) r(i)")
        .unwrap();
    for sql in [
        "SELECT i, g FROM t WHERE g < 50",
        "SELECT g, count(*), sum(i) FROM t GROUP BY g ORDER BY g",
        "SELECT a.i FROM t a JOIN t b ON a.i = b.i WHERE a.g = 3 ORDER BY a.i DESC LIMIT 1000",
    ] {
        let streamed = stream(&mut connection, sql);
        assert_eq!(streamed.rows, gathered(&mut connection, sql), "{sql}");
    }
}

#[test]
fn only_the_last_statement_is_given() {
    let (_database, mut connection) = connect(2);
    let streamed = stream(
        &mut connection,
        "CREATE TABLE t AS SELECT * FROM range(5) r(i); SELECT 42 AS answer; SELECT i FROM t ORDER BY i",
    );
    assert_eq!(streamed.columns.len(), 1);
    assert_eq!(streamed.columns[0].0, ["i"]);
    assert_eq!(streamed.rows, [["0"], ["1"], ["2"], ["3"], ["4"]]);
}

#[test]
fn a_statement_that_is_not_a_query_gives_its_gathered_result() {
    let (_database, mut connection) = connect(2);
    connection.query("CREATE TABLE t (i INTEGER)").unwrap();
    let streamed = stream(&mut connection, "INSERT INTO t SELECT * FROM range(7)");
    assert_eq!(streamed.columns.len(), 1);
    assert_eq!(streamed.columns[0].0, ["Count"]);
    assert_eq!(streamed.rows, [["7"]]);
    let streamed = stream(&mut connection, "CREATE TABLE u (j INTEGER)");
    assert_eq!(streamed.columns.len(), 1);
    assert!(streamed.rows.is_empty());
}

#[test]
fn an_empty_result_gives_its_columns_and_no_rows() {
    let (_database, mut connection) = connect(4);
    let streamed = stream(&mut connection, "SELECT i AS x FROM range(1000) t(i) WHERE i < 0");
    assert_eq!(streamed.columns.len(), 1);
    assert_eq!(streamed.columns[0].0, ["x"]);
    assert!(streamed.rows.is_empty());
}

#[test]
fn a_prepared_statement_streams() {
    let (_database, mut connection) = connect(4);
    let statement = connection
        .prepare("SELECT i FROM range(100000) t(i) WHERE i % $1 = 0")
        .unwrap();
    let mut streamed = Streamed::default();
    connection
        .execute_stream(&statement, &[Value::bigint(1000)], |item| {
            streamed.take(item);
            Ok(())
        })
        .unwrap();
    assert_eq!(streamed.columns.len(), 1);
    let expected: Vec<Vec<String>> = (0..100).map(|i| vec![(i * 1000).to_string()]).collect();
    assert_eq!(streamed.rows, expected);
}

#[test]
fn an_error_from_the_reader_stops_the_query() {
    let (_database, mut connection) = connect(4);
    // a query that would run for hours if nothing stopped it
    let sql = "SELECT i FROM range(1000000000000) t(i)";
    let started = Instant::now();
    let mut chunks = 0;
    let error = connection
        .query_stream(sql, |item| {
            if let StreamItem::Chunk(_) = item {
                chunks += 1;
                if chunks == 3 {
                    return Err(pintaildb::Error::new(ErrorKind::Interrupt, "enough rows"));
                }
            }
            Ok(())
        })
        .expect_err("the reader stopped");
    assert!(error.to_string().contains("enough rows"), "{error}");
    assert_eq!(chunks, 3);
    assert!(started.elapsed() < Duration::from_secs(30));
    // the connection goes on
    assert_eq!(gathered(&mut connection, "SELECT 1 + 1"), [["2"]]);
}

#[test]
fn a_reader_that_stops_leaves_its_transaction_going() {
    let (_database, mut connection) = connect(4);
    connection
        .query("CREATE TABLE t (x INTEGER); BEGIN; INSERT INTO t VALUES (1)")
        .unwrap();
    let mut chunks = 0;
    connection
        .query_stream("SELECT i FROM range(1000000000000) t(i)", |item| {
            if let StreamItem::Chunk(_) = item {
                chunks += 1;
                if chunks == 2 {
                    return Err(pintaildb::Error::new(ErrorKind::Interrupt, "closed"));
                }
            }
            Ok(())
        })
        .expect_err("the reader stopped");
    // closing a result is not a failed statement (C++ `CleanupInternal` with `invalidate_transaction = false`)
    assert_eq!(gathered(&mut connection, "SELECT count(*) FROM t"), [["1"]]);
    connection.query("INSERT INTO t VALUES (2); COMMIT").unwrap();
    assert_eq!(gathered(&mut connection, "SELECT sum(x) FROM t"), [["3"]]);
    // an error of the query itself still ends the transaction
    connection.query("BEGIN").unwrap();
    let failed = connection.query_stream("SELECT 1 / 0 = x::VARCHAR::INTEGER FROM (SELECT 'a' AS x)", |_| Ok(()));
    assert!(failed.is_err());
    assert!(connection.query("SELECT 1").is_err());
    connection.query("ROLLBACK").unwrap();
}

#[test]
fn an_error_of_the_query_ends_the_stream_with_it() {
    let (_database, mut connection) = connect(4);
    let sql = "SELECT CASE WHEN i = 200000 THEN error('boom') ELSE i END FROM range(400000) t(i)";
    let mut rows = 0;
    let error = connection
        .query_stream(sql, |item| {
            if let StreamItem::Chunk(chunk) = item {
                rows += chunk.len();
            }
            Ok(())
        })
        .expect_err("the query fails");
    assert!(error.to_string().contains("boom"), "{error}");
    assert!(rows < 400000);
    assert_eq!(gathered(&mut connection, "SELECT 3"), [["3"]]);
}

#[test]
fn a_slow_reader_holds_the_query_back() {
    let (_database, mut connection) = connect(4);
    // the reader sleeps on every chunk; the stream only buffers a few, so the query can't run ahead of it and
    // gather the whole result
    let mut chunks = 0;
    connection
        .query_stream("SELECT i FROM range(50000) t(i)", |item| {
            if let StreamItem::Chunk(_) = item {
                chunks += 1;
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(())
        })
        .unwrap();
    assert!(chunks > pintaildb::STREAM_BUFFER_CHUNKS);
}

#[test]
fn a_streaming_query_can_be_interrupted() {
    let (_database, mut connection) = connect(4);
    let handle = connection.interrupt_handle();
    let error = connection
        .query_stream("SELECT i FROM range(1000000000000) t(i)", |item| {
            if let StreamItem::Chunk(_) = item {
                handle.interrupt();
            }
            Ok(())
        })
        .expect_err("interrupted");
    assert_eq!(error.kind, ErrorKind::Interrupt);
    assert!(error.to_string().contains("Interrupted!"), "{error}");
}

/// Two streams of `range` at once, whose reader reads neither while it waits for the second one's first chunk (as
/// Python's `execute` of two cursors does): the first stream, its buffer full, must not hold the threads the second
/// one needs.
#[test]
fn a_stream_whose_reader_waits_leaves_the_threads_to_another() {
    const BIG: &str = "SELECT i, i * 2 AS j FROM range(5000000) t(i)";
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).max(2);
    let database = Database::open_in_memory().unwrap();
    let (second_started, wait_for_second) = std::sync::mpsc::channel::<()>();
    let first = {
        let mut connection = database.connect().unwrap();
        connection.query(&format!("SET threads = {threads}")).unwrap();
        std::thread::spawn(move || {
            let mut waited = false;
            let mut rows = 0;
            connection.query_stream(BIG, |item| {
                if let StreamItem::Chunk(chunk) = item {
                    rows += chunk.len();
                    if !waited {
                        // the reader reads no more of this stream until the other one gave its first chunk
                        waited = true;
                        wait_for_second.recv_timeout(Duration::from_secs(60)).map_err(|_| {
                            pintaildb::Error::new(ErrorKind::Interrupt, "the second stream never started")
                        })?;
                    }
                }
                Ok(())
            })?;
            Ok::<usize, pintaildb::Error>(rows)
        })
    };
    let mut connection = database.connect().unwrap();
    connection.query(&format!("SET threads = {threads}")).unwrap();
    // let the first stream fill its buffer and keep its threads busy first
    std::thread::sleep(Duration::from_millis(200));
    let mut signal = Some(second_started);
    let mut rows = 0;
    connection
        .query_stream(BIG, |item| {
            if let StreamItem::Chunk(chunk) = item {
                rows += chunk.len();
                if let Some(signal) = signal.take() {
                    let _ = signal.send(());
                }
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(rows, 5_000_000);
    assert_eq!(first.join().unwrap().expect("the first stream finishes"), 5_000_000);
}
