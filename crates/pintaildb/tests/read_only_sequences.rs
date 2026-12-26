//! `nextval` and `setval` of a sequence that is stored in a database open read-only are errors, as they would write it.
//! The expected results are those of DuckDB 2.0.1.

use pintaildb::{Connection, Database};
use std::path::PathBuf;

/// A database file in a folder of its own, deleted at the end.
struct File(PathBuf);

impl File {
    fn new(test: &str) -> Self {
        let directory =
            std::env::temp_dir().join(format!("pintaildb-read-only-sequences-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let file = Self(directory);
        let mut connection = file.open(false);
        for sql in [
            "CREATE SEQUENCE sq",
            "SELECT nextval('sq')",
            "CREATE TABLE t (a BIGINT DEFAULT nextval('sq'))",
            "INSERT INTO t VALUES (7)",
            "CREATE VIEW sv AS SELECT nextval('sq') AS n",
            "CREATE MACRO sm() AS nextval('sq')",
        ] {
            run(&mut connection, sql);
        }
        file
    }

    fn path(&self) -> PathBuf {
        self.0.join("ro.db")
    }

    fn open(&self, read_only: bool) -> Connection {
        Database::open(self.path(), read_only).unwrap().connect().unwrap()
    }

    /// A connection to a database in memory with this one attached read-only as `r`.
    fn attached(&self) -> Connection {
        let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
        run(
            &mut connection,
            &format!("ATTACH '{}' AS r (READ_ONLY)", self.path().display()),
        );
        connection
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

fn refused_on(connection: &mut Connection, database: &str, statement_type: &str, sql: &str) {
    assert_eq!(
        error(connection, sql),
        format!(
            "Invalid Input Error: Cannot execute statement of type \"{statement_type}\" on database \"{database}\" \
             which is attached in read-only mode!"
        ),
        "{sql}"
    );
}

fn refused(connection: &mut Connection, statement_type: &str, sql: &str) {
    refused_on(connection, "ro", statement_type, sql);
}

#[test]
fn queries() {
    let file = File::new("queries");
    let mut c = file.open(true);
    let csv = file.0.join("rows.csv");
    for (statement_type, sql) in [
        ("SELECT", "SELECT nextval('sq')"),
        ("SELECT", "SELECT nextval('main.sq')"),
        ("SELECT", "SELECT nextval('ro.sq')"),
        ("SELECT", "SELECT nextval('s' || 'q')"),
        ("SELECT", "SELECT setval('sq', 5)"),
        ("SELECT", "SELECT nextval('sq') WHERE false"),
        ("SELECT", "SELECT nextval('sq') FROM t"),
        ("SELECT", "SELECT count(*) FROM (SELECT nextval('sq'))"),
        ("SELECT", "SELECT 1 WHERE EXISTS (SELECT nextval('sq'))"),
        ("SELECT", "WITH x AS (SELECT nextval('sq') AS n) SELECT n FROM x"),
        ("SELECT", "SELECT n FROM sv"),
        ("SELECT", "SELECT sm()"),
        ("SELECT", "DESCRIBE SELECT nextval('sq')"),
        ("EXPLAIN", "EXPLAIN SELECT nextval('sq')"),
        ("EXPLAIN", "EXPLAIN ANALYZE SELECT nextval('sq')"),
        ("CALL", "CALL range(nextval('sq'))"),
        ("SET", "SET VARIABLE x = nextval('sq')"),
        ("COPY", &format!("COPY (SELECT nextval('sq')) TO '{}'", csv.display())),
    ] {
        refused(&mut c, statement_type, sql);
    }
    assert!(!csv.exists());
    // the sequence stayed where it was, also for who can write it
    assert_eq!(one(&mut c, "SELECT currval('sq')"), "1");
    drop(c);
    assert_eq!(one(&mut file.open(false), "SELECT nextval('sq')"), "2");
}

#[test]
fn what_advances_no_stored_sequence_runs() {
    let file = File::new("allowed");
    let mut c = file.open(true);
    assert_eq!(one(&mut c, "SELECT currval('sq')"), "1");
    assert_eq!(one(&mut c, "SELECT nextval(NULL) IS NULL"), "true");
    run(&mut c, "CREATE TEMP MACRO current() AS currval('sq')");
    assert_eq!(one(&mut c, "SELECT current()"), "1");
    // the table's default is not used
    assert_eq!(one(&mut c, "SELECT a FROM t"), "7");
    run(&mut c, "CREATE TEMP SEQUENCE ts");
    assert_eq!(one(&mut c, "SELECT nextval('ts')"), "1");
    assert_eq!(one(&mut c, "SELECT setval('ts', 9)"), "9");
    assert_eq!(one(&mut c, "SELECT nextval('ts')"), "10");
    // a temporary sequence comes before a stored one of its name
    run(&mut c, "CREATE TEMP SEQUENCE sq START 50");
    assert_eq!(one(&mut c, "SELECT nextval('sq')"), "50");
    run(&mut c, "DROP SEQUENCE sq");
    refused(&mut c, "SELECT", "SELECT nextval('sq')");
    // a sequence that is not there is not found
    let missing = error(&mut c, "SELECT nextval('nope')");
    assert!(missing.contains("Sequence with name nope does not exist!"), "{missing}");
}

#[test]
fn views_and_macros() {
    let file = File::new("views");
    let mut c = file.open(true);
    run(&mut c, "CREATE TEMP VIEW v AS SELECT nextval('sq') AS n");
    run(&mut c, "COMMENT ON COLUMN v.n IS 'x'");
    refused(&mut c, "SELECT", "SELECT n FROM v");
    refused(&mut c, "CREATE", "CREATE TEMP MACRO m() AS nextval('sq')");
    refused(&mut c, "CREATE", "CREATE TEMP MACRO m() AS TABLE SELECT nextval('sq')");
    refused(&mut c, "CREATE", "CREATE TEMP TABLE m AS SELECT nextval('sq') AS a");
    // listing a view does not advance the sequence it calls
    for view in ["v", "sv"] {
        for sql in [
            format!("SELECT column_name FROM pintaildb_columns() WHERE table_name = '{view}'"),
            format!("SELECT column_names[1] FROM (SHOW ALL TABLES) WHERE name = '{view}'"),
            format!("SELECT name FROM pragma_table_info('{view}')"),
        ] {
            assert_eq!(one(&mut c, &sql), "n", "{sql}");
        }
        run(&mut c, &format!("PRAGMA table_info('{view}')"));
        refused(&mut c, "SELECT", &format!("DESCRIBE {view}"));
        let sql = format!("SELECT column_count FROM pintaildb_views() WHERE view_name = '{view}'");
        assert_eq!(one(&mut c, &sql), "1", "{sql}");
    }
    refused(
        &mut c,
        "SELECT",
        "SELECT n, (SELECT count(*) FROM pintaildb_columns()) FROM sv",
    );
    refused(
        &mut c,
        "SELECT",
        "SELECT (SELECT count(*) FROM pintaildb_columns()), n FROM sv",
    );
}

/// A default only names the sequence: the statements that write the table would advance it.
#[test]
fn defaults_of_temporary_tables() {
    let file = File::new("defaults");
    let mut c = file.open(true);
    let csv = file.0.join("rows.csv");
    std::fs::write(&csv, "a,b\n1,1\n").unwrap();
    run(&mut c, "CREATE TEMP TABLE m (a INTEGER, b INTEGER)");
    run(&mut c, "INSERT INTO m VALUES (1, 1)");
    run(&mut c, "ALTER TABLE m ALTER a SET DEFAULT nextval('sq')");
    let merge = "MERGE INTO m USING (SELECT 5 AS x) s ON m.b = s.x WHEN NOT MATCHED THEN INSERT";
    for (statement_type, sql) in [
        ("INSERT", "INSERT INTO m (b) VALUES (1)"),
        ("INSERT", "INSERT INTO m DEFAULT VALUES"),
        ("INSERT", "INSERT INTO m SELECT 1, 2"),
        // it counts even where every column has a value
        ("INSERT", "INSERT INTO m VALUES (5, 6)"),
        ("UPDATE", "UPDATE m SET a = DEFAULT"),
        ("UPDATE", "UPDATE m SET b = 2"),
        ("MERGE_INTO", &format!("{merge} (b) VALUES (2)")),
        ("MERGE_INTO", &format!("{merge} VALUES (1, 2)")),
        ("COPY", &format!("COPY m FROM '{}'", csv.display())),
    ] {
        refused(&mut c, statement_type, sql);
    }
    assert_eq!(one(&mut c, "SELECT count(*) FROM m"), "1");
    run(&mut c, "ALTER TABLE m ALTER a DROP DEFAULT");
    run(&mut c, "INSERT INTO m (b) VALUES (2)");
    // a temporary sequence can advance
    run(&mut c, "CREATE TEMP SEQUENCE ts START 30");
    run(&mut c, "ALTER TABLE m ALTER a SET DEFAULT nextval('ts')");
    run(&mut c, "INSERT INTO m (b) VALUES (3)");
    assert_eq!(one(&mut c, "SELECT a FROM m WHERE b = 3"), "30");
    // the new column has a value in every row
    let added = error(&mut c, "ALTER TABLE m ADD COLUMN c INTEGER DEFAULT nextval('sq')");
    assert!(added.contains("which is attached in read-only mode!"), "{added}");
}

#[test]
fn prepared_statements() {
    let file = File::new("prepared");
    let mut c = file.open(true);
    run(&mut c, "PREPARE p AS SELECT nextval('sq')");
    refused(&mut c, "EXECUTE", "EXECUTE p");
    refused(&mut c, "EXPLAIN", "EXPLAIN EXECUTE p");
    run(&mut c, "EXPLAIN PREPARE q AS SELECT nextval('sq')");
    run(&mut c, "PREPARE named AS SELECT nextval(?)");
    refused(&mut c, "EXECUTE", "EXECUTE named('sq')");
    run(&mut c, "CREATE TEMP SEQUENCE ts");
    assert_eq!(one(&mut c, "EXECUTE named('ts')"), "1");
    // the statement after it is no EXECUTE
    refused(&mut c, "SELECT", "SELECT nextval('sq')");
}

#[test]
fn an_attached_database() {
    let file = File::new("attached");
    let mut c = file.attached();
    run(&mut c, "CREATE TABLE a (i INTEGER, j INTEGER)");
    run(&mut c, "CREATE SEQUENCE o");
    run(&mut c, "CREATE VIEW v AS SELECT nextval('r.sq') AS n");
    run(&mut c, "PREPARE p AS SELECT nextval('r.sq')");
    for (statement_type, sql) in [
        ("SELECT", "SELECT nextval('r.sq')"),
        ("SELECT", "SELECT setval('r.sq', 4)"),
        ("SELECT", "SELECT nextval('o'), nextval('r.sq')"),
        ("SELECT", "SELECT n FROM r.sv"),
        ("SELECT", "SELECT n FROM v"),
        ("EXECUTE", "EXECUTE p"),
        ("INSERT", "INSERT INTO a (i) SELECT nextval('r.sq')"),
        ("CREATE", "CREATE TABLE b AS SELECT nextval('r.sq') AS i"),
        ("CREATE", "CREATE TABLE b (i INTEGER DEFAULT nextval('r.sq'))"),
        ("CREATE", "CREATE MACRO m() AS nextval('r.sq')"),
    ] {
        refused_on(&mut c, "r", statement_type, sql);
    }
    // the other statements name the database it is attached as, too
    refused_on(&mut c, "r", "INSERT", "INSERT INTO r.t VALUES (1)");
    assert_eq!(one(&mut c, "SELECT currval('r.sq')"), "1");
    run(&mut c, "ALTER TABLE a ALTER i SET DEFAULT nextval('r.sq')");
    refused_on(&mut c, "r", "INSERT", "INSERT INTO a (j) VALUES (1)");
    run(&mut c, "USE r");
    refused_on(&mut c, "r", "SELECT", "SELECT nextval('sq')");
    run(&mut c, "USE memory");
    // one of the writable database does advance
    assert_eq!(one(&mut c, "SELECT nextval('o') > 0"), "true");
}

/// Listing views writes no database, though one of them calls a sequence of `r`.
#[test]
fn transactions() {
    let file = File::new("transactions");
    let mut c = file.attached();
    run(&mut c, "CREATE SEQUENCE o");
    run(&mut c, "BEGIN");
    run(&mut c, "SELECT * FROM pintaildb_columns()");
    assert_eq!(one(&mut c, "SELECT nextval('o')"), "1");
    run(&mut c, "COMMIT");
    run(&mut c, "BEGIN");
    refused_on(&mut c, "r", "SELECT", "SELECT nextval('r.sq')");
    run(&mut c, "ROLLBACK");
    assert_eq!(one(&mut c, "SELECT nextval('o')"), "2");
}
