//! Triggers in EXPORT DATABASE and COPY FROM DATABASE: they are copied, and don't run for the rows copied.

use pintaildb::{Connection, Database};

fn run(connection: &mut Connection, statements: &[&str]) {
    for sql in statements {
        connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

fn value(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.value(0, 0).try_to_string().unwrap()
}

const TABLES: &[&str] = &[
    "CREATE SCHEMA s",
    "CREATE TABLE t(a INTEGER)",
    "CREATE TABLE s.t(a INTEGER)",
    "CREATE TABLE log(x INTEGER)",
    "CREATE TRIGGER one AFTER INSERT ON t FOR EACH STATEMENT INSERT INTO log VALUES (1)",
    "CREATE TRIGGER two AFTER INSERT ON s.t FOR EACH STATEMENT INSERT INTO log VALUES (2)",
    "INSERT INTO t VALUES (1), (2)",
    "INSERT INTO s.t VALUES (1)",
];

fn check_copy(connection: &mut Connection) {
    assert_eq!(
        value(connection, "SELECT list(x ORDER BY x)::VARCHAR FROM log"),
        "[1, 2]"
    );
    run(connection, &["INSERT INTO t VALUES (3)", "INSERT INTO s.t VALUES (4)"]);
    assert_eq!(
        value(connection, "SELECT list(x ORDER BY x)::VARCHAR FROM log"),
        "[1, 1, 2, 2]"
    );
}

#[test]
fn a_copied_database_has_them() {
    for copies in [
        vec!["COPY FROM DATABASE src TO dst"],
        vec![
            "COPY FROM DATABASE src TO dst (SCHEMA)",
            "COPY FROM DATABASE src TO dst (DATA)",
        ],
    ] {
        let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
        run(&mut connection, &["ATTACH ':memory:' AS src", "USE src"]);
        run(&mut connection, TABLES);
        run(&mut connection, &["ATTACH ':memory:' AS dst"]);
        run(&mut connection, &copies);
        run(&mut connection, &["USE dst"]);
        check_copy(&mut connection);
        // those of the source are as they were
        assert_eq!(value(&mut connection, "SELECT count(*) FROM src.log"), "2");
    }
}

#[test]
fn an_exported_database_has_them() {
    let directory = std::env::temp_dir().join(format!("pintaildb-copied-triggers-{}", std::process::id()));
    for format in ["csv", "parquet"] {
        let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
        run(&mut connection, TABLES);
        let export = format!("EXPORT DATABASE '{}' (FORMAT {format})", directory.display());
        run(&mut connection, &[&export]);
        let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
        run(
            &mut connection,
            &[&format!("IMPORT DATABASE '{}'", directory.display())],
        );
        check_copy(&mut connection);
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
