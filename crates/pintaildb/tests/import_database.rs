//! IMPORT DATABASE is one statement: all of it is made, in the transaction it runs in, or nothing.

use pintaildb::{Connection, Database};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The folder that `importing_child` works in.
const FOLDER: &str = "PINTAILDB_IMPORT_FOLDER";

/// A new folder of the test, empty.
fn folder(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!("pintaildb_import_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

/// Writes what EXPORT DATABASE leaves in a folder, and gives the statement that imports it.
fn write(folder: &Path, schema: &str, load: &str) -> String {
    std::fs::write(folder.join("schema.sql"), schema).unwrap();
    std::fs::write(folder.join("load.sql"), load).unwrap();
    std::fs::write(folder.join("t.csv"), "1\n2\n").unwrap();
    std::fs::write(folder.join("bad.csv"), "1\nx\n").unwrap();
    format!("IMPORT DATABASE '{}'", folder.display())
}

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
}

fn fails(connection: &mut Connection, sql: &str, message: &str) {
    let error = connection.query(sql).map(|_| ()).expect_err(sql).to_string();
    assert!(error.contains(message), "{sql}: {error}");
}

fn count(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    result.value(0, 0).try_to_string().unwrap()
}

/// How many tables, views, schemas and sequences an import made.
fn entries(connection: &mut Connection) -> String {
    count(
        connection,
        "SELECT (SELECT count(*) FROM pintaildb_tables() WHERE table_name <> 'before') \
         + (SELECT count(*) FROM pintaildb_views() WHERE view_name = 'v') \
         + (SELECT count(*) FROM pintaildb_schemas() WHERE schema_name = 'u') \
         + (SELECT count(*) FROM pintaildb_sequences())",
    )
}

/// A connection to the file `a.db` of a folder, or to one whose default database is the attached file `other.db`.
fn open(folder: &Path, attached: bool) -> Connection {
    let mut connection = Database::open(folder.join("a.db"), false).unwrap().connect().unwrap();
    if attached {
        let other = folder.join("other.db");
        run(&mut connection, &format!("ATTACH '{}' AS other", other.display()));
        run(&mut connection, "USE other");
    }
    connection
}

const SCHEMA: &str = "CREATE SCHEMA u; CREATE SEQUENCE q; CREATE TABLE t (i INTEGER); CREATE TABLE u.t (i INTEGER); \
                      CREATE VIEW v AS SELECT * FROM t;";
const LOAD: &str = "COPY t FROM 't.csv' (FORMAT csv); COPY u.t FROM 't.csv' (FORMAT csv);";

#[test]
fn an_import_that_fails_leaves_nothing() {
    let schema_fails = format!("{SCHEMA} CREATE TABLE before (i INTEGER);");
    // (the rows that go to a table that was there have to go too)
    let load_fails = format!("COPY before FROM 't.csv' (FORMAT csv); {LOAD} COPY u.t FROM 'bad.csv' (FORMAT csv);");
    for (name, schema, load, message) in [
        ("schema", schema_fails.as_str(), LOAD, "already exists"),
        ("load", SCHEMA, load_fails.as_str(), "Could not convert"),
    ] {
        for attached in [false, true] {
            let folder = folder(name);
            let import = write(&folder, schema, load);
            let nothing = |connection: &mut Connection, when: &str| {
                assert_eq!(entries(connection), "0", "{name}, attached {attached}, {when}");
                let rows = count(connection, "SELECT sum(i) FROM before");
                assert_eq!(rows, "7", "{name}, attached {attached}, {when}");
            };
            let mut connection = open(&folder, attached);
            run(&mut connection, "CREATE TABLE before AS SELECT 7 AS i");
            fails(&mut connection, &import, message);
            nothing(&mut connection, "alone");
            // it ended its transaction
            run(&mut connection, "BEGIN");
            fails(&mut connection, &import, message);
            fails(&mut connection, "SELECT 1", "ransaction");
            run(&mut connection, "ROLLBACK");
            nothing(&mut connection, "in a transaction");
            drop(connection);
            nothing(&mut open(&folder, attached), "opened again");
            std::fs::remove_dir_all(&folder).unwrap();
        }
    }
}

#[test]
fn an_import_goes_with_its_transaction() {
    for attached in [false, true] {
        let folder = folder("transaction");
        let import = write(&folder, SCHEMA, LOAD);
        let mut connection = open(&folder, attached);
        run(&mut connection, "BEGIN");
        run(&mut connection, &import);
        assert_eq!(count(&mut connection, "SELECT sum(i) FROM u.t"), "3");
        run(&mut connection, "ROLLBACK");
        assert_eq!(entries(&mut connection), "0", "attached {attached}");
        for sql in ["BEGIN", &import, "INSERT INTO u.t VALUES (4)", "COMMIT"] {
            run(&mut connection, sql);
        }
        drop(connection);
        let mut connection = open(&folder, attached);
        assert_eq!(entries(&mut connection), "5", "attached {attached}");
        assert_eq!(count(&mut connection, "SELECT sum(i) FROM v"), "3");
        assert_eq!(count(&mut connection, "SELECT sum(i) FROM u.t"), "7");
        drop(connection);
        std::fs::remove_dir_all(&folder).unwrap();
    }
}

#[test]
fn an_import_alone_is_there_after_opening_again() {
    for attached in [false, true] {
        let folder = folder("alone");
        let import = write(&folder, SCHEMA, LOAD);
        run(&mut open(&folder, attached), &import);
        let mut connection = open(&folder, attached);
        assert_eq!(entries(&mut connection), "5", "attached {attached}");
        assert_eq!(count(&mut connection, "SELECT sum(i) FROM v"), "3");
        assert_eq!(count(&mut connection, "SELECT sum(i) FROM u.t"), "3");
        assert_eq!(count(&mut connection, "SELECT nextval('q')"), "1");
        drop(connection);
        std::fs::remove_dir_all(&folder).unwrap();
    }
}

/// The file that is killed in the middle of an import, with small row groups and blocks, so that many are written.
fn open_small(folder: &Path) -> Connection {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let file = folder.join("killed.db");
    let options = "ROW_GROUP_SIZE 2048, BLOCK_SIZE 16384";
    run(
        &mut connection,
        &format!("ATTACH '{}' AS f ({options}); USE f", file.display()),
    );
    connection
}

/// Imports once and says when it starts and ends. Run by `a_killed_import_leaves_all_or_nothing`.
#[test]
#[ignore = "a_killed_import_leaves_all_or_nothing runs it and kills it"]
fn importing_child() {
    let Some(folder) = std::env::var_os(FOLDER) else {
        return;
    };
    let folder = PathBuf::from(folder);
    let mut connection = open_small(&folder);
    println!("\nstarted");
    run(&mut connection, &format!("IMPORT DATABASE '{}'", folder.display()));
    println!("\nended");
}

#[test]
fn a_killed_import_leaves_all_or_nothing() {
    let folder = folder("killed");
    let (mut schema, mut load) = (String::new(), String::new());
    for n in 0..5 {
        schema += &format!("CREATE TABLE t{n} (i BIGINT, s VARCHAR);");
        load += &format!("COPY t{n} FROM 'rows.csv' (FORMAT csv);");
    }
    write(&folder, &schema, &load);
    run(
        &mut Database::open_in_memory().unwrap().connect().unwrap(),
        &format!(
            "COPY (SELECT i, md5(i::VARCHAR) FROM range(20000) r(i)) TO '{}' (FORMAT csv, HEADER false)",
            folder.join("rows.csv").display()
        ),
    );
    // the time that an import takes, and then kills at each twentieth of it, and around its end
    let mut whole = Duration::ZERO;
    let mut in_the_middle = 0;
    for round in 0..=24 {
        for file in ["killed.db", "killed.db.wal"] {
            let _ = std::fs::remove_file(folder.join(file));
        }
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "importing_child", "--ignored", "--nocapture"])
            .env(FOLDER, &folder)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines().map(Result::unwrap);
        assert!(lines.any(|line| line == "started"), "round {round}");
        let start = Instant::now();
        let mut ended = false;
        if round == 0 {
            ended = lines.any(|line| line == "ended");
            assert!(ended, "the import failed");
            whole = start.elapsed();
        } else {
            std::thread::sleep(whole * round / 20);
        }
        let _ = child.kill();
        child.wait().unwrap();
        ended |= lines.any(|line| line == "ended");
        let mut connection = open_small(&folder);
        let tables = count(&mut connection, "SELECT count(*) FROM pintaildb_tables()");
        println!("round {round}: ended {ended}, {tables} tables, an import takes {whole:?}");
        if tables == "0" {
            assert!(!ended, "round {round}: the import is gone");
            in_the_middle += 1;
            continue;
        }
        assert_eq!(tables, "5", "round {round}");
        for n in 0..5 {
            let rows = format!("SELECT count(*) || ' ' || sum(i) || ' ' || bool_and(s = md5(i::VARCHAR)) FROM t{n}");
            assert_eq!(
                count(&mut connection, &rows),
                "20000 199990000 true",
                "round {round}, t{n}"
            );
        }
    }
    assert!(in_the_middle > 0, "no import was killed in the middle");
    std::fs::remove_dir_all(&folder).unwrap();
}

/// USE finds a schema that the transaction made, in the default database or another, and not one that it dropped.
#[test]
fn a_transaction_uses_a_schema_it_made() {
    let folder = folder("use");
    let import = write(
        &folder,
        "CREATE SCHEMA u; USE u; CREATE TABLE t (i INTEGER);",
        "COPY t FROM 't.csv' (FORMAT csv);",
    );
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    run(&mut connection, &import);
    assert_eq!(count(&mut connection, "SELECT sum(i) FROM memory.u.t"), "3");
    run(&mut connection, "USE memory.main");
    run(&mut connection, "ATTACH ':memory:' AS other");
    for (made, used, table) in [("v", "v", "memory.v.t"), ("other.v", "other.v", "other.v.t")] {
        for sql in [
            "BEGIN",
            &format!("CREATE SCHEMA {made}"),
            &format!("USE {used}"),
            "CREATE TABLE t AS SELECT 5 AS i",
        ] {
            run(&mut connection, sql);
        }
        run(&mut connection, "COMMIT");
        assert_eq!(count(&mut connection, &format!("SELECT sum(i) FROM {table}")), "5");
        run(&mut connection, "USE memory.main");
        run(&mut connection, "BEGIN");
        run(&mut connection, &format!("DROP SCHEMA {made} CASCADE"));
        fails(&mut connection, &format!("USE {used}"), "found");
        run(&mut connection, "ROLLBACK");
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn an_import_has_no_transaction_of_its_own() {
    let folder = folder("own");
    let import = write(
        &folder,
        "CREATE TABLE t (i INTEGER); COMMIT; CREATE TABLE v (i INTEGER);",
        "",
    );
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    fails(&mut connection, &import, "cannot contain a transaction statement");
    assert_eq!(entries(&mut connection), "0");
    std::fs::remove_dir_all(&folder).unwrap();
}
