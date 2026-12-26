//! Temporary entries of a connection to a database that is open read-only: every statement can change them, while the
//! stored entries, those of the same name too, stay refused. The expected results are those of DuckDB 2.0.1.

use pintaildb::{Connection, Database};
use std::path::PathBuf;

/// A database file in a folder of its own, deleted at the end.
struct File(PathBuf);

impl File {
    fn new(test: &str) -> Self {
        let directory =
            std::env::temp_dir().join(format!("pintaildb-read-only-temporary-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let file = Self(directory);
        let database = Database::open(file.path(), false).unwrap();
        let mut connection = database.connect().unwrap();
        for sql in [
            "CREATE TABLE t (a INTEGER)",
            "INSERT INTO t VALUES (1)",
            "CREATE TABLE indexed (a INTEGER)",
            "CREATE INDEX i ON indexed (a)",
            "CREATE VIEW v AS SELECT 1 AS a",
            "CREATE MACRO f(x) AS x",
            "CREATE MACRO tf(x) AS TABLE SELECT x AS a",
            "CREATE TYPE ty AS ENUM ('a')",
            "CREATE SEQUENCE s",
        ] {
            run(&mut connection, sql);
        }
        file
    }

    fn path(&self) -> PathBuf {
        self.0.join("ro.db")
    }

    fn read_only(&self) -> Connection {
        Database::open(self.path(), true).unwrap().connect().unwrap()
    }
}

impl Drop for File {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn one(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.value(0, 0).try_to_string().unwrap()
}

fn error(connection: &mut Connection, sql: &str) -> String {
    match connection.query(sql) {
        Ok(_) => panic!("{sql}: no error"),
        Err(error) => error.to_string(),
    }
}

fn refused(connection: &mut Connection, statement_type: &str, sql: &str) {
    assert_eq!(
        error(connection, sql),
        format!(
            "Invalid Input Error: Cannot execute statement of type \"{statement_type}\" on database \"ro\" which is \
             attached in read-only mode!"
        ),
        "{sql}"
    );
}

#[test]
fn temporary_entries_can_be_dropped() {
    let file = File::new("drop");
    let mut c = file.read_only();
    for (create, drop) in [
        ("TABLE m (a INTEGER)", "TABLE m"),
        ("TABLE m (a INTEGER)", "TABLE temp.m"),
        ("TABLE m (a INTEGER)", "TABLE temp.main.m"),
        ("TABLE m (a INTEGER)", "TABLE IF EXISTS m"),
        ("VIEW m AS SELECT 1", "VIEW m"),
        ("MACRO m(x) AS x", "MACRO m"),
        ("MACRO m(x) AS TABLE SELECT x", "MACRO m"),
        ("MACRO m(x) AS TABLE SELECT x", "MACRO TABLE m"),
        ("TYPE m AS ENUM ('a')", "TYPE m"),
        ("SEQUENCE m", "SEQUENCE m"),
    ] {
        // twice, as the second would fail if the entry were still there
        for _ in 0..2 {
            run(&mut c, &format!("CREATE TEMP {create}"));
            run(&mut c, &format!("DROP {drop}"));
        }
    }
    run(&mut c, "CREATE TEMP TABLE m (a INTEGER)");
    for _ in 0..2 {
        run(&mut c, "CREATE INDEX mi ON m (a)");
        run(&mut c, "DROP INDEX mi");
    }
    run(&mut c, "CREATE OR REPLACE TEMP TABLE m (b INTEGER)");
    run(&mut c, "SELECT b FROM m");
}

#[test]
fn temporary_tables_can_be_changed() {
    let file = File::new("change");
    let mut c = file.read_only();
    run(&mut c, "CREATE TEMP TABLE m (a INTEGER)");
    run(&mut c, "INSERT INTO m SELECT a FROM t");
    run(&mut c, "INSERT INTO temp.m VALUES (2), (3)");
    run(&mut c, "UPDATE m SET a = a + 10");
    run(&mut c, "DELETE FROM m WHERE a = 12");
    run(
        &mut c,
        "MERGE INTO m USING t ON m.a = t.a WHEN NOT MATCHED THEN INSERT VALUES (t.a)",
    );
    assert_eq!(one(&mut c, "SELECT string_agg(a, ',' ORDER BY a) FROM m"), "1,11,13");
    let csv = file.0.join("rows.csv");
    std::fs::write(&csv, "a\n5\n").unwrap();
    run(&mut c, &format!("COPY m FROM '{}' (HEADER)", csv.display()));
    run(
        &mut c,
        "WITH x AS (INSERT INTO m VALUES (6) RETURNING a) SELECT * FROM x",
    );
    run(&mut c, "PREPARE p AS INSERT INTO m VALUES (7)");
    run(&mut c, "EXECUTE p");
    assert_eq!(one(&mut c, "SELECT count(*) FROM m"), "6");
    run(&mut c, "TRUNCATE m");
    assert_eq!(one(&mut c, "SELECT count(*) FROM m"), "0");
    run(&mut c, "ALTER TABLE m ADD COLUMN b INTEGER DEFAULT 4");
    run(&mut c, "ALTER TABLE m ADD PRIMARY KEY (a)");
    run(&mut c, "INSERT INTO m (a) VALUES (1)");
    assert_eq!(one(&mut c, "SELECT b FROM m"), "4");
    run(&mut c, "ALTER TABLE m RENAME TO n");
    run(&mut c, "CREATE TEMP VIEW w AS SELECT 1 AS a");
    run(&mut c, "ALTER VIEW w RENAME TO w2");
    assert_eq!(one(&mut c, "SELECT count(*) FROM n, w2"), "1");
}

#[test]
fn temporary_triggers_run() {
    let file = File::new("trigger");
    let mut c = file.read_only();
    run(&mut c, "CREATE TEMP TABLE m (a INTEGER)");
    run(&mut c, "CREATE TEMP TABLE n (a INTEGER)");
    let trigger = "FOR EACH STATEMENT INSERT INTO n VALUES (5)";
    run(&mut c, &format!("CREATE TRIGGER tr AFTER INSERT ON m {trigger}"));
    run(&mut c, "INSERT INTO m VALUES (1)");
    run(&mut c, "DROP TRIGGER tr ON m");
    run(&mut c, "INSERT INTO m VALUES (1)");
    assert_eq!(one(&mut c, "SELECT count(*) FROM n"), "1");
    refused(
        &mut c,
        "CREATE",
        &format!("CREATE TRIGGER tr AFTER INSERT ON t {trigger}"),
    );
}

/// These find a temporary entry without `temp.`, also where the database can be written.
#[test]
fn comments_and_owners_of_temporary_entries() {
    let file = File::new("comment");
    for mut c in [file.read_only(), Database::open_in_memory().unwrap().connect().unwrap()] {
        for sql in [
            "CREATE TEMP TABLE m (a INTEGER)",
            "CREATE INDEX mi ON m (a)",
            "CREATE TEMP VIEW mv AS SELECT 1 AS a",
            "CREATE TEMP MACRO mf(x) AS x",
            "CREATE TEMP MACRO mt(x) AS TABLE SELECT x",
            "CREATE TEMP TYPE my AS ENUM ('a')",
            "CREATE TEMP SEQUENCE ms",
            "COMMENT ON TABLE m IS 'x'",
            "COMMENT ON COLUMN m.a IS 'x'",
            "COMMENT ON INDEX mi IS 'x'",
            "COMMENT ON VIEW mv IS 'x'",
            "COMMENT ON COLUMN mv.a IS 'x'",
            "COMMENT ON MACRO mf IS 'x'",
            "COMMENT ON MACRO TABLE mt IS 'x'",
            "COMMENT ON TYPE my IS 'x'",
            "COMMENT ON SEQUENCE ms IS 'x'",
        ] {
            run(&mut c, sql);
        }
        for (function, name) in [
            ("tables", "table_name = 'm'"),
            ("views", "view_name = 'mv'"),
            ("indexes", "index_name = 'mi'"),
            ("types", "type_name = 'my'"),
            ("sequences", "sequence_name = 'ms'"),
            ("functions", "function_name = 'mf'"),
        ] {
            let sql = format!("SELECT comment FROM pintaildb_{function}() WHERE {name}");
            assert_eq!(one(&mut c, &sql), "x", "{sql}");
        }
        run(&mut c, "ALTER SEQUENCE ms OWNED BY m");
        run(&mut c, "DROP INDEX mi");
    }
}

#[test]
fn a_temporary_entry_comes_before_a_stored_one() {
    let file = File::new("both");
    let mut c = file.read_only();
    run(&mut c, "CREATE TEMP TABLE t (a INTEGER)");
    run(&mut c, "INSERT INTO t VALUES (7), (8)");
    run(&mut c, "UPDATE t SET a = 9");
    run(&mut c, "COMMENT ON TABLE t IS 'x'");
    run(&mut c, "ALTER TABLE t ADD COLUMN b INTEGER");
    run(&mut c, "DROP TABLE t");
    assert_eq!(one(&mut c, "SELECT a FROM t"), "1");
    refused(&mut c, "DROP", "DROP TABLE t");
    for (create, drop, kept) in [
        ("VIEW v AS SELECT 2 AS a", "VIEW v", "SELECT a FROM v"),
        ("MACRO f(x) AS x + 1", "MACRO f", "SELECT f(1)"),
        (
            "MACRO tf(x) AS TABLE SELECT 2 AS a",
            "MACRO TABLE tf",
            "SELECT a FROM tf(1)",
        ),
        ("TYPE ty AS ENUM ('b')", "TYPE ty", "SELECT count('a'::ty)"),
    ] {
        run(&mut c, &format!("CREATE TEMP {create}"));
        run(&mut c, &format!("DROP {drop}"));
        assert_eq!(one(&mut c, kept), "1");
        refused(&mut c, "DROP", &format!("DROP {drop}"));
    }
    // DROP MACRO takes a scalar macro before a table macro, wherever they are
    run(&mut c, "CREATE TEMP MACRO f(x) AS TABLE SELECT x");
    refused(&mut c, "DROP", "DROP MACRO f");
}

#[test]
fn stored_entries_are_refused() {
    let file = File::new("stored");
    let mut c = file.read_only();
    for (statement_type, sql) in [
        ("DROP", "DROP TABLE t"),
        ("DROP", "DROP TABLE main.t"),
        ("DROP", "DROP TABLE ro.t"),
        ("DROP", "DROP TABLE IF EXISTS t"),
        ("DROP", "DROP VIEW v"),
        ("DROP", "DROP MACRO f"),
        ("DROP", "DROP MACRO tf"),
        ("DROP", "DROP TYPE ty"),
        ("DROP", "DROP SEQUENCE s"),
        ("DROP", "DROP INDEX i"),
        ("DROP", "DROP SCHEMA main"),
        ("DROP", "DROP SCHEMA IF EXISTS nope"),
        ("DROP", "DROP TRIGGER nope ON t"),
        ("ALTER", "ALTER TABLE t ADD COLUMN b INTEGER"),
        ("ALTER", "COMMENT ON TABLE t IS 'x'"),
        ("ALTER", "COMMENT ON COLUMN t.a IS 'x'"),
        ("ALTER", "COMMENT ON VIEW v IS 'x'"),
        ("ALTER", "COMMENT ON MACRO f IS 'x'"),
        ("ALTER", "COMMENT ON TYPE ty IS 'x'"),
        ("ALTER", "COMMENT ON SEQUENCE s IS 'x'"),
        ("ALTER", "COMMENT ON INDEX i IS 'x'"),
        ("INSERT", "INSERT INTO t VALUES (1)"),
        ("UPDATE", "UPDATE t SET a = 2"),
        ("DELETE", "DELETE FROM t"),
        ("DELETE", "TRUNCATE t"),
        (
            "MERGE_INTO",
            "MERGE INTO t USING v ON t.a = v.a WHEN MATCHED THEN DELETE",
        ),
        ("COPY", "COPY t FROM 'nope.csv'"),
        ("CREATE", "CREATE TABLE z (a INTEGER)"),
        ("CREATE", "CREATE OR REPLACE TABLE t (a INTEGER)"),
        ("CREATE", "CREATE VIEW z AS SELECT 1"),
        ("CREATE", "CREATE INDEX z ON t (a)"),
        ("CREATE", "CREATE SCHEMA z"),
    ] {
        refused(&mut c, statement_type, sql);
    }
    assert_eq!(one(&mut c, "SELECT a FROM t"), "1");
}

/// A statement about an entry that is not there writes no database.
#[test]
fn missing_entries() {
    let file = File::new("missing");
    let mut c = file.read_only();
    for sql in [
        "DROP TABLE IF EXISTS nope",
        "DROP TABLE IF EXISTS nope.nope",
        "DROP VIEW IF EXISTS nope",
        "DROP MACRO IF EXISTS nope",
        "DROP TYPE IF EXISTS nope",
        "DROP SEQUENCE IF EXISTS nope",
        "DROP INDEX IF EXISTS nope",
        "ALTER TABLE IF EXISTS nope ADD COLUMN b INTEGER",
    ] {
        run(&mut c, sql);
    }
    for sql in [
        "DROP TABLE nope",
        "ALTER TABLE nope ADD COLUMN b INTEGER",
        "COMMENT ON TABLE nope IS 'x'",
        "INSERT INTO nope VALUES (1)",
        "UPDATE nope SET a = 1",
        "DELETE FROM nope",
        "CREATE INDEX z ON nope (a)",
    ] {
        let error = error(&mut c, sql);
        assert!(error.contains("Table with name nope does not exist!"), "{sql}: {error}");
    }
}

#[test]
fn a_stored_sequence_does_not_advance_for_a_temporary_table() {
    let file = File::new("sequence");
    let mut c = file.read_only();
    run(&mut c, "CREATE TEMP TABLE m (a INTEGER)");
    refused(&mut c, "INSERT", "INSERT INTO m SELECT nextval('s')");
    refused(&mut c, "UPDATE", "UPDATE m SET a = nextval('s')");
    refused(&mut c, "CREATE", "CREATE TEMP TABLE n (a INTEGER DEFAULT nextval('s'))");
    // making a view does not advance it
    run(&mut c, "CREATE TEMP VIEW w AS SELECT nextval('s') AS a");
    // a temporary one does
    run(&mut c, "CREATE TEMP SEQUENCE ts");
    run(&mut c, "INSERT INTO m SELECT nextval('ts')");
    assert_eq!(one(&mut c, "SELECT a FROM m"), "1");
}

#[test]
fn temporary_entries_in_transactions() {
    let file = File::new("transaction");
    let mut c = file.read_only();
    run(&mut c, "CREATE TEMP TABLE m (a INTEGER)");
    run(&mut c, "BEGIN");
    run(&mut c, "INSERT INTO m VALUES (1)");
    run(&mut c, "DROP TABLE m");
    run(&mut c, "ROLLBACK");
    assert_eq!(one(&mut c, "SELECT count(*) FROM m"), "0");
    run(&mut c, "BEGIN READ ONLY");
    run(&mut c, "CREATE TEMP TABLE n (a INTEGER)");
    run(&mut c, "INSERT INTO n VALUES (1)");
    run(&mut c, "DROP TABLE m");
    run(&mut c, "COMMIT");
    assert_eq!(one(&mut c, "SELECT a FROM n"), "1");
    error(&mut c, "SELECT * FROM m");
    // a temporary entry is in no database, so the transaction can still write any one
    run(&mut c, "ATTACH ':memory:' AS other");
    run(&mut c, "BEGIN");
    run(&mut c, "DROP TABLE n");
    run(&mut c, "CREATE TABLE other.o (a INTEGER)");
    run(&mut c, "COMMIT");
    assert_eq!(one(&mut c, "SELECT count(*) FROM other.o"), "0");
}

/// The same for a database attached read-only, which the connection uses.
#[test]
fn an_attached_database() {
    let file = File::new("attached");
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    run(&mut c, &format!("ATTACH '{}' AS ro (READ_ONLY)", file.path().display()));
    run(&mut c, "DROP TABLE IF EXISTS ro.nope");
    refused(&mut c, "DROP", "DROP TABLE ro.t");
    run(&mut c, "USE ro");
    run(&mut c, "CREATE TEMP TABLE t (a INTEGER)");
    run(&mut c, "INSERT INTO t VALUES (3)");
    refused(&mut c, "INSERT", "INSERT INTO ro.t VALUES (3)");
    run(&mut c, "DROP TABLE t");
    refused(&mut c, "DROP", "DROP TABLE t");
    assert_eq!(one(&mut c, "SELECT a FROM t"), "1");
}
