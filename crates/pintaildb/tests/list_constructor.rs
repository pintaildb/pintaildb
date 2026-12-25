//! `[a, b, c]` and `array_value` over columns: the elements woven from the columns are what the columns hold.

use pintaildb::{Connection, Database};

fn one(conn: &mut Connection, sql: &str) -> String {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

#[test]
fn elements_are_the_columns() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    // more rows than a vector has, NULLs, long and short texts, and columns kept as dictionaries
    conn.query(
        "CREATE TABLE t AS SELECT i, CASE WHEN i % 7 != 0 THEN i * 3 END AS n, i / 4 AS d,
           CASE WHEN i % 5 != 0 THEN 'text ' || repeat('x', (i % 20)::INTEGER) END AS s, 'k' || (i % 3) AS k,
           [i, NULL] AS l, {'a': i, 'b': 'field ' || i} AS st, [i, i + 1]::BIGINT[2] AS arr
         FROM range(10000) r(i)",
    )
    .unwrap();
    for (a, b) in [
        ("i", "n"),
        ("d", "NULL"),
        ("s", "k"),
        ("k", "'a constant that is not inlined'"),
        ("l", "[n]"),
        ("st", "{'a': n, 'b': s}"),
        ("arr", "NULL"),
    ] {
        for list in [format!("[{a}, {b}, {a}]"), format!("array_value({a}, {b}, {a})")] {
            // all rows, and those a filter leaves
            for filter in ["true", "i % 3 = 1"] {
                let wrong = one(
                    &mut conn,
                    &format!(
                        "SELECT count(*) FROM (SELECT {list} AS x, * FROM t WHERE {filter}) WHERE len(x) != 3
                         OR x[1] IS DISTINCT FROM {a} OR x[2] IS DISTINCT FROM {b} OR x[3] IS DISTINCT FROM {a}"
                    ),
                );
                assert_eq!(wrong, "0", "{list} where {filter}");
            }
        }
    }
    assert_eq!(one(&mut conn, "SELECT sum(len([])) FROM t"), "0");
    assert_eq!(one(&mut conn, "SELECT max([i, n]) FROM t"), "[9999, 29997]");
    assert_eq!(one(&mut conn, "SELECT count(DISTINCT [1, NULL, 3]) FROM t"), "1");
    // elements of several types take the one they have in common
    assert_eq!(
        one(&mut conn, "SELECT max([i, 0.5, n]) FROM t"),
        "[9999.0, 0.5, 29997.0]"
    );
}
