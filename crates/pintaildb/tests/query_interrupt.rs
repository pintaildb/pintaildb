//! `Connection::Interrupt`: another thread stops the query a connection runs, through its interrupt handle.

use pintaildb::udf::*;
use pintaildb::{DataChunk, Database, ErrorKind, InterruptHandle, LogicalType, Result, Value};
use pintaildb_common::vector::Vector;
use std::sync::{Arc, mpsc};
use std::time::Duration;

/// A query that runs for minutes unless something stops it. The engine's own deadline stops it after 30 seconds, so a
/// broken interrupt fails the test with the deadline's message instead of hanging it.
const LONG_QUERY: &str = "SELECT count(*) FROM range(1000000000000) t(i) WHERE i % 7 = 3";

fn scalar(connection: &mut pintaildb::Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    result.value(0, 0).try_to_string().unwrap()
}

/// Interrupts through `handle` until the query on the other thread reports back. Interrupting more than once covers
/// an interrupt that lands before the query starts, which the start of its auto-commit transaction clears.
fn interrupt_until_done<T>(handle: &InterruptHandle, done: &mpsc::Receiver<T>) -> T {
    loop {
        handle.interrupt();
        match done.recv_timeout(Duration::from_millis(20)) {
            Ok(value) => return value,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => panic!("the query thread panicked"),
        }
    }
}

#[test]
fn interrupt_stops_a_running_query_and_the_connection_runs_the_next() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("SET max_execution_time = 30000").unwrap();
    let handle = connection.interrupt_handle();
    let (send, done) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let result = connection.query(LONG_QUERY).map(|_| ());
        send.send(result).unwrap();
        connection
    });
    let error = interrupt_until_done(&handle, &done).expect_err("the query was interrupted");
    let mut connection = worker.join().unwrap();
    assert_eq!(error.kind, ErrorKind::Interrupt);
    assert!(error.to_string().contains("Interrupted!"), "{error}");
    // the flag may be set again: the last interrupt can come between the end of the query and its report
    assert_eq!(scalar(&mut connection, "SELECT 42"), "42");
}

#[test]
fn interrupt_while_idle_does_not_stop_the_next_auto_commit_statement() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.interrupt_handle().interrupt();
    assert_eq!(scalar(&mut connection, "SELECT 1 + 1"), "2");
}

#[test]
fn interrupt_while_idle_in_a_transaction_stops_its_next_statement() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("BEGIN").unwrap();
    connection
        .query("CREATE TABLE t AS SELECT * FROM range(10) r(i)")
        .unwrap();
    let handle = connection.interrupt_handle();
    handle.interrupt();
    let error = connection
        .query("SELECT sum(i) FROM t")
        .expect_err("the pending interrupt stops the statement");
    assert_eq!(error.kind, ErrorKind::Interrupt);
    // the failed statement cleared the flag
    assert!(!handle.is_interrupted());
    connection.query("ROLLBACK").unwrap();
    assert_eq!(scalar(&mut connection, "SELECT 3"), "3");
}

/// A run's handle stops its statements though it was interrupted before they started; the connection's own handle, and
/// the statements after the run, are apart from it.
#[test]
fn an_interrupt_before_a_run_starts_stops_it_and_nothing_after_it() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("SET max_execution_time = 30000").unwrap();
    let run = InterruptHandle::new();
    run.interrupt();
    let error = connection
        .with_interrupt(&run, |connection| connection.query(LONG_QUERY).map(drop))
        .expect_err("the run was interrupted");
    assert_eq!(error.kind, ErrorKind::Interrupt);
    assert!(error.to_string().contains("Interrupted!"), "{error}");

    // an interrupt the run never saw stays with it, in a transaction too
    connection.query("BEGIN").unwrap();
    run.interrupt();
    assert_eq!(scalar(&mut connection, "SELECT count(*) FROM range(10000)"), "10000");
    connection.query("COMMIT").unwrap();

    // and the connection's own handle works as before once a run has ended, by a panic too
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        connection.with_interrupt(&run, |_| panic!("in a run"))
    }));
    assert!(panicked.is_err());
    connection.interrupt_handle().interrupt();
    assert_eq!(scalar(&mut connection, "SELECT 1 + 1"), "2");
}

#[test]
fn interrupt_stops_only_its_own_connection() {
    let database = Database::open_in_memory().unwrap();
    let mut first = database.connect().unwrap();
    let mut second = database.connect().unwrap();
    first.query("BEGIN").unwrap();
    first.interrupt_handle().interrupt();
    assert_eq!(scalar(&mut second, "SELECT count(*) FROM range(100000)"), "100000");
    assert!(first.query("SELECT 1").is_err());
}

/// Runs `sql` on another thread, interrupts it once it has run for a while, and returns how long it took to stop.
fn time_to_stop(sql: &'static str) -> Duration {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("SET max_execution_time = 30000").unwrap();
    let handle = connection.interrupt_handle();
    let (send, done) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let result = connection.query(sql).map(|_| ());
        send.send(result).unwrap();
    });
    // let the query get into its operators' loops before stopping it
    assert!(
        done.recv_timeout(Duration::from_millis(500)).is_err(),
        "{sql} ended before the interrupt"
    );
    let start = std::time::Instant::now();
    let error = interrupt_until_done(&handle, &done).expect_err("the query was interrupted");
    let elapsed = start.elapsed();
    worker.join().unwrap();
    assert_eq!(error.kind, ErrorKind::Interrupt);
    assert!(error.to_string().contains("Interrupted!"), "{sql}: {error}");
    elapsed
}

/// Operators that give many output chunks for one input chunk (`ClientContext::InterruptCheck` in their loops) stop
/// soon after the interrupt, not when the input chunk is done.
#[test]
fn interrupt_stops_joins_inside_their_loops() {
    let soon = Duration::from_millis(100);
    for (sql, limit) in [
        // a nested loop join: the condition is not an equality of the two sides
        (
            "SELECT count(*) FROM range(100000000) a(i), range(100000) b(j) WHERE a.i + b.j = 7",
            soon,
        ),
        // a cross product
        ("SELECT count(*) FROM range(100000000) a(i), range(100000) b(j)", soon),
        // a nested loop join with a comparison
        (
            "SELECT count(*) FROM range(100000000) a(i), range(100000) b(j) WHERE a.i < b.j - 200000",
            soon,
        ),
        // a correlated EXISTS: a delim join around a nested loop join. The delim join gathers the distinct keys of its
        // left side in one hash set, and nothing can interrupt the set while it grows: that takes about 0.5 s at 29
        // million keys in a release build, and up to 0.27 s at 0.5 million in a debug build on a busy machine. Freeing
        // what it gathered comes on top.
        (
            "SELECT count(*) FROM range(100000000) a(i) WHERE EXISTS (SELECT 1 FROM range(100000) b(j) WHERE a.i + b.j < 0)",
            Duration::from_secs(1),
        ),
    ] {
        let elapsed = time_to_stop(sql);
        eprintln!("{sql}: stopped in {elapsed:?}");
        assert!(elapsed < limit, "{sql} took {elapsed:?} to stop");
    }
}

/// A window operator does its work after its input is in, in one step no pipeline check reaches: a sort, then each
/// row's frame. It checks the query's interrupt as it goes, so the deadline (or Stop) ends it there. Each of these goes
/// through 100,000 rows or so for each of 200,000, which no index spares it: far longer than the deadline.
#[test]
fn a_window_stops_while_it_works_out_its_frames() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query("CREATE TABLE t AS SELECT range AS i FROM range(200000)")
        .unwrap();
    const WIDE: &str = "ORDER BY i ROWS BETWEEN 100000 PRECEDING AND 100000 FOLLOWING";
    // a wide frame after each of one row
    const JUMPS: &str = "ORDER BY i ROWS BETWEEN CASE WHEN i % 2 = 0 THEN 100000 ELSE 0 END PRECEDING AND CURRENT ROW";
    let windows = [
        // row by row; the first two go through all rows of a frame again for its result, though it has one more than
        // the frame before
        format!("skewness(i) OVER ({WIDE})"),
        format!("kurtosis(i) OVER ({WIDE})"),
        format!("sum(DISTINCT i::DOUBLE) OVER ({WIDE} EXCLUDE CURRENT ROW)"),
        // rows that enter and leave
        format!("mode(i % 10) OVER ({JUMPS})"),
        format!("count(DISTINCT i % 10) OVER ({JUMPS} EXCLUDE CURRENT ROW)"),
        // rows that FILTER leaves out are gone through too
        format!("len(list(i) FILTER (i < 0) OVER ({WIDE}))"),
        format!("len(string_agg(i::VARCHAR, ',') FILTER (i < 0) OVER ({WIDE}))"),
        format!("skewness(i) FILTER (i < 0) OVER ({WIDE})"),
        // a row that is far, or not there
        "lag(CASE WHEN i < 0 THEN i END IGNORE NULLS) OVER (ORDER BY i)".to_string(),
        "lag(i, 100000) OVER (ORDER BY i)".to_string(),
        "fill(CASE WHEN i < 0 THEN i END) OVER (ORDER BY i)".to_string(),
    ];
    for threads in [1, 8] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        connection.query("SET max_execution_time = 300").unwrap();
        for window in &windows {
            let started = std::time::Instant::now();
            let error = connection
                .query(&format!("SELECT max(x) FROM (SELECT {window} AS x FROM t)"))
                .expect_err(window);
            let elapsed = started.elapsed();
            eprintln!("{window} on {threads} threads: stopped after {elapsed:?}");
            assert_eq!(error.kind, ErrorKind::Interrupt, "{window}: {error}");
            assert!(elapsed < Duration::from_secs(2), "{window} stopped after {elapsed:?}");
        }
        connection.query("RESET max_execution_time").unwrap();
    }
}

/// An aggregate that takes 2 ms for each result, whatever it is of.
struct SlowResult;

impl AggregateUdf for SlowResult {
    fn new_state(&self) -> Result<UdfState> {
        Ok(Box::new(()))
    }
    fn update(&self, _: &DataChunk, _: &mut [&mut UdfState], _: &[usize]) -> Result<()> {
        Ok(())
    }
    fn combine(&self, _: &mut [&mut UdfState], _: &mut [&mut UdfState]) -> Result<()> {
        Ok(())
    }
    fn finalize(&self, states: &mut [&mut UdfState], result: &mut Vector) -> Result<()> {
        for row in 0..states.len() {
            std::thread::sleep(Duration::from_millis(2));
            result.set_value(row, &Value::bigint(0))?;
        }
        Ok(())
    }
}

/// How long the result of a user-defined aggregate takes is not known, so a window stops between any two of them:
/// 2,048, a vector's, take 4 seconds here.
#[test]
fn a_window_stops_between_the_results_of_a_user_defined_aggregate() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let of = vec![LogicalType::BIGINT];
    let function = user_aggregate_function("slow_result", of, LogicalType::BIGINT, Arc::new(SlowResult));
    connection
        .register_aggregate_functions(user_aggregate_set("slow_result", vec![function]))
        .unwrap();
    connection.query("SET max_execution_time = 300").unwrap();
    // the window operator, and the one that streams
    for order in ["ORDER BY i", "ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW"] {
        let started = std::time::Instant::now();
        let error = connection
            .query(&format!(
                "SELECT max(x) FROM (SELECT slow_result(i) OVER ({order}) AS x FROM range(10000) t(i))"
            ))
            .expect_err(order);
        let elapsed = started.elapsed();
        eprintln!("{order}: stopped after {elapsed:?}");
        assert_eq!(error.kind, ErrorKind::Interrupt, "{order}: {error}");
        assert!(elapsed < Duration::from_secs(2), "{order} stopped after {elapsed:?}");
    }
}

#[test]
fn a_pattern_with_many_ways_to_match_stops() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection.query("SET max_execution_time = 100").unwrap();
    // each row can be any of nine variables, and the condition reads which it was
    let error = connection
        .query(
            "SELECT count(*) FROM range(10) t(x) MATCH_RECOGNIZE (
               ORDER BY x MEASURES 1 AS m PATTERN ((A | B | C | D | E | F | G | H | I)* Z)
               DEFINE Z AS Z.x < avg(A.x) - avg(B.x))",
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Interrupt, "{error}");
}
