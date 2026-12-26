//! Subqueries that stay expressions and run once, on several threads, while the threads of the query wait for their
//! result (`<> ANY` and the like; scalar ones, EXISTS and IN mostly become joins).

use pintaildb::{Connection, Database, InterruptHandle};
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

/// Runs `work` on a thread of its own, and fails the test when it hangs.
fn in_time<T: Send + 'static>(what: &str, work: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, finished) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || done.send(work()));
    match finished.recv_timeout(Duration::from_secs(120)) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => panic!("hangs: {what}"),
        Err(RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(handle.join().expect_err("it sent nothing"));
        }
    }
}

fn connect(threads: usize) -> Connection {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection.query(&format!("SET threads = {threads}")).unwrap();
    connection
}

fn value(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.value(0, 0).try_to_string().unwrap()
}

/// 0 to 4, by a grouping that runs on several threads.
const FEW: &str = "SELECT k FROM (SELECT i % 5 AS k, count(*) FROM range(500000) s(i) GROUP BY k) g";

#[test]
fn subqueries_on_several_threads_do_not_wait_for_themselves() {
    // a subquery inside a subquery
    let nested = format!("SELECT i % 5 FROM range(300000) t(i) WHERE i <> ANY ({FEW}) GROUP BY ALL");
    let queries = [
        (
            format!("SELECT count(*) FROM range(300000) r(i) WHERE i <> ANY ({FEW})"),
            "300000",
        ),
        (
            format!("SELECT count(*) FROM range(300000) r(i) WHERE i = ANY ({FEW}) OR i % 3 = 0"),
            "100003",
        ),
        (
            format!("SELECT count(*) FROM range(300000) r(i) WHERE i > ALL ({FEW})"),
            "299995",
        ),
        (
            format!(
                "SELECT sum(CASE WHEN i > ALL ({FEW}) AND i <> ANY ({FEW}) THEN 1 ELSE 0 END) FROM range(300000) r(i)"
            ),
            "299995",
        ),
        (
            format!("SELECT count(*) FROM range(300000) r(i) WHERE i <> ANY ({nested})"),
            "300000",
        ),
    ];
    for (query, expected) in queries {
        for threads in [2, 4, 8] {
            let sql = query.clone();
            let values = in_time(&query, move || {
                let mut connection = connect(threads);
                (0..5).map(|_| value(&mut connection, &sql)).collect::<Vec<_>>()
            });
            assert_eq!(values, [expected; 5], "{threads} threads: {query}");
        }
    }
}

/// Several queries at once, whose threads are the same ones.
#[test]
fn queries_at_once_do_not_wait_for_each_others_subqueries() {
    let counts = in_time("several connections", || {
        let database = Database::open_in_memory().unwrap();
        let handles: Vec<_> = (0..6)
            .map(|_| {
                let mut connection = database.connect().unwrap();
                std::thread::spawn(move || {
                    let sql = format!("SELECT count(*) FROM range(300000) r(i) WHERE i <> ANY ({FEW})");
                    (0..5).map(|_| value(&mut connection, &sql)).collect::<Vec<_>>()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect::<Vec<_>>()
    });
    assert_eq!(counts, vec![vec!["300000"; 5]; 6]);
}

/// A subquery that would run for hours, with the query's threads waiting for it.
const SLOW: &str = "SELECT count(*) FROM range(300000) r(i) WHERE i <> ANY (SELECT k FROM \
    (SELECT a % 5 AS k, count(*) FROM range(10000000) s(a), range(1000000) u(b) GROUP BY k) g)";

#[test]
fn an_interrupt_ends_such_a_query_while_the_subquery_runs() {
    let error = in_time("an interrupt", || {
        let mut connection = connect(4);
        let handle: InterruptHandle = connection.interrupt_handle();
        let interrupt = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            handle.interrupt();
        });
        let error = connection.query(SLOW).expect_err("interrupted").to_string();
        interrupt.join().unwrap();
        error
    });
    assert!(error.to_lowercase().contains("interrupt"), "{error}");
}

#[test]
fn the_time_limit_ends_such_a_query_while_the_subquery_runs() {
    let error = in_time("a time limit", || {
        let mut connection = connect(4);
        connection.query("SET max_execution_time = 500").unwrap();
        connection.query(SLOW).expect_err("over its time").to_string()
    });
    assert!(error.to_lowercase().contains("time"), "{error}");
}

/// Every comparison with ANY and ALL of a subquery that runs once gives what comparing with each of its rows gives, for
/// values that are NULL, equal, or beside all of the subquery's, and for no row, one, two that are equal, and NULLs.
#[test]
fn any_and_all_give_what_each_comparison_gives() {
    let mut connection = connect(4);
    let sets: &[(&str, &[&str])] = &[
        (
            "INTEGER",
            &[
                "(3)",
                "(3), (3)",
                "(2), (4)",
                "(2), (NULL), (4)",
                "(NULL)",
                "(3), (NULL)",
            ],
        ),
        (
            "DOUBLE",
            &["(3)", "('2.5'), ('nan')", "('-inf'), (NULL)", "('-0.0')", "('nan')"],
        ),
        ("VARCHAR", &["('3')", "('2'), ('30')", "(''), (NULL)", "('ä'), ('3')"]),
        ("DATE", &["('2026-01-03')", "('2026-01-01'), ('infinity'), (NULL)"]),
        ("DECIMAL(9, 2)", &["(3)", "(2.99), (3.01)", "(NULL), (3)"]),
    ];
    for (ty, sets) in sets {
        let probes = match *ty {
            "DATE" => "('2026-01-01'), ('2026-01-03'), ('2026-02-01'), ('infinity'), (NULL)",
            "VARCHAR" => "('2'), ('3'), ('30'), (''), ('ä'), ('z'), (NULL)",
            "DOUBLE" => "('2.5'), ('3'), ('4'), ('nan'), ('inf'), ('-inf'), ('0.0'), (NULL)",
            _ => "(1), (2), (3), (4), (5), (NULL)",
        };
        connection
            .query(&format!(
                "CREATE OR REPLACE TABLE x AS SELECT v::{ty} AS v FROM (VALUES {probes}) p(v), range(1000)"
            ))
            .unwrap();
        for set in *sets {
            connection
                .query(&format!(
                    "CREATE OR REPLACE TABLE s AS SELECT v::{ty} AS v FROM (VALUES {set}) s(v)"
                ))
                .unwrap();
            for op in ["=", "<>", "<", "<=", ">", ">="] {
                for (word, decides) in [("ANY", "true"), ("ALL", "false")] {
                    // the comparison inside a CASE stays an expression
                    let sql = format!(
                        "SELECT count(*) FROM (SELECT v, CASE WHEN true THEN v {op} {word} (SELECT v FROM s) END AS a, \
                           (SELECT CASE WHEN count(*) FILTER (WHERE (x.v {op} s.v) = {decides}) > 0 THEN {decides} \
                                   WHEN count(*) FILTER (WHERE (x.v {op} s.v) IS NULL) > 0 THEN NULL \
                                   ELSE NOT {decides} END FROM s) AS b FROM x) WHERE a IS DISTINCT FROM b"
                    );
                    assert_eq!(value(&mut connection, &sql), "0", "{ty}: {op} {word} of {set}");
                }
            }
        }
        let empty = "SELECT count(*) FROM x WHERE (v < ANY (SELECT v FROM s WHERE false)) IS NOT false \
                     OR (v <> ALL (SELECT v FROM s WHERE false)) IS NOT true";
        assert_eq!(value(&mut connection, empty), "0", "{ty}: nothing");
    }
    // rows compare column by column
    let rows = "SELECT string_agg(coalesce(a::VARCHAR, 'NULL'), ' ' ORDER BY i) FROM (SELECT i, \
                CASE WHEN true THEN (i, i + 1) <> ANY (SELECT * FROM (VALUES (1, 2), (1, 2)) t(a, b)) END AS a \
                FROM (VALUES (1), (2), (NULL)) v(i))";
    assert_eq!(value(&mut connection, rows), "false true NULL");
    // no rows ask for nothing, and an error in the subquery is that of the query
    let none = "SELECT count(*) FROM x WHERE false AND v <> ANY (SELECT error('ran')::DECIMAL(9, 2))";
    assert_eq!(value(&mut connection, none), "0");
    let error = connection
        .query("SELECT count(*) FROM x WHERE v <> ANY (SELECT error('ran')::DECIMAL(9, 2) FROM s)")
        .unwrap_err();
    assert!(error.to_string().contains("ran"), "{error}");
}
