//! Macros whose body is an aggregate, called without a GROUP BY.

use pintaildb::{Connection, Database};

fn connect(setup: &[&str]) -> Connection {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in setup {
        conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    conn
}

/// The rows of `sql`, their values separated by `|` and the rows by `, `.
fn rows(conn: &mut Connection, sql: &str) -> String {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let text = |row: usize, column: usize| result.try_value(column, row).unwrap().try_to_string().unwrap();
    let row = |row: usize| {
        (0..result.names.len())
            .map(|c| text(row, c))
            .collect::<Vec<_>>()
            .join("|")
    };
    (0..result.row_count()).map(row).collect::<Vec<_>>().join(", ")
}

fn error(conn: &mut Connection, sql: &str) -> String {
    match conn.query(sql) {
        Ok(_) => panic!("{sql}: not refused"),
        Err(error) => error.to_string(),
    }
}

#[test]
fn a_macro_with_typed_parameters_can_aggregate_a_column() {
    let mut conn = connect(&[
        "CREATE TABLE t AS SELECT i, '{\"k\":' || i || '}' AS j FROM range(1, 4) r(i)",
        "CREATE MACRO total(x BIGINT) AS sum(x)",
        "CREATE MACRO scaled(x BIGINT, y BIGINT) AS sum(x) * y",
        "CREATE MACRO fields(x JSON) AS list(x -> 'k')",
    ]);
    assert_eq!(rows(&mut conn, "SELECT total(i), total(i + 1) FROM t"), "6|9");
    assert_eq!(rows(&mut conn, "SELECT fields(j::JSON) FROM t"), "[1, 2, 3]");
    assert_eq!(
        rows(&mut conn, "SELECT fields(j::JSON) OVER () FROM t LIMIT 1"),
        "[1, 2, 3]"
    );
    assert_eq!(
        rows(&mut conn, "SELECT i % 2 AS g, total(i) FROM t GROUP BY g ORDER BY g"),
        "0|2, 1|4"
    );
    // what the macro reads outside of its aggregate still has to be a group
    assert!(error(&mut conn, "SELECT scaled(i, i) FROM t").contains("GROUP BY"));
}
