//! Decimals cast to DOUBLE and to wider decimals on their integers, which must give what their text gives.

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
fn casts_of_decimals_are_those_of_their_text() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    rows(
        &mut connection,
        "CREATE TABLE t AS SELECT i, CASE WHEN i % 7 = 0 THEN NULL ELSE (i * 7919 % 19997 - 9998) END AS n FROM range(5000) r(i)",
    );
    // small values, and some past the 53 bits a DOUBLE holds
    for (ty, value) in [
        ("DECIMAL(4, 1)", "n / 100"),
        ("DECIMAL(9, 3)", "n"),
        ("DECIMAL(18, 2)", "n::HUGEINT * 987654321012"),
        (
            "DECIMAL(38, 2)",
            "n::HUGEINT * CASE WHEN i % 2 = 0 THEN 3 ELSE 1234567890123456789012345 END",
        ),
        ("DECIMAL(38, 30)", "n"),
    ] {
        rows(
            &mut connection,
            &format!("CREATE OR REPLACE TABLE d AS SELECT i, ({value})::{ty} AS d FROM t"),
        );
        for of in ["d", "d ORDER BY i DESC LIMIT 100", "d WHERE i % 3 = 1"] {
            let cast = |expression: &str| format!("SELECT {expression} FROM (SELECT i, d FROM {of}) ORDER BY i");
            let actual = rows(&mut connection, &cast("d::DOUBLE"));
            assert_eq!(actual, rows(&mut connection, &cast("d::VARCHAR::DOUBLE")), "{ty} {of}");
        }
    }
    for (from, to) in [
        ("INTEGER", "DECIMAL(26, 0)"),
        ("DECIMAL(7, 0)", "DECIMAL(26, 2)"),
        ("BIGINT", "DECIMAL(38, 4)"),
    ] {
        for of in ["t", "t WHERE i % 3 = 1"] {
            let cast = |through: &str| format!("SELECT n::{from}{through}::{to} FROM (SELECT * FROM {of}) ORDER BY i");
            let actual = rows(&mut connection, &cast(""));
            assert_eq!(actual, rows(&mut connection, &cast("::VARCHAR")), "{from} {to} {of}");
        }
    }
}

/// Groups of columns with NULLs of each kind of key, against a join of the same rows on `IS NOT DISTINCT FROM`.
#[test]
fn groups_with_nulls_hold_the_rows_that_do_not_differ() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    rows(
        &mut connection,
        "CREATE TABLE g AS SELECT i, CASE WHEN i % 3 = 0 THEN NULL ELSE i % 5 END AS a, \
         CASE WHEN i % 4 = 0 THEN NULL ELSE 'k' || (i % 6) END AS b, \
         CASE WHEN i % 5 = 0 THEN NULL ELSE 'a key too long to be inlined ' || (i % 7) END AS c, \
         CASE WHEN i % 2 = 0 THEN NULL ELSE i % 3 = 1 END AS d, \
         CASE WHEN i % 7 = 0 THEN NULL ELSE (i % 4)::DOUBLE END AS e FROM range(4000) r(i)",
    );
    let grouped = "SELECT min(i) AS first, count(*) AS n FROM g GROUP BY a, b, c, d, e ORDER BY first";
    let keys = "coalesce(a::VARCHAR, '-') || '|' || coalesce(b, '-') || '|' || coalesce(c, '-') || '|' || \
                coalesce(d::VARCHAR, '-') || '|' || coalesce(e::VARCHAR, '-')";
    let by_text = format!("SELECT min(i) AS first, count(*) AS n FROM g GROUP BY {keys} ORDER BY first");
    let actual = rows(&mut connection, grouped);
    assert!(actual.len() > 100);
    assert_eq!(actual, rows(&mut connection, &by_text));
}
