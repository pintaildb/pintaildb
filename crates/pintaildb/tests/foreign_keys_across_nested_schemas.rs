//! Foreign keys between tables of nested schemas.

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

#[test]
fn a_foreign_key_stays_in_the_schema_of_its_table() {
    let directory = std::env::temp_dir().join(format!("pintaildb-fk-schemas-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let file = directory.join("db");
    let (mut one, _) = connections();
    let attach = format!("ATTACH '{}' AS d (STORAGE_VERSION 'v2.0.0')", file.display());
    run(
        &mut one,
        &[
            &attach,
            "USE d",
            "CREATE SCHEMA a",
            "CREATE SCHEMA a.s",
            "CREATE SCHEMA s",
            "CREATE TABLE a.s.pk (i INTEGER PRIMARY KEY)",
            "CREATE TABLE s.pk (i INTEGER PRIMARY KEY)",
            "INSERT INTO a.s.pk VALUES (1)",
        ],
    );
    let message = "Creating foreign keys across different schemas or catalogs is not supported";
    fails(&mut one, "CREATE TABLE s.fk (i INTEGER REFERENCES a.s.pk (i))", message);
    fails(&mut one, "CREATE TABLE a.s.fk (i INTEGER REFERENCES s.pk (i))", message);
    run(
        &mut one,
        &[
            "CREATE TABLE a.s.f1 (i INTEGER REFERENCES a.s.pk (i))",
            "CREATE TABLE a.s.f2 (i INTEGER REFERENCES d.a.s.pk (i))",
            "CREATE TABLE a.s.f3 (i INTEGER REFERENCES pk (i))",
            "USE memory",
            "DETACH d",
            &attach,
        ],
    );
    for table in ["f1", "f2", "f3"] {
        run(&mut one, &[&format!("INSERT INTO d.a.s.{table} VALUES (1)")]);
        fails(
            &mut one,
            &format!("INSERT INTO d.a.s.{table} VALUES (2)"),
            "foreign key",
        );
    }
    drop(one);
    std::fs::remove_dir_all(&directory).unwrap();
}
