//! Generated columns after a column before them is dropped: in memory, and in a file that is opened again.

mod common;

use pintaildb::{Connection, Database};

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

fn run(conn: &mut Connection, statements: &[&str]) {
    for sql in statements {
        conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

const ROWS: &str = "SELECT b, c, d FROM t ORDER BY b";

#[test]
fn dropping_a_column_keeps_the_generated_columns_after_it() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    run(
        &mut conn,
        &[
            "CREATE TABLE t(a INTEGER, b INTEGER, c INTEGER, d AS (c * 10))",
            "INSERT INTO t VALUES (1, 2, 3)",
            "ALTER TABLE t DROP COLUMN a",
            "INSERT INTO t VALUES (4, 5)",
        ],
    );
    assert_eq!(rows(&mut conn, ROWS), "2|3|30, 4|5|50");
    run(&mut conn, &["UPDATE t SET c = 6 WHERE b = 4"]);
    assert_eq!(rows(&mut conn, ROWS), "2|3|30, 4|6|60");
}

/// The column is dropped by a statement, by a log that is replayed, and before a checkpoint. A generated column that
/// reads another one, one that reads the columns on both sides, and one that casts are right in each.
#[test]
fn a_file_keeps_them_from_its_log_and_from_a_checkpoint() {
    for checkpoint in [false, true] {
        let name = if checkpoint { "checkpoint.db" } else { "log.db" };
        let file = common::directory("pintail-generated-").join(name);
        let open = || Database::open(&file, false).unwrap().connect().unwrap();
        let mut conn = open();
        run(
            &mut conn,
            &[
                "PRAGMA disable_checkpoint_on_shutdown",
                "CREATE TABLE t(b INTEGER, a INTEGER, c INTEGER, d AS (c * 10), e AS (b + c), f VARCHAR AS (c::VARCHAR || '!'))",
                "INSERT INTO t VALUES (2, 1, 3)",
                "ALTER TABLE t DROP COLUMN a",
            ],
        );
        if checkpoint {
            run(&mut conn, &["CHECKPOINT"]);
        }
        run(
            &mut conn,
            &["INSERT INTO t VALUES (4, 5)", "UPDATE t SET c = 6 WHERE b = 4"],
        );
        let (all, before) = ("SELECT * FROM t ORDER BY b", "2|3|30|5|3!, 4|6|60|10|6!");
        assert_eq!(rows(&mut conn, all), before, "{name}");
        drop(conn);
        let mut conn = open();
        assert_eq!(rows(&mut conn, all), before, "{name}, opened again");
        run(
            &mut conn,
            &[
                "INSERT INTO t VALUES (7, 8)",
                "UPDATE t SET c = 9 WHERE b = 2",
                "CHECKPOINT",
            ],
        );
        let after = "2|9|90|11|9!, 4|6|60|10|6!, 7|8|80|15|8!";
        assert_eq!(rows(&mut conn, all), after, "{name}, changed");
        drop(conn);
        assert_eq!(rows(&mut open(), all), after, "{name}, saved and opened again");
    }
}
