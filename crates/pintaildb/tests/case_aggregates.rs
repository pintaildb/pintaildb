//! Aggregates of a CASE: `CASE WHEN c THEN x END` goes to them as the rows of `x` where `c` holds, and one condition
//! between columns and constants is written over the other branch. Both must give what the CASE gives when neither
//! applies, which a second condition that never holds sees to.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap_or("NULL".into()))
                .collect()
        })
        .collect()
}

#[test]
fn one_condition_gives_what_two_give() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    rows(
        &mut connection,
        "CREATE TABLE t AS SELECT i % 9 AS g, ['Sunday', 'Monday', 'Tuesday', NULL][i % 4 + 1] AS day, i % 100 AS n, \
           CASE WHEN i % 5 = 0 OR i % 9 = 3 THEN NULL ELSE (i * 17 % 1000)::INTEGER END AS v, \
           CASE WHEN i % 7 = 0 THEN NULL ELSE ((i * 13 % 500) / 4)::DECIMAL(7, 2) END AS price, \
           (i % 64)::DOUBLE / 4 AS d FROM range(9000) r(i)",
    );
    for condition in [
        "day = 'Sunday'",
        "n < 30",
        "n < 0",
        "n >= 0",
        "day <> 'Monday' AND n > 50",
        "g = 4",
    ] {
        for (value, zero) in [
            ("v", "0"),
            ("price", "0::DECIMAL(7, 2)"),
            ("d", "0.5::DOUBLE"),
            ("1", "0"),
        ] {
            for otherwise in ["NULL", zero, value] {
                for function in ["sum", "avg", "count", "min", "max", "first"] {
                    let query = |more: &str| {
                        let case = format!("CASE WHEN {condition} THEN {value} {more} ELSE {otherwise} END");
                        format!("{function}({case})")
                    };
                    let (one, two) = (query(""), query("WHEN random() > 2 THEN NULL"));
                    for (from, by) in [("SELECT", "FROM t"), ("SELECT g,", "FROM t GROUP BY g ORDER BY g")] {
                        let actual = rows(&mut connection, &format!("{from} {one} {by}"));
                        let expected = rows(&mut connection, &format!("{from} {two} {by}"));
                        assert_eq!(actual, expected, "{from} {one} {by}");
                    }
                }
            }
        }
    }
}

/// `min` and `max` of more groups than are compared as numbers, which compare keys: of columns and of constants, with
/// NULLs, against the first row of an order.
#[test]
fn extremes_of_many_groups() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    rows(
        &mut connection,
        "CREATE TABLE m AS SELECT i % 5000 AS g, i, \
           CASE WHEN i % 3 = 0 THEN NULL ELSE (i * 7919 % 10007 - 5000)::DECIMAL(38, 2) END AS d, \
           CASE WHEN i % 4 = 0 THEN NULL ELSE 'value ' || (i * 31 % 997) END AS s, \
           CASE WHEN i % 5 = 0 THEN NULL ELSE (TIME '00:00:00' + INTERVAL (i * 13 % 80000) SECOND)::TIMETZ END AS t \
           FROM range(40000) r(i)",
    );
    for column in ["d", "s", "t"] {
        for (function, order) in [("min", "ASC"), ("max", "DESC")] {
            let actual = rows(
                &mut connection,
                &format!("SELECT g, {function}({column}) FROM m GROUP BY g ORDER BY g"),
            );
            let expected = format!(
                "SELECT g, {column} FROM (SELECT g, {column}, row_number() OVER \
                 (PARTITION BY g ORDER BY {column} {order} NULLS LAST) AS n FROM m) WHERE n = 1 ORDER BY g"
            );
            assert_eq!(actual.len(), 5000);
            assert_eq!(actual, rows(&mut connection, &expected), "{function}({column})");
        }
    }
    let constants = "SELECT count(*) FROM (SELECT g, max(c) AS c, min(n) AS n FROM m, \
                     (SELECT max(d) AS c, NULL::DECIMAL(38, 2) AS n FROM m) GROUP BY g) \
                     WHERE c = (SELECT max(d) FROM m) AND n IS NULL";
    assert_eq!(rows(&mut connection, constants), [["5000"]]);
}
