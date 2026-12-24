//! Queries that compare texts with a collation and without one, in the same table and with each other: the key a
//! collation makes keeps the collation in its type, which must not change what they give.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap_or("NULL".into()))
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Queries and their results, which are those of version 0.2.1 and of the C++ baseline.
const QUERIES: &[(&str, &str)] = &[
    ("SELECT count(*), sum(n) FROM a JOIN b ON a.p = b.k", "18,39"),
    ("SELECT count(*), sum(n) FROM a JOIN b ON a.c = b.k", "18,39"),
    (
        "SELECT count(*), sum(n) FROM a JOIN b ON a.p = b.k::VARCHAR COLLATE \"binary\"",
        "10,23",
    ),
    ("SELECT n FROM b WHERE k = 'É3' ORDER BY n", "3 4"),
    ("SELECT n FROM b WHERE k IN ('B1', 'e3') ORDER BY n", "1"),
    ("SELECT count(*) FROM a WHERE p = 'b1'", "3"),
    ("SELECT count(*) FROM (SELECT c FROM a GROUP BY c)", "14"),
    ("SELECT count(*) FROM (SELECT c, p FROM a GROUP BY c, p)", "21"),
    ("SELECT count(*) FROM (SELECT DISTINCT c FROM a)", "14"),
    ("SELECT count(*) FROM (SELECT DISTINCT p FROM a)", "21"),
    ("SELECT count(DISTINCT c), count(DISTINCT p) FROM a", "14,21"),
    (
        "SELECT i FROM a ORDER BY c, p, i LIMIT 12",
        "14 28 56 7 35 49 8 22 50 1 29 43",
    ),
    (
        "SELECT i FROM a ORDER BY p COLLATE NOCASE.NOACCENT, i LIMIT 12",
        "7 14 28 35 49 56 1 8 22 29 43 50",
    ),
    (
        "SELECT lower(min(c)), min(p), lower(max(c)), max(p) FROM a",
        "b0,B0,é6,É6",
    ),
    (
        "SELECT arg_min(i, c), arg_max(i, p) FROM a WHERE i > 2 AND i < 9",
        "7,6",
    ),
    ("SELECT count(*) FROM (SELECT c FROM a INTERSECT SELECT k FROM b)", "3"),
    ("SELECT count(*) FROM a WHERE c IN (SELECT k FROM b)", "15"),
    ("SELECT min(v), max(v), count(DISTINCT v) FROM a", "0,59,60"),
];

#[test]
fn collated_and_plain_keys_side_by_side() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in [
        "CREATE TABLE a AS \
           SELECT i, (CASE WHEN i % 3 = 0 THEN 'É' WHEN i % 2 = 0 THEN 'B' ELSE 'b' END) || (i % 7) AS p, \
             p COLLATE NOCASE AS c, i::VARIANT AS v \
           FROM range(60) r(i)",
        "CREATE TABLE b (k VARCHAR COLLATE NOCASE, n INTEGER)",
        "INSERT INTO b VALUES ('b1', 1), ('B2', 2), ('é3', 3), ('É3', 4), ('x', 5)",
    ] {
        rows(&mut c, sql);
    }
    for index in [false, true] {
        if index {
            rows(&mut c, "CREATE INDEX bk ON b(k)");
            rows(&mut c, "CREATE INDEX ap ON a(p)");
        }
        for (sql, expected) in QUERIES {
            assert_eq!(rows(&mut c, sql), *expected, "{sql}, with an index: {index}");
        }
    }
}
