//! `count(s.*)` of a STRUCT column `s` counts the rows of its table, as `count(t.*)` does, also those where `s` is NULL.

use pintaildb::{Connection, Database};

/// The rows of `sql`, each with its values between bars.
fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            let values: Vec<String> = (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect();
            values.join("|")
        })
        .collect()
}

#[test]
fn rows_with_a_null_struct_count() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    for sql in [
        "CREATE TABLE l AS SELECT * FROM (VALUES (1), (2), (3)) t(id)",
        "CREATE TABLE r AS SELECT * FROM (VALUES (1, {'x': 1}), (2, NULL)) t(id, st)",
    ] {
        connection.query(sql).unwrap();
    }
    for sql in [
        "SELECT count(st.*) FROM l LEFT JOIN r ON l.id = r.id",
        "SELECT count(st.*) FROM r RIGHT JOIN l ON l.id = r.id",
        "SELECT count(r.*) FROM l LEFT JOIN r ON l.id = r.id",
        "SELECT count(st.*) FROM r",
        "SELECT count(st.*) FROM l LEFT JOIN (SELECT * FROM r) t ON l.id = t.id",
    ] {
        assert_eq!(rows(&mut connection, sql), ["2"], "{sql}");
    }
}
