//! In a filter, a part of an OR or AND sees only the rows that the parts before it left open, so a guard keeps a cast
//! from failing on its rows. What gives an error here and what does not is as in DuckDB 2.0.1.

use pintaildb::{Connection, Database};

/// `n` is a text that is a number, except in the 100 rows where `a` is 3.
fn connect() -> Connection {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection
        .query(
            "CREATE TABLE t AS SELECT i, i * 7 % 100 AS a, \
                 CASE WHEN i * 7 % 100 = 3 THEN 'none' ELSE (i % 10)::VARCHAR END AS n \
             FROM range(10000) r(i)",
        )
        .unwrap();
    connection
}

#[test]
fn a_guard_keeps_a_cast_from_failing() {
    let mut connection = connect();
    for (query, expected) in [
        ("SELECT count(*) FROM t WHERE a = 3 OR n::INTEGER = 4", 1100),
        ("SELECT count(*) FROM t WHERE a = 3 OR a = 5 OR n::INTEGER = 4", 1200),
        ("SELECT count(*) FROM t WHERE a = 3 OR n::INTEGER = 4 OR a = 5", 1200),
        ("SELECT count(*) FROM t WHERE a = 3 OR n::INTEGER IN (4, 5)", 2100),
        ("SELECT count(*) FROM t WHERE a = 3 OR n::INTEGER > 4", 5000),
        ("SELECT count(*) FROM t WHERE a IN (3, 5) OR n::INTEGER = 4", 1200),
        (
            "SELECT count(*) FROM t WHERE a IN (3, 5, 9, 11, 13, 15) OR n::INTEGER = 4",
            1600,
        ),
        ("SELECT count(*) FROM t WHERE a NOT IN (3, 5) AND n::INTEGER = 4", 1000),
        (
            "SELECT count(*) FROM t WHERE (a = 3 OR n::INTEGER = 4) AND i > 50",
            1094,
        ),
        ("SELECT count(*) FROM t WHERE a <> 3 AND n::INTEGER = 4", 1000),
        (
            "SELECT count(*) FROM t WHERE (a <> 3 AND n::INTEGER = 4) OR a = 9",
            1100,
        ),
        (
            "SELECT count(*) FROM t WHERE CASE WHEN a = 3 OR n::INTEGER = 4 THEN true ELSE false END",
            1100,
        ),
    ] {
        let result = connection.query(query).unwrap_or_else(|e| panic!("{query}: {e}"));
        let count = result.value(0, 0).try_to_string().unwrap();
        assert_eq!(count, expected.to_string(), "{query}");
    }
}

/// A guard after the cast comes too late, and an OR or AND as a value evaluates its parts for all rows.
#[test]
fn what_is_not_guarded_fails() {
    let mut connection = connect();
    for query in [
        "SELECT count(*) FROM t WHERE n::INTEGER = 4 OR a = 3",
        "SELECT count(*) FROM t WHERE n::INTEGER IN (4, 5)",
        "SELECT count(*) FROM t WHERE a = 5 OR n::INTEGER = 4",
        "SELECT count(*) FROM t WHERE a IN (5, 9) OR n::INTEGER = 4",
        "SELECT count(*) FROM t WHERE NOT (a = 3 OR n::INTEGER = 4)",
        "SELECT sum((a = 3 OR n::INTEGER = 4)::INTEGER) FROM t",
        "SELECT sum((a = 3 OR n::INTEGER > 4)::INTEGER) FROM t",
        "SELECT sum((a <> 3 AND n::INTEGER > 4)::INTEGER) FROM t",
    ] {
        let error = connection
            .query(query)
            .err()
            .unwrap_or_else(|| panic!("{query}: no error"));
        assert!(error.to_string().contains("'none' to INT32"), "{query}: {error}");
    }
}
