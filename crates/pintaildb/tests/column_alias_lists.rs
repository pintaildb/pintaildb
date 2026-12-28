//! Column aliases of tables, and COLUMNS over stars of one table.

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

#[test]
fn a_column_whose_name_an_alias_takes_gets_another() {
    let mut conn = connect(&["CREATE TABLE a AS SELECT 42 AS i, 84 AS j"]);
    assert_eq!(rows(&mut conn, "SELECT j, j_1 FROM a t(j)"), "42|84");
    assert_eq!(rows(&mut conn, "SELECT x, j FROM a t(x)"), "42|84");
}

#[test]
fn columns_takes_the_columns_of_one_table() {
    let mut conn = connect(&[
        "CREATE TABLE a AS SELECT 42 AS i, 84 AS j",
        "CREATE TABLE b AS SELECT 1 AS i, 2 AS k",
    ]);
    assert_eq!(rows(&mut conn, "SELECT COLUMNS([x FOR x IN a.*]) FROM a, b"), "42|84");
    assert_eq!(
        rows(&mut conn, "SELECT COLUMNS([x FOR x IN (b.*) IF x <> 'i']) FROM a, b"),
        "2"
    );
}
