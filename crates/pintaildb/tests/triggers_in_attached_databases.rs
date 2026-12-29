//! A trigger is made and dropped in the database of its table: saved there, rolled back there, and refused where that
//! database is read-only.

use std::path::PathBuf;

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let rows: Vec<String> = (0..result.row_count())
        .map(|row| {
            let values: Vec<String> = (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect();
            values.join("|")
        })
        .collect();
    rows.join("\n")
}

fn error(connection: &mut Connection, sql: &str) -> String {
    match connection.query(sql) {
        Ok(_) => panic!("{sql}: no error"),
        Err(error) => error.to_string(),
    }
}

/// A folder with `m.db` and `b.db`.
struct Files(PathBuf);

impl Files {
    fn new(name: &str) -> Self {
        let folder = std::env::temp_dir().join(format!(
            "pintaildb-triggers-in-attached-databases-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let files = Files(folder);
        let mut c = files.connect("");
        for sql in ["CREATE TABLE b.x AS SELECT 1 AS i", "CREATE TABLE b.y AS SELECT 1 AS i"] {
            rows(&mut c, sql);
        }
        files
    }

    /// `m.db` with `b.db` attached with `options`.
    fn connect(&self, options: &str) -> Connection {
        let path = |name: &str| self.0.join(name).to_str().unwrap().to_string();
        let mut c = Database::open(path("m.db"), false).unwrap().connect().unwrap();
        rows(&mut c, &format!("ATTACH '{}' AS b {options}", path("b.db")));
        c
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const CREATE: &str = "CREATE TRIGGER g AFTER INSERT ON b.y FOR EACH STATEMENT DELETE FROM b.x";
const DROP: &str = "DROP TRIGGER g ON b.y";

/// Runs `statements`, opens the files again, and says whether the trigger is there: it empties `x`.
fn fires_after(name: &str, statements: &[&str]) -> bool {
    let files = Files::new(name);
    // (what is pending in a database is saved when it is read, so it is not read before)
    for part in statements.split(|sql| *sql == "open again") {
        let mut c = files.connect("");
        for sql in part {
            rows(&mut c, sql);
        }
    }
    let mut c = files.connect("");
    rows(&mut c, "INSERT INTO b.y VALUES (2)");
    match rows(&mut c, "SELECT count(*) FROM b.x").as_str() {
        "0" => true,
        "1" => false,
        other => panic!("{other} rows"),
    }
}

#[test]
fn a_trigger_is_saved() {
    let read = "SELECT count(*) FROM b.x";
    for (statements, expected) in [
        (vec![CREATE], true),
        (
            vec!["CREATE TRIGGER g AFTER INSERT ON b.main.y FOR EACH STATEMENT DELETE FROM b.x"],
            true,
        ),
        (vec!["BEGIN", CREATE, "COMMIT"], true),
        (vec!["BEGIN", CREATE, "ROLLBACK"], false),
        (vec!["BEGIN", CREATE, "ROLLBACK", read], false),
        (vec![CREATE, "open again", DROP], false),
        (vec![CREATE, "open again", "BEGIN", DROP, "COMMIT"], false),
        (vec![CREATE, "open again", "BEGIN", DROP, "ROLLBACK"], true),
        (vec![CREATE, "open again", "BEGIN", DROP, "ROLLBACK", read], true),
    ]
    .iter()
    {
        assert_eq!(fires_after("saved", statements), *expected, "{statements:?}");
    }
}

#[test]
fn a_transaction_goes_on_with_the_trigger() {
    let files = Files::new("transaction");
    let mut c = files.connect("");
    for sql in ["BEGIN", CREATE, "INSERT INTO b.y VALUES (2)", "COMMIT"] {
        rows(&mut c, sql);
    }
    assert_eq!(rows(&mut c, "SELECT count(*) FROM b.x"), "0");
    for sql in ["BEGIN", "CREATE TABLE own(i INTEGER)"] {
        rows(&mut c, sql);
    }
    let message = error(&mut c, DROP);
    assert!(message.contains("already modified database"), "{message}");
}

#[test]
fn a_read_only_database_gets_and_loses_no_trigger() {
    let files = Files::new("read-only");
    rows(&mut files.connect(""), CREATE);
    let mut c = files.connect("(READ_ONLY)");
    for sql in [DROP, &CREATE.replace(" g ", " h ")] {
        let message = error(&mut c, sql);
        assert!(
            message.contains("which is attached in read-only mode"),
            "{sql}: {message}"
        );
    }
}

/// `b` is a schema of the database `b` too, with a `y` of its own.
#[test]
fn a_schema_with_the_name_of_the_database() {
    let files = Files::new("schema");
    let create = CREATE.replace("b.x", "b.main.x");
    let mut c = files.connect("");
    for sql in ["CREATE SCHEMA b.b", "CREATE TABLE b.b.y(i INTEGER)", &create] {
        rows(&mut c, sql);
    }
    rows(&mut c, "INSERT INTO b.b.y VALUES (2)");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM b.main.x"), "1");
    rows(&mut c, "INSERT INTO b.main.y VALUES (2)");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM b.main.x"), "0");
}
