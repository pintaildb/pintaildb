//! ALTER TYPE names what the schema of the table has.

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
fn a_new_type_and_its_expression_are_those_of_the_tables_schema() {
    let mut conn = connect(&[
        "CREATE SCHEMA s",
        "CREATE TYPE s.mood AS ENUM ('sad', 'happy')",
        "CREATE MACRO s.twice(x) AS x * 2",
        "CREATE MACRO main.twice(x) AS x * 1000",
        "CREATE TABLE s.t(k INTEGER, m VARCHAR)",
        "INSERT INTO s.t VALUES (10, 'happy')",
        "ALTER TABLE s.t ALTER k TYPE BIGINT USING twice(k)",
        "ALTER TABLE s.t ALTER m TYPE mood USING m::mood",
    ]);
    let sql = "SELECT k, typeof(k), m, typeof(m) FROM s.t";
    assert_eq!(rows(&mut conn, sql), "20|BIGINT|happy|ENUM('sad', 'happy')");
    // other names are still found on the search path
    conn.query("CREATE MACRO main.plus_one(x) AS x + 1").unwrap();
    conn.query("ALTER TABLE s.t ALTER k TYPE INTEGER USING plus_one(k)")
        .unwrap();
    assert_eq!(rows(&mut conn, "SELECT k FROM s.t"), "21");
}
