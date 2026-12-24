//! `sum` and `avg` of DOUBLEs add exactly: they give the same bits whatever the order of the rows, the number of threads and
//! whether states are written to files, with GROUP BY, without and over the frames of windows, and the double nearest to the sum of the values, each cut off below 2^-63 of the largest.

use pintaildb::{Connection, Database};
use pintaildb_core::execution::exchange::forced::with_forced_partitions;
use pintaildb_core::execution::exchange::workers::Workers;
use std::sync::Arc;

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn one(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.value(0, 0).try_to_string().unwrap()
}

/// `d` of many sizes and both signs, with NULLs, whose plain sums differ by the order they are added in.
const ROWS: &str = "SELECT i, i % 7 AS few, i * 7919 % 50000 AS many, \
     CASE WHEN i % 11 = 0 THEN NULL \
          ELSE (i * 7919 % 100003 - 50000) / 7.0 * pow(10.0, (i % 13) - 6) END AS d \
     FROM range(150000) r(i)";

/// The results of all groups in one number, which the last bit of any of them changes.
fn all_groups(by: &str, from: &str) -> String {
    match by {
        "" => format!("SELECT hash(sum(d), avg(d), sum(d) FILTER (i % 3 = 0)) FROM {from}"),
        _ => format!(
            "SELECT sum(hash(g, a, b, c)) FROM (SELECT {by} AS g, sum(d) AS a, avg(d) AS b, \
             sum(d) FILTER (i % 3 = 0) AS c FROM {from} GROUP BY {by})"
        ),
    }
}

#[test]
fn any_order_and_any_threads_give_the_same_bits() {
    let directory = std::env::temp_dir().join(format!("pintail-exact-sums-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    let c = &mut connection;
    run(c, &format!("SET temp_directory = '{}'", directory.display()));
    run(c, &format!("CREATE TABLE up AS {ROWS}"));
    run(c, "CREATE TABLE mixed AS SELECT * FROM up ORDER BY hash(i)");
    for by in ["", "few", "many"] {
        run(c, "SET threads = 1");
        let expected = one(c, &all_groups(by, "up"));
        for from in ["up", "mixed"] {
            for (limit, threads) in [("", 1), ("", 4), ("", 16), ("16MB", 1), ("16MB", 4)] {
                match limit {
                    "" => run(c, "RESET memory_limit"),
                    limit => run(c, &format!("SET memory_limit = '{limit}'")),
                }
                run(c, &format!("SET threads = {threads}"));
                let given = one(c, &all_groups(by, from));
                assert_eq!(
                    given, expected,
                    "by '{by}' from {from}, {threads} threads, limit '{limit}'"
                );
            }
        }
        run(c, "RESET memory_limit");
    }
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn sums_keep_what_is_far_below_the_largest_value() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    let c = &mut connection;
    for (values, sum) in [
        // the ones are lost when added to 1e16 one by one
        ("(1e16), (1.0), (1.0), (-1e16)", "2.0"),
        ("(1e18), (1.5), (-1e18)", "1.5"),
        // but not what is further below: a sum keeps 96 bits
        ("(1e300), (1.5), (-1e300)", "0.0"),
        ("(0.1), (0.2), (0.3), (-0.3), (-0.2), (-0.1)", "0.0"),
        ("(1.0), (NULL), (2.5)", "3.5"),
        ("(1e308), (1e308), (-1e308)", "1e+308"),
        ("('inf'::DOUBLE), (1.0)", "inf"),
        ("('inf'::DOUBLE), ('-inf'::DOUBLE)", "nan"),
        ("(NULL::DOUBLE)", "NULL"),
    ] {
        for grouped in ["", " GROUP BY 1 = 1"] {
            let sql = format!("SELECT coalesce(sum(d::DOUBLE)::VARCHAR, 'NULL') FROM (VALUES {values}) t(d){grouped}");
            assert_eq!(one(c, &sql), sum, "{sql}");
        }
    }
}

#[test]
fn windows_give_the_same_bits_as_groups() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    let c = &mut connection;
    // `e` with values that aren't finite, which come into frames and leave them
    run(
        c,
        &format!(
            "CREATE TABLE up AS SELECT *, CASE WHEN i % 1499 = 7 THEN 'inf'::DOUBLE WHEN i % 1999 = 9 THEN '-inf'::DOUBLE \
             WHEN i % 2503 = 3 THEN 'nan'::DOUBLE WHEN i % 5 = 1 THEN 0.0 ELSE d END AS e FROM ({ROWS}) WHERE i < 6000"
        ),
    );
    run(c, "CREATE TABLE mixed AS SELECT * FROM up ORDER BY hash(i)");
    let frames = [
        // of whole partitions, growing, sliding, going back and with a hole
        ("PARTITION BY few", "u.few = t.few"),
        ("PARTITION BY few ORDER BY i", "u.few = t.few AND u.i <= t.i"),
        (
            "ORDER BY i ROWS BETWEEN 40 PRECEDING AND 25 FOLLOWING",
            "u.i BETWEEN t.i - 40 AND t.i + 25",
        ),
        (
            "ORDER BY i ROWS BETWEEN 3 PRECEDING AND CURRENT ROW",
            "u.i BETWEEN t.i - 3 AND t.i",
        ),
        (
            "PARTITION BY few ORDER BY i RANGE BETWEEN 200 PRECEDING AND 100 PRECEDING",
            "u.few = t.few AND u.i BETWEEN t.i - 200 AND t.i - 100",
        ),
        (
            "ORDER BY i ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING",
            "u.i >= t.i",
        ),
        (
            "ORDER BY i ROWS BETWEEN 300 PRECEDING AND 300 FOLLOWING EXCLUDE CURRENT ROW",
            "u.i BETWEEN t.i - 300 AND t.i + 300 AND u.i <> t.i",
        ),
    ];
    for ((over, joined), column) in frames.into_iter().flat_map(|frame| [(frame, "d"), (frame, "e")]) {
        for (before, after) in [("", ""), ("", " ORDER BY hash(i)"), ("DISTINCT ", "")] {
            // some of the rows, each with the rows of its frame as a group
            let grouped = format!(
                "SELECT sum(hash(i, a, b)) FROM (SELECT t.i AS i, sum({before}u.{column}) AS a, avg({before}u.{column}) AS b \
             FROM up t LEFT JOIN up u ON {joined} WHERE t.i % 97 = 0 GROUP BY t.i)"
            );
            let expected = one(c, &grouped);
            let argument = format!("{before}{column}{after}");
            // all values are different, but for the zeros
            let windows = |from: &str| {
                format!(
                    "SELECT sum(hash(i, a, b)) FROM (SELECT i, sum({argument}) OVER w AS a, \
                     avg({argument}) OVER w AS b FROM {from} WINDOW w AS ({over})) WHERE i % 97 = 0"
                )
            };
            for from in ["up", "mixed"] {
                for threads in [1, 4] {
                    run(c, &format!("SET threads = {threads}"));
                    let given = one(c, &windows(from));
                    assert_eq!(
                        given, expected,
                        "{argument} over ({over}) from {from}, {threads} threads"
                    );
                }
            }
        }
    }
}

/// Threads share tables of many groups when there are few rows for each, and else have states for all groups each.
#[test]
fn shared_tables_give_the_same_bits() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    let c = &mut connection;
    let rows = ROWS
        .replace("150000", "900000")
        .replace("% 50000 AS many", "% 300007 AS many");
    run(c, &format!("CREATE TABLE t AS {rows}"));
    let query = "SELECT sum(hash(many, a, b, c)), count(*) FROM \
                 (SELECT many, sum(d) AS a, avg(d) AS b, count(d) AS c FROM t GROUP BY many)";
    run(c, "SET threads = 1");
    let expected = one(c, query);
    for threads in [2, 4, 16] {
        run(c, &format!("SET threads = {threads}"));
        assert_eq!(one(c, query), expected, "{threads} threads");
    }
}

/// Fragments give their results as rounded DOUBLEs, so the plan must not split a sum of them into sums of sums.
#[test]
fn workers_give_the_same_bits() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    let c = &mut connection;
    run(c, &format!("CREATE TABLE t AS {ROWS}"));
    let workers = Arc::new(db.local_workers(2, 2));
    for by in ["", "few", "many"] {
        // (with aggregates that are split, were they alone)
        let query = match by {
            "" => "SELECT hash(sum(d), avg(d), count(*), min(d)) FROM t".to_string(),
            _ => format!(
                "SELECT sum(hash(g, a, b, c, e)) FROM (SELECT {by} AS g, sum(d) AS a, avg(d) AS b, \
                 count(*) AS c, min(d) AS e FROM t GROUP BY {by})"
            ),
        };
        let expected = one(c, &query);
        for partitions in [2, 3, 7] {
            let forced = with_forced_partitions(Some(partitions), || one(c, &query));
            assert_eq!(forced, expected, "{partitions} partitions: {query}");
            let sent = workers.envelopes_sent();
            c.set_workers(Some(Arc::clone(&workers) as Arc<dyn Workers>));
            let spread = with_forced_partitions(Some(partitions), || one(c, &query));
            c.set_workers(None);
            assert_eq!(spread, expected, "{partitions} partitions on workers: {query}");
            assert!(
                by.is_empty() || workers.envelopes_sent() > sent,
                "the workers ran it: {query}"
            );
        }
    }
}
