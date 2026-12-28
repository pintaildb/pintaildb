//! Indexes that are committed while another transaction writes to their table.

use pintaildb::{Connection, Database};

/// The values of the first column.
fn rows(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| result.try_value(0, row).unwrap().try_to_string().unwrap())
        .collect::<Vec<_>>()
        .join(" ")
}

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// An index that another transaction commits meanwhile holds for the rows of this one too.
#[test]
fn an_index_committed_meanwhile_is_enforced() {
    // rows of the transaction that repeat, one that repeats a row of the table, one that repeats a row that came with
    // the index, an update, and a key that can't be computed
    for (index, change) in [
        ("CREATE UNIQUE INDEX u ON r(i)", "INSERT INTO r VALUES (1), (1)"),
        (
            "CREATE UNIQUE INDEX u ON r(i)",
            "INSERT INTO r SELECT 1 FROM range(300000)",
        ),
        ("CREATE UNIQUE INDEX u ON r(i)", "INSERT INTO r VALUES (7)"),
        (
            "CREATE UNIQUE INDEX u ON r(i); INSERT INTO r VALUES (9)",
            "INSERT INTO r VALUES (9)",
        ),
        ("CREATE UNIQUE INDEX u ON r(i)", "UPDATE r SET i = 8"),
        ("CREATE INDEX u ON r((i::TINYINT))", "INSERT INTO r VALUES (1000)"),
    ] {
        let database = Database::open_in_memory().unwrap();
        let (mut one, mut two) = (database.connect().unwrap(), database.connect().unwrap());
        run(&mut one, "CREATE TABLE r(i INTEGER)");
        run(&mut one, "INSERT INTO r VALUES (7), (8)");
        run(&mut one, "BEGIN");
        run(&mut one, "SELECT * FROM r");
        run(&mut two, index);
        run(&mut one, change);
        assert!(one.query("COMMIT").is_err(), "{index}, {change}");
        assert_eq!(rows(&mut two, "SELECT count(*) FROM r WHERE i <= 8"), "2");
        // what fits is committed
        run(&mut one, "BEGIN");
        run(&mut one, "INSERT INTO r VALUES (3)");
        run(&mut one, "COMMIT");
    }
}
