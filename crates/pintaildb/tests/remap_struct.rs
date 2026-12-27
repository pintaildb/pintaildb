//! Fields added to structs, and structs without fields.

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
fn a_struct_mapped_to_one_without_fields_is_empty() {
    let mut conn = connect(&[]);
    for (sql, expected) in [
        (
            "SELECT remap_struct({s: {a: 1}}, {s: {}}, {s: ('s', {})}, NULL)",
            "{'s': {}}",
        ),
        (
            "SELECT remap_struct({s: NULL::STRUCT(a INTEGER)}, {s: {}}, {s: ('s', {})}, NULL)",
            "{'s': NULL}",
        ),
        (
            "SELECT remap_struct([{a: 1}], [{}], {list: ('list', {})}, NULL)",
            "[{}]",
        ),
        (
            "SELECT remap_struct(MAP {1: {a: 1}}, MAP {1: {}}, {key: 'key', value: ('value', {})}, NULL)",
            "{1={}}",
        ),
    ] {
        assert_eq!(rows(&mut conn, sql), expected, "{sql}");
    }
}

#[test]
fn a_new_list_field_does_not_take_a_struct_as_its_default() {
    let mut conn = connect(&["CREATE TABLE t(s STRUCT(a INTEGER))"]);
    for column in [
        "s.l INTEGER[] DEFAULT {list: 1}",
        "s.m MAP(INTEGER, INTEGER) DEFAULT {key: 1, value: 2}",
    ] {
        // also while the table has no row to fill
        let error = error(&mut conn, &format!("ALTER TABLE t ADD COLUMN {column}"));
        assert!(error.contains("not mapped to a source"), "{column}: {error}");
    }
    conn.query("INSERT INTO t VALUES ({'a': 1})").unwrap();
    conn.query("ALTER TABLE t ADD COLUMN s.l INTEGER[] DEFAULT [7]")
        .unwrap();
    assert_eq!(rows(&mut conn, "FROM t"), "{'a': 1, 'l': [7]}");
}
