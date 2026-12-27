//! Generated columns as groups, after the columns they read move or change, and what their definition may not have.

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
fn a_generated_column_is_the_group_of_its_expression() {
    let mut conn = connect(&[
        "CREATE TABLE t(x VARCHAR, g AS (lower(x)))",
        "INSERT INTO t VALUES ('A'), ('a'), ('B')",
    ]);
    for (sql, expected) in [
        ("SELECT g, count(*) FROM t GROUP BY lower(x) ORDER BY 1", "a|2, b|1"),
        (
            "SELECT lower(x), count(*) FROM t GROUP BY lower(x) HAVING g = 'a'",
            "a|2",
        ),
        ("SELECT count(*) FROM t GROUP BY x HAVING g = 'b'", "1"),
    ] {
        assert_eq!(rows(&mut conn, sql), expected, "{sql}");
    }
}

#[test]
fn dropping_a_column_keeps_the_generated_columns_after_it() {
    let mut conn = connect(&[
        "CREATE TABLE t(a INTEGER, b INTEGER, c INTEGER, d AS (c * 10))",
        "INSERT INTO t VALUES (1, 2, 3)",
        "ALTER TABLE t DROP COLUMN a",
        "INSERT INTO t VALUES (4, 5)",
    ]);
    assert_eq!(rows(&mut conn, "SELECT b, c, d FROM t ORDER BY b"), "2|3|30, 4|5|50");
    conn.query("UPDATE t SET c = 6 WHERE b = 4").unwrap();
    assert_eq!(rows(&mut conn, "SELECT b, c, d FROM t ORDER BY b"), "2|3|30, 4|6|60");
}

#[test]
fn an_update_checks_the_generated_columns() {
    let mut conn = connect(&[
        "CREATE TABLE t(x VARCHAR, y INTEGER, g INTEGER AS (x::INTEGER))",
        "INSERT INTO t VALUES ('1', 1), ('2', 2)",
    ]);
    assert!(error(&mut conn, "UPDATE t SET x = 'no' WHERE y = 2").contains("generated column"));
    conn.query("UPDATE t SET x = '3' WHERE y = 2").unwrap();
    assert_eq!(rows(&mut conn, "SELECT x, g FROM t ORDER BY y"), "1|1, 3|3");
}

#[test]
fn a_stored_expression_has_no_positions() {
    let mut conn = connect(&[
        "CREATE TABLE t(a INTEGER)",
        "CREATE MACRO latest() AS (SELECT max(a) FROM t)",
    ]);
    for sql in [
        "CREATE TABLE u(a INTEGER, b AS (#1))",
        "CREATE TABLE u(a INTEGER, b AS (1 + #1))",
        "CREATE TABLE u(a INTEGER, b INTEGER DEFAULT (#1))",
        "CREATE TABLE u(a INTEGER, CHECK (#1 > 0))",
        "ALTER TABLE t ALTER COLUMN a SET DEFAULT #1",
        "ALTER TABLE t ADD COLUMN c INTEGER DEFAULT (#1)",
    ] {
        let error = error(&mut conn, sql).to_lowercase();
        assert!(error.contains("positional reference"), "{sql}: {error}");
    }
    // nor a subquery, also one that a macro has
    let sql = "CREATE TABLE u(a INTEGER, b AS (latest()))";
    assert!(error(&mut conn, sql).contains("subquery"), "{sql}");
}
