//! The names of lambda parameters: before columns, schemas and databases, and unknown to window functions.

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
fn a_function_of_a_parameter_is_not_one_of_a_column_or_schema() {
    let mut conn = connect(&[
        "CREATE TABLE t(y INTEGER)",
        "INSERT INTO t VALUES (5)",
        "CREATE SCHEMA s1",
        "CREATE MACRO s1.plus_one(a) AS a + 1",
    ]);
    for (sql, expected) in [
        ("SELECT list_transform([-2], lambda y: y.abs()) FROM t", "[2]"),
        ("SELECT [y.abs() FOR y IN [-2]] FROM t", "[2]"),
        (
            "SELECT list_transform([[-2]], lambda y: list_transform(y, lambda z: z.abs())) FROM t",
            "[[2]]",
        ),
        ("SELECT list_transform([1], lambda z: y.abs() + z) FROM t", "[6]"),
        ("SELECT list_transform(['A'], lambda main: main.lower())", "[a]"),
        ("SELECT list_transform([-2], lambda s1: s1.abs())", "[2]"),
        // `s1` has this macro, and no `plus_one` is on the search path
        ("SELECT list_transform([1], lambda s1: s1.plus_one(s1))", "[2]"),
    ] {
        assert_eq!(rows(&mut conn, sql), expected, "{sql}");
    }
}

#[test]
fn a_window_function_does_not_see_lambda_parameters() {
    let mut conn = connect(&["CREATE TABLE t AS SELECT range AS i FROM range(3)"]);
    for window in [
        "sum(x) OVER ()",
        "lag(x) OVER (ORDER BY i)",
        "row_number() OVER (PARTITION BY x)",
        "row_number() OVER (ORDER BY x)",
        "sum(i) OVER (ORDER BY i ROWS BETWEEN x PRECEDING AND CURRENT ROW)",
        "count(*) FILTER (WHERE i > x) OVER ()",
        "list(i ORDER BY x) OVER ()",
    ] {
        let sql = format!("SELECT list_transform([1, 2], lambda x: {window}) FROM t");
        let error = error(&mut conn, &sql);
        assert!(
            error.contains("window functions cannot reference lambda parameters"),
            "{sql}: {error}"
        );
    }
    // the lambda may use what the window gives, and the window may have a lambda of its own
    let sql = "SELECT list_transform([1, 2], lambda x: sum(i) OVER () + x),
                      sum(list_transform([i], lambda y: y + 1)[1]) OVER () FROM t LIMIT 1";
    assert_eq!(rows(&mut conn, sql), "[4, 5]|6");
}
