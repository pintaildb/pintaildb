//! The text of stored definitions.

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
fn the_text_of_a_view_keeps_its_nested_limits() {
    let mut conn = connect(&["CREATE TABLE t AS SELECT range AS x FROM range(1, 6)"]);
    for (query, expected) in [
        ("(SELECT x FROM t ORDER BY x DESC LIMIT 2) ORDER BY x LIMIT 1", "4"),
        ("(SELECT x FROM t ORDER BY x LIMIT 2) OFFSET 1", "2"),
        (
            "(SELECT x FROM t UNION ALL SELECT x + 10 FROM t ORDER BY 1 DESC LIMIT 3) ORDER BY 1 LIMIT 1",
            "13",
        ),
    ] {
        conn.query(&format!("CREATE OR REPLACE VIEW v AS {query}")).unwrap();
        assert_eq!(rows(&mut conn, "FROM v"), expected, "{query}");
        let text = rows(&mut conn, "SELECT sql FROM pintaildb_views() WHERE view_name = 'v'");
        conn.query("DROP VIEW v").unwrap();
        conn.query(&text).unwrap();
        assert_eq!(rows(&mut conn, "FROM v"), expected, "{text}");
    }
}

#[test]
fn a_comment_reads_its_escapes() {
    let mut conn = connect(&["CREATE TABLE t(i INTEGER)", r"COMMENT ON COLUMN t.i IS E'a\nb'"]);
    let sql = "SELECT comment = 'a' || chr(10) || 'b' FROM pintaildb_columns() WHERE table_name = 't'";
    assert_eq!(rows(&mut conn, sql), "true");
}
