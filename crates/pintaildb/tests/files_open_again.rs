//! A file opens whatever its tables use in defaults, checks, generated columns and index keys: entries of any schema,
//! in any order, and entries that are not found at all.

mod common;

use pintaildb::{Connection, Database};
use std::path::{Path, PathBuf};

fn path(name: &str) -> PathBuf {
    common::directory("pintail-open-again-").join(name)
}

/// The rows of the last statement, columns by `|` and rows by `, `.
fn ask(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    let rows: Vec<String> = (0..result.row_count())
        .map(|row| {
            let row = result.collection.row(row).unwrap();
            let fields: Vec<String> = row.iter().map(|value| value.try_to_string().unwrap()).collect();
            fields.join("|")
        })
        .collect();
    rows.join(", ")
}

fn error(connection: &mut Connection, sql: &str) -> String {
    match connection.query(sql) {
        Ok(_) => panic!("{sql} should fail"),
        Err(error) => error.to_string(),
    }
}

fn open(path: &Path) -> Connection {
    Database::open(path, false)
        .and_then(|database| database.connect())
        .unwrap_or_else(|error| panic!("{error}"))
}

/// Tables in `main`, and in schemas before and after those that have what they use.
const MADE: &str = "
    CREATE SCHEMA abc; CREATE SCHEMA shop; CREATE SCHEMA shop.inner; CREATE SCHEMA zz;
    CREATE SEQUENCE shop.s; CREATE SEQUENCE shop.inner.s START 50; CREATE SEQUENCE abc.s START 100;
    CREATE TYPE shop.e AS ENUM ('x', 'y');
    CREATE MACRO zz.plus(x) AS x + 1;
    CREATE MACRO shop.f(x) AS x * 10;
    CREATE MACRO shop.g(x) AS zz.plus(shop.f(x));
    CREATE TABLE with_sequence (a INTEGER, n BIGINT DEFAULT nextval('shop.s'), m BIGINT DEFAULT nextval('shop.inner.s'));
    CREATE TABLE with_macro (a INTEGER, n INTEGER DEFAULT shop.g(4));
    CREATE TABLE with_check (a INTEGER, CHECK (shop.f(a) < 100));
    CREATE TABLE with_generated (a INTEGER, g INTEGER GENERATED ALWAYS AS (shop.f(a)));
    CREATE TABLE with_index (a INTEGER, b INTEGER);
    CREATE INDEX plain ON with_index (shop.f(b));
    CREATE UNIQUE INDEX single ON with_index (shop.f(a));
    CREATE TABLE with_type (a INTEGER, e shop.e DEFAULT 'y', c VARCHAR CHECK (c::shop.e IS NOT NULL));
    CREATE TABLE abc.d (a INTEGER, n INTEGER DEFAULT shop.f(3));
    CREATE TABLE shop.d (a INTEGER, n BIGINT DEFAULT nextval('abc.s'));
    CREATE VIEW seen AS SELECT a, shop.f(a) AS f FROM shop.d;
    COMMENT ON TABLE with_macro IS 'a comment';";

const FILLED: &str = "
    INSERT INTO with_sequence (a) VALUES (1); INSERT INTO with_macro (a) VALUES (1);
    INSERT INTO with_check VALUES (1); INSERT INTO with_generated (a) VALUES (1);
    INSERT INTO with_index VALUES (1, 1); INSERT INTO with_type (a, c) VALUES (1, 'x');
    INSERT INTO abc.d (a) VALUES (1); INSERT INTO shop.d (a) VALUES (1);";

/// Everything that `MADE` and `FILLED` left is there; `database` is empty or a name with a dot.
fn rows_are_there(c: &mut Connection, database: &str) {
    for (table, rows) in [
        ("main.with_sequence", "1|1|50"),
        ("main.with_macro", "1|41"),
        ("main.with_check", "1"),
        ("main.with_index", "1|1"),
        ("main.with_type", "1|y|x"),
        ("abc.d", "1|30"),
        ("shop.d", "1|100"),
    ] {
        assert_eq!(ask(c, &format!("FROM {database}{table}")), rows, "{table}");
    }
}

/// What the tables use works as before, for new rows.
fn works_as_before(c: &mut Connection) {
    rows_are_there(c, "");
    assert_eq!(ask(c, "SELECT a, g FROM with_generated"), "1|10");
    assert_eq!(ask(c, "FROM seen"), "1|10");
    assert_eq!(
        ask(
            c,
            "SELECT comment FROM pintaildb_tables() WHERE table_name = 'with_macro'"
        ),
        "a comment"
    );
    for (sql, rows) in [
        ("INSERT INTO with_sequence (a) VALUES (2) RETURNING n, m", "2|51"),
        ("INSERT INTO with_macro (a) VALUES (2) RETURNING n", "41"),
        ("INSERT INTO with_type (a, c) VALUES (2, 'y') RETURNING e", "y"),
        ("INSERT INTO abc.d (a) VALUES (2) RETURNING n", "30"),
        ("INSERT INTO shop.d (a) VALUES (2) RETURNING n", "101"),
    ] {
        assert_eq!(ask(c, sql), rows, "{sql}");
    }
    assert!(error(c, "INSERT INTO with_check VALUES (10)").contains("CHECK constraint failed"));
    assert!(error(c, "INSERT INTO with_index VALUES (1, 2)").contains("Duplicate key"));
}

/// `schema_order.db` is what 0.2.3 made of `MADE` and `FILLED`, which it could not open again.
#[test]
fn a_file_of_an_older_version_opens() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/schema_order.db");
    let file = path("older.db");
    std::fs::copy(fixture, &file).unwrap();
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    ask(&mut c, &format!("ATTACH '{}' AS older (READ_ONLY)", file.display()));
    rows_are_there(&mut c, "older.");
    drop(c);
    works_as_before(&mut open(&file));
    // with its log, and then as this version writes it
    let mut c = open(&file);
    assert_eq!(ask(&mut c, "SELECT count(*), max(n) FROM with_sequence"), "2|2");
    ask(&mut c, "CHECKPOINT");
    drop(c);
    assert_eq!(
        ask(&mut open(&file), "INSERT INTO shop.d (a) VALUES (3) RETURNING n"),
        "102"
    );
}

#[test]
fn a_new_file_opens() {
    let file = path("new.db");
    ask(&mut open(&file), &format!("{MADE}{FILLED}"));
    works_as_before(&mut open(&file));
}

#[test]
fn a_log_opens() {
    for (name, begin, commit) in [("log.db", "", ""), ("transaction.db", "BEGIN;", "COMMIT;")] {
        let file = path(name);
        let mut c = open(&file);
        ask(&mut c, "PRAGMA disable_checkpoint_on_shutdown");
        ask(&mut c, &format!("{begin}{MADE}{FILLED}{commit}"));
        drop(c);
        assert!(file.with_extension("db.wal").exists(), "{name}: it was in the log");
        works_as_before(&mut open(&file));
    }
}

/// The macros and types that the tables use are gone, or were only ever there for one session: the rest of the file and
/// their rows stay readable, and a statement that needs such an expression says what is missing.
#[test]
fn entries_that_are_gone_do_not_close_the_file() {
    let file = path("gone.db");
    ask(
        &mut open(&file),
        "CREATE MACRO f(x) AS x * 10; CREATE TYPE e AS ENUM ('x');
         CREATE TABLE d (a INTEGER, n INTEGER DEFAULT f(4)); INSERT INTO d (a) VALUES (1);
         CREATE TABLE c (a INTEGER, CHECK (f(a) < 100)); INSERT INTO c VALUES (1);
         CREATE TEMP MACRO of_session(x) AS x * 10;
         CREATE TABLE g (a INTEGER, g INTEGER GENERATED ALWAYS AS (of_session(a))); INSERT INTO g (a) VALUES (1);
         CREATE TABLE t (c VARCHAR CHECK (c::e IS NOT NULL)); INSERT INTO t VALUES ('x');
         CREATE TABLE other (a INTEGER DEFAULT 7);
         DROP MACRO f; DROP TYPE e;",
    );
    // twice, as the first time writes the file again
    for time in 0..2 {
        let mut c = open(&file);
        for (sql, rows) in [
            ("SELECT DISTINCT * FROM d", "1|40"),
            ("SELECT DISTINCT * FROM c", "1"),
            ("SELECT DISTINCT a FROM g", "1"),
            ("SELECT DISTINCT * FROM t", "x"),
            ("INSERT INTO other DEFAULT VALUES RETURNING a", "7"),
            ("INSERT INTO d VALUES (1, 40) RETURNING n", "40"),
        ] {
            assert_eq!(ask(&mut c, sql), rows, "{sql}, time {time}");
        }
        for sql in ["INSERT INTO d (a) VALUES (2)", "INSERT INTO c VALUES (2)"] {
            let error = error(&mut c, sql);
            assert!(error.contains("Function with name f does not exist"), "{sql}: {error}");
        }
        assert!(error(&mut c, "SELECT g FROM g").contains("Function with name of_session does not exist"));
        assert!(error(&mut c, "INSERT INTO t VALUES ('x')").contains("Type with name e does not exist"));
        ask(&mut c, "CHECKPOINT");
    }
    // with the macro back, it is as it was
    ask(
        &mut open(&file),
        "CREATE MACRO f(x) AS x * 10; CREATE MACRO of_session(x) AS x * 10",
    );
    let mut c = open(&file);
    assert_eq!(ask(&mut c, "INSERT INTO d (a) VALUES (2) RETURNING n"), "40");
    assert!(error(&mut c, "INSERT INTO c VALUES (10)").contains("CHECK constraint failed"));
    assert_eq!(ask(&mut c, "SELECT DISTINCT g FROM g"), "10");
}

/// Without the key of an index, neither its table nor a checkpoint can be written, so such a file can be read.
#[test]
fn an_index_with_a_key_that_is_gone_leaves_the_file_readable() {
    let file = path("index.db");
    let mut c = open(&file);
    ask(
        &mut c,
        "CREATE TEMP MACRO of_session(x) AS x * 10; CREATE TABLE i (a INTEGER); CREATE TABLE other (a INTEGER);
         INSERT INTO i VALUES (1), (2); CREATE INDEX ix ON i (of_session(a)); CHECKPOINT;
         PRAGMA disable_checkpoint_on_shutdown; INSERT INTO other VALUES (3)",
    );
    drop(c);
    // the log stays, and what is in it can be read too
    for _ in 0..2 {
        let mut c = open(&file);
        assert_eq!(ask(&mut c, "FROM i WHERE a > 1"), "2");
        assert_eq!(ask(&mut c, "FROM other"), "3");
        for sql in ["INSERT INTO other VALUES (4)", "DROP INDEX ix"] {
            let error = error(&mut c, sql);
            assert!(error.contains("can only be read"), "{sql}: {error}");
            assert!(error.contains("Index \"ix\" of table \"i\""), "{sql}: {error}");
            assert!(
                error.contains("Function with name of_session does not exist"),
                "{sql}: {error}"
            );
        }
        ask(&mut c, "CHECKPOINT");
    }
}
