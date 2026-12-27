//! Indexes whose key names a macro that the file they are in does not have: a macro of another database, or a temporary
//! one. The file opens all the same and takes writes; only the table of the index waits until the macro is there.

use pintaildb::{Connection, Database};
use std::path::{Path, PathBuf};

fn folder(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!("pintaildb_unbound_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn one(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

fn fails(connection: &mut Connection, sql: &str, message: &str) {
    let error = connection.query(sql).expect_err(sql).to_string();
    assert!(error.contains(message), "{sql}: {error}");
}

fn open(path: &Path) -> (Database, Connection) {
    let db = Database::open(path, false).unwrap();
    let connection = db.connect().unwrap();
    (db, connection)
}

#[test]
fn a_table_is_written_once_the_macro_of_its_index_is_there() {
    let folder = folder("attach");
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    let attach = format!("ATTACH '{}' AS w", folder.join("a.db").display());
    run(&mut c, &attach);
    run(&mut c, "CREATE MACRO m(x) AS x + 1");
    run(&mut c, "CREATE TABLE w.t(v BIGINT)");
    run(&mut c, "CREATE UNIQUE INDEX i ON w.t(m(v))");
    run(&mut c, "INSERT INTO w.t VALUES (1), (2)");
    run(&mut c, "DETACH w");
    // with the macro nothing is missing
    run(&mut c, &attach);
    run(&mut c, "INSERT INTO w.t VALUES (3)");
    fails(&mut c, "INSERT INTO w.t VALUES (3)", "Duplicate key");
    run(&mut c, "DETACH w");
    run(&mut c, "DROP MACRO m");
    run(&mut c, &attach);
    for sql in [
        "INSERT INTO w.t VALUES (4)",
        "INSERT INTO w.t VALUES (4)",
        "DELETE FROM w.t WHERE v = 1",
        "UPDATE w.t SET v = 9",
        "ALTER TABLE w.t ADD COLUMN x INTEGER",
    ] {
        fails(&mut c, sql, "Scalar Function with name m does not exist");
    }
    // the rest of the database is not touched by it, and is saved
    run(&mut c, "CREATE TABLE w.other AS SELECT 42 AS a");
    run(&mut c, "CHECKPOINT w");
    run(&mut c, "INSERT INTO w.other VALUES (43)");
    run(&mut c, "CHECKPOINT w");
    // a key that fails for a row is no key
    run(&mut c, "CREATE MACRO m(x) AS CAST('boom' || x AS BIGINT)");
    fails(&mut c, "INSERT INTO w.t VALUES (4)", "boom");
    run(&mut c, "CREATE OR REPLACE MACRO m(x) AS x + 1");
    fails(&mut c, "INSERT INTO w.t VALUES (3)", "Duplicate key");
    run(&mut c, "INSERT INTO w.t VALUES (4)");
    run(&mut c, "CHECKPOINT w");
    assert_eq!(one(&mut c, "SELECT count(*) FROM w.t WHERE m(v) = 5"), "1");
    run(&mut c, "DETACH w");
    run(&mut c, &attach);
    assert_eq!(one(&mut c, "SELECT list(v ORDER BY v) FROM w.t"), "[1, 2, 3, 4]");
    assert_eq!(one(&mut c, "SELECT list(a ORDER BY a) FROM w.other"), "[42, 43]");
    drop(c);
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn a_log_with_rows_of_such_a_table_goes_on() {
    let folder = folder("log");
    let path = folder.join("a.db");
    let wal = folder.join("a.db.wal");
    {
        let (_db, mut c) = open(&path);
        run(&mut c, "PRAGMA disable_checkpoint_on_shutdown");
        run(&mut c, "CREATE TEMP MACRO norm(s) AS lower(s)");
        run(&mut c, "CREATE TABLE t(k VARCHAR)");
        run(&mut c, "CREATE INDEX i ON t(norm(k))");
        run(&mut c, "INSERT INTO t VALUES ('a'), ('b')");
        run(&mut c, "CHECKPOINT");
        run(&mut c, "INSERT INTO t VALUES ('c')");
        run(&mut c, "DELETE FROM t WHERE k = 'a'");
    }
    {
        let (_db, mut c) = open(&path);
        fails(&mut c, "INSERT INTO t VALUES ('z')", "norm");
        run(&mut c, "SET checkpoint_threshold = '0B'");
        run(&mut c, "CREATE TABLE other AS SELECT 1 AS i");
        // the index would lack rows
        fails(&mut c, "CHECKPOINT", "Cannot CHECKPOINT");
        assert!(wal.exists());
        assert_eq!(one(&mut c, "SELECT list(k ORDER BY k) FROM t"), "[b, c]");
    }
    {
        let (_db, mut c) = open(&path);
        assert_eq!(one(&mut c, "SELECT count(*) FROM other"), "1");
        run(&mut c, "CREATE TEMP MACRO norm(s) AS lower(s)");
        run(&mut c, "INSERT INTO t VALUES ('d')");
        run(&mut c, "CHECKPOINT");
        assert!(!wal.exists());
        assert_eq!(
            one(&mut c, "SELECT list(k ORDER BY k) FROM t WHERE norm(k) >= 'b'"),
            "[b, c, d]"
        );
    }
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn an_index_made_after_the_rows_of_a_log_does_not_hold_up_a_checkpoint() {
    let folder = folder("later");
    let path = folder.join("a.db");
    {
        let (_db, mut c) = open(&path);
        run(&mut c, "PRAGMA disable_checkpoint_on_shutdown");
        run(&mut c, "CREATE TABLE t(k INTEGER)");
        run(&mut c, "INSERT INTO t VALUES (1), (2)");
        run(&mut c, "CREATE TEMP MACRO same(v) AS v");
        run(&mut c, "CREATE INDEX i ON t((same(k)))");
    }
    let (_db, mut c) = open(&path);
    run(&mut c, "CHECKPOINT");
    assert!(!folder.join("a.db.wal").exists());
    fails(&mut c, "DELETE FROM t", "same");
    run(&mut c, "CREATE TEMP MACRO same(v) AS v");
    run(&mut c, "DELETE FROM t");
    assert_eq!(one(&mut c, "SELECT count(*) FROM t"), "0");
    drop(c);
    std::fs::remove_dir_all(folder).unwrap();
}
