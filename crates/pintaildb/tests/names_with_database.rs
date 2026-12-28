//! Types and tables named with their database.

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
fn a_built_in_type_and_a_referenced_table_can_be_named_with_the_database() {
    let mut conn = connect(&[
        "ATTACH ':memory:' AS d",
        "CREATE TYPE d.number AS d.main.integer",
        "CREATE TABLE d.parent(i INTEGER PRIMARY KEY, j INTEGER REFERENCES d.parent(i))",
        "CREATE TABLE d.child(i INTEGER REFERENCES d.parent(i), n d.number)",
        "INSERT INTO d.parent VALUES (1, NULL)",
        "INSERT INTO d.parent VALUES (2, 1)",
        "INSERT INTO d.child VALUES (2, 3)",
    ]);
    assert_eq!(rows(&mut conn, "SELECT i, typeof(n) FROM d.child"), "2|INTEGER");
    assert!(error(&mut conn, "INSERT INTO d.child VALUES (5, 3)").contains("foreign key"));
    assert!(error(&mut conn, "INSERT INTO d.parent VALUES (5, 6)").contains("foreign key"));
    assert!(error(&mut conn, "SELECT 1::nowhere.main.integer").contains("does not exist"));
}
