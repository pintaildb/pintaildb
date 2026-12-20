//! A UNION ALL below an aggregate: its branches go into the aggregate as they come, each a pipeline of its own. The
//! results are those of the same rows in a table.

use pintaildb::{Connection, Database, ErrorKind};
use std::sync::mpsc;
use std::time::Duration;

fn rows(conn: &mut Connection, sql: &str) -> Vec<String> {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let (rows, columns) = (result.row_count(), result.column_count());
    (0..rows)
        .map(|row| {
            let values: Vec<String> = (0..columns)
                .map(|column| {
                    let value = result.try_value(column, row).unwrap();
                    value.try_to_string().unwrap_or_else(|_| "NULL".to_string())
                })
                .collect();
            values.join("|")
        })
        .collect()
}

/// Branches of many rows, of few, of none and of one that stops early, with other names and NULLs.
const BRANCHES: &str = "SELECT 'a' AS s, i AS k, i % 7 AS g, i * 0.5 AS d FROM big \
     UNION ALL SELECT 'b', i + 50000, NULL, -i::DOUBLE FROM big WHERE i % 3 = 0 \
     UNION ALL SELECT 'none', i, 1, 0 FROM big WHERE i < 0 \
     UNION ALL SELECT 'c', 5, 5, 5 \
     UNION ALL (SELECT 'd', i, i % 5, 1 FROM big ORDER BY i LIMIT 10) \
     UNION ALL SELECT 'e', r.i, r.i % 2, 2 FROM small s RIGHT JOIN (SELECT i FROM big WHERE i < 3000) r ON r.i = s.i";

fn connect() -> Connection {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    conn.query("CREATE TABLE big AS SELECT i FROM range(300000) r(i)")
        .unwrap();
    conn.query("CREATE TABLE small AS SELECT i * 100 AS i FROM range(50) r(i)")
        .unwrap();
    conn.query(&format!("CREATE TABLE stored AS {BRANCHES}")).unwrap();
    conn
}

#[test]
fn aggregates_of_unions_are_those_of_the_stored_rows() {
    let mut conn = connect();
    let union = format!("({BRANCHES})");
    for threads in [1, 4] {
        conn.query(&format!("SET threads = {threads}")).unwrap();
        for query in [
            // without groups, by few and by many groups, texts and several columns
            "SELECT count(*), sum(k), min(s), max(d), count(g) FROM {t}",
            "SELECT g, count(*), sum(k), min(k), max(d) FROM {t} GROUP BY g ORDER BY g",
            "SELECT s, count(*), sum(k) FROM {t} GROUP BY s ORDER BY s",
            "SELECT count(*), sum(n), sum(total) FROM (SELECT k, count(*) AS n, sum(k) AS total FROM {t} GROUP BY k)",
            "SELECT count(*), sum(n) FROM (SELECT s, k, count(*) AS n FROM {t} GROUP BY s, k)",
            // filters, expressions and joins between the union and the aggregate
            "SELECT k % 10, count(*) FROM {t} WHERE k % 4 = 1 AND s <> 'c' GROUP BY 1 ORDER BY 1",
            "SELECT s, count(*), sum(small.i) FROM {t} JOIN small ON small.i = k GROUP BY s ORDER BY s",
            "SELECT count(*), count(small.i), count(k), sum(small.i) FROM {t} \
             RIGHT JOIN (SELECT i FROM small UNION ALL SELECT -1) small ON small.i = k",
            "SELECT count(*), count(x.i), count(k) FROM {t} FULL JOIN (SELECT -i AS i FROM small) x ON x.i = k",
            // aggregates that see their rows in order (a join's rows have none), DISTINCT ones and several grouping sets
            "SELECT s, first(k), last(k) FROM {t} WHERE s <> 'e' GROUP BY s ORDER BY s",
            "SELECT first(s), last(s), md5(string_agg(k::VARCHAR, ',')) FROM {t} WHERE k % 1000 = 5 AND s <> 'e'",
            "SELECT count(DISTINCT k), count(DISTINCT s) FROM {t}",
            "SELECT s, count(DISTINCT k) FROM {t} GROUP BY s ORDER BY s",
            "SELECT s, g, count(*) FROM {t} GROUP BY ROLLUP (s, g) ORDER BY ALL",
            // a LIMIT above the union, and one above the aggregate
            "SELECT count(*), sum(k) FROM (SELECT k FROM {t} LIMIT 120000)",
            "SELECT k, count(*) FROM {t} GROUP BY k ORDER BY k LIMIT 3",
            // unions of unions, and others that read the rows than an aggregate
            "SELECT count(*), sum(k) FROM (SELECT k FROM {t} UNION ALL SELECT k + 1 FROM {t} UNION ALL SELECT i FROM small)",
            "SELECT DISTINCT s FROM {t} ORDER BY s",
            "SELECT s, k FROM {t} ORDER BY k DESC, s LIMIT 5",
            "SELECT count(*) FROM (SELECT row_number() OVER (PARTITION BY s ORDER BY k) AS n FROM {t}) WHERE n = 1",
        ] {
            let expected = rows(&mut conn, &query.replace("{t}", "stored"));
            let got = rows(&mut conn, &query.replace("{t}", &union));
            assert_eq!(got, expected, "{threads} threads: {query}");
            assert!(!got.is_empty(), "{query}");
        }
    }
}

/// A sum of DOUBLEs depends on the order it adds them in: every run gives the same one.
#[test]
fn sums_of_doubles_do_not_change_from_run_to_run() {
    let mut conn = connect();
    conn.query("SET threads = 4").unwrap();
    let sql = "SELECT sum(x), avg(x) FROM (SELECT 1 / (i + 1) AS x FROM big UNION ALL SELECT i * 1e10 + 0.1 FROM big \
               UNION ALL SELECT sqrt(i) FROM big)";
    let first = rows(&mut conn, sql);
    for _ in 0..20 {
        assert_eq!(rows(&mut conn, sql), first);
    }
}

#[test]
fn branches_that_scan_one_cte() {
    let mut conn = connect();
    for threads in [1, 4] {
        conn.query(&format!("SET threads = {threads}")).unwrap();
        let sql = "WITH c AS MATERIALIZED (SELECT i, i % 11 AS g FROM big WHERE i % 2 = 0) \
                   SELECT count(*), sum(i), sum(g) FROM (SELECT i, g FROM c UNION ALL SELECT i + 1, 0 FROM big WHERE i < 10 \
                   UNION ALL SELECT i, 1 FROM c WHERE g = 3 UNION ALL SELECT c.i, d.g FROM c JOIN c d ON c.i = d.i)";
        let expected = "SELECT count(*), sum(i), sum(g) FROM (SELECT unnest([0, 1]) AS w, i, i % 11 AS g FROM big \
                        WHERE i % 2 = 0 UNION ALL SELECT 0, i + 1, 0 FROM big WHERE i < 10 \
                        UNION ALL SELECT 0, i, 1 FROM big WHERE i % 2 = 0 AND i % 11 = 3)";
        assert_eq!(rows(&mut conn, sql), rows(&mut conn, expected), "{threads} threads");
    }
}

/// The rows of the branches are not kept: they take more than the memory limit, and their groups take little.
#[test]
fn branches_larger_than_the_memory_limit() {
    let mut conn = connect();
    conn.query("SET threads = 4").unwrap();
    conn.query("SET memory_limit = '60MB'").unwrap();
    let branch = "SELECT i, i + 1 AS a, i + 2 AS b, i % 5 AS g FROM range(2000000) r(i)";
    let sql = format!(
        "SELECT g, count(*), sum(a + b) FROM ({branch} UNION ALL {branch} UNION ALL {branch}) GROUP BY g ORDER BY g"
    );
    let expected = format!("SELECT g, 3 * count(*), 3 * sum(a + b) FROM ({branch}) GROUP BY g ORDER BY g");
    assert_eq!(rows(&mut conn, &sql), rows(&mut conn, &expected));
    // rows of more than the 2 GiB that an operator keeps at most
    let wide = |text: &str| {
        let columns: Vec<String> = (0..20).map(|c| format!("'{text}{c}' AS c{c}")).collect();
        format!("SELECT {} FROM range(3600000)", columns.join(", "))
    };
    let read: Vec<String> = (0..20).map(|c| format!("min(c{c}) || max(c{c})")).collect();
    let sql = format!(
        "SELECT count(*), concat({}) FROM ({} UNION ALL {})",
        read.join(", "),
        wide("x"),
        wide("y")
    );
    let texts: String = (0..20).map(|c| format!("x{c}y{c}")).collect();
    assert_eq!(rows(&mut conn, &sql), [format!("7200000|{texts}")]);
    // as many groups as rows, which spill
    let sql = format!(
        "SELECT count(*), sum(n), sum(a) FROM (SELECT i, count(*) AS n, max(a) AS a FROM ({branch} UNION ALL {branch}) GROUP BY i)"
    );
    assert_eq!(rows(&mut conn, &sql), ["2000000|4000000|2000001000000"]);
}

/// An error in any branch ends the query with that error, and the connection goes on.
#[test]
fn an_error_in_one_branch() {
    let mut conn = connect();
    let good = "SELECT i AS x FROM big";
    let bad = "SELECT CASE WHEN i = 299999 THEN error('branch failed') ELSE i END FROM big";
    for threads in [1, 4] {
        conn.query(&format!("SET threads = {threads}")).unwrap();
        for branches in [[bad, good, good], [good, bad, good], [good, good, bad]] {
            let union = branches.join(" UNION ALL ");
            for sql in [
                format!("SELECT count(x), sum(x) FROM ({union})"),
                format!("SELECT x % 10, count(*) FROM ({union}) GROUP BY 1"),
            ] {
                let error = conn.query(&sql).map(|_| ()).expect_err(&sql);
                assert!(error.to_string().contains("branch failed"), "{error}");
                assert_eq!(rows(&mut conn, "SELECT count(*) FROM big"), ["300000"]);
            }
        }
    }
}

/// An interrupt ends the query in its first branch and in a later one, and the connection goes on.
#[test]
fn an_interrupt_in_any_branch() {
    let long = "SELECT i FROM range(1000000000000) t(i) WHERE i % 7 = 3";
    let short = "SELECT i FROM range(10) t(i)";
    for (first, second) in [(long, short), (short, long)] {
        let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
        // a broken interrupt fails the test with this deadline's message instead of hanging it
        conn.query("SET max_execution_time = 30000").unwrap();
        let handle = conn.interrupt_handle();
        let (send, done) = mpsc::channel();
        let sql = format!("SELECT i % 3, count(*) FROM ({first} UNION ALL {second}) GROUP BY 1");
        let worker = std::thread::spawn(move || {
            send.send(conn.query(&sql).map(|_| ())).unwrap();
            conn
        });
        // more than once, as the start of the query clears an interrupt that comes before it
        let result = loop {
            match done.recv_timeout(Duration::from_millis(50)) {
                Ok(result) => break result,
                Err(mpsc::RecvTimeoutError::Timeout) => handle.interrupt(),
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!("the query thread panicked"),
            }
        };
        let error = result.expect_err("the query was interrupted");
        assert_eq!(error.kind, ErrorKind::Interrupt, "{error}");
        assert!(error.to_string().contains("Interrupted!"), "{error}");
        let mut conn = worker.join().unwrap();
        assert_eq!(rows(&mut conn, "SELECT 42"), ["42"]);
    }
}
