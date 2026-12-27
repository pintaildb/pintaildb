//! Keys that a transaction adds to a table it wrote rows to.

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

/// The rows from before the key are compared with those of others at the commit. Until then the values can repeat, and
/// no query may leave work out because they can't.
#[test]
fn queries_dont_rely_on_a_key_before_it_is_checked() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    run(&mut c, "CREATE TABLE t(i INTEGER, j INTEGER)");
    run(&mut c, "INSERT INTO t VALUES (11, 1)");
    run(&mut c, "BEGIN");
    run(&mut c, "INSERT INTO t VALUES (11, 2)");
    run(&mut c, "ALTER TABLE t ADD PRIMARY KEY (i)");
    assert_eq!(rows(&mut c, "SELECT j FROM t ORDER BY i, j DESC"), "2 1");
    assert_eq!(
        rows(&mut c, "SELECT rank() OVER (ORDER BY i, j DESC) FROM t ORDER BY j"),
        "2 1"
    );
    assert_eq!(rows(&mut c, "SELECT DISTINCT i FROM t"), "11");
    run(&mut c, "DELETE FROM t WHERE j = 2");
    run(&mut c, "COMMIT");
    assert!(c.query("INSERT INTO t VALUES (11, 3)").is_err());
}

#[test]
fn a_foreign_key_finds_the_rows_from_before_the_key() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    run(&mut c, "CREATE TABLE p(i INTEGER)");
    run(&mut c, "INSERT INTO p VALUES (1)");
    run(&mut c, "BEGIN");
    run(&mut c, "INSERT INTO p VALUES (2)");
    run(&mut c, "ALTER TABLE p ADD PRIMARY KEY (i)");
    run(&mut c, "CREATE TABLE c(i INTEGER REFERENCES p(i))");
    run(&mut c, "INSERT INTO c VALUES (1), (2), (NULL)");
    run(&mut c, "COMMIT");
    assert_eq!(rows(&mut c, "SELECT i FROM c ORDER BY ALL"), "1 2 NULL");
    let error = c.query("INSERT INTO c VALUES (3)").unwrap_err().to_string();
    assert!(error.contains("Violates foreign key constraint"), "{error}");
    let error = c.query("DELETE FROM p WHERE i = 2").unwrap_err().to_string();
    assert!(error.contains("Violates foreign key constraint"), "{error}");
}
