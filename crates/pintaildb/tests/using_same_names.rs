//! JOIN USING and NATURAL JOIN of tables with one name in different schemas.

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
fn a_using_column_is_that_of_both_tables() {
    let mut conn = connect(&[
        "CREATE SCHEMA a",
        "CREATE SCHEMA b",
        "CREATE TABLE a.t(k INTEGER, x INTEGER)",
        "CREATE TABLE b.t(k INTEGER, y INTEGER)",
        "INSERT INTO a.t VALUES (1, 10), (2, 20)",
        "INSERT INTO b.t VALUES (2, 200), (3, 300)",
    ]);
    for (sql, expected) in [
        ("SELECT * FROM a.t JOIN b.t USING (k)", "2|20|200"),
        ("SELECT * FROM a.t NATURAL JOIN b.t", "2|20|200"),
        (
            "SELECT * FROM a.t RIGHT JOIN b.t USING (k) ORDER BY k",
            "2|20|200, 3|NULL|300",
        ),
        (
            "SELECT k, x, y FROM a.t FULL JOIN b.t USING (k) ORDER BY k",
            "1|10|NULL, 2|20|200, 3|NULL|300",
        ),
        (
            "SELECT k, (SELECT k + 1) FROM a.t FULL JOIN b.t USING (k) ORDER BY k",
            "1|2, 2|3, 3|4",
        ),
        ("SELECT k FROM a.t LEFT JOIN b.t USING (k) ORDER BY k", "1, 2"),
    ] {
        assert_eq!(rows(&mut conn, sql), expected, "{sql}");
    }
}
