//! What a read-only transaction may do with sequences.

use pintaildb::{Connection, Database};

fn connections() -> (Connection, Connection) {
    let database = Database::open_in_memory().unwrap();
    (database.connect().unwrap(), database.connect().unwrap())
}

fn run(connection: &mut Connection, statements: &[&str]) {
    for sql in statements {
        connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

fn fails(connection: &mut Connection, sql: &str, message: &str) {
    let error = connection.query(sql).expect_err(sql).to_string();
    assert!(error.contains(message), "{sql}: {error}");
}

fn count(connection: &mut Connection, sql: &str) -> String {
    connection
        .query(sql)
        .unwrap()
        .try_value(0, 0)
        .unwrap()
        .try_to_string()
        .unwrap()
}

#[test]
fn a_read_only_transaction_does_not_advance_a_sequence() {
    let (mut one, _) = connections();
    run(
        &mut one,
        &["CREATE SEQUENCE s", "CREATE TEMP SEQUENCE own", "BEGIN READ ONLY"],
    );
    assert_eq!(count(&mut one, "SELECT nextval('own')"), "1");
    fails(&mut one, "SELECT nextval('s')", "read-only mode");
    run(&mut one, &["ROLLBACK"]);
    assert_eq!(count(&mut one, "SELECT nextval('s')"), "1");
}
