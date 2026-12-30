//! A macro keeps the types of its parameters and of what it returns as they were when it was created. Up to 0.3.0 it had
//! their names, which were looked up at every commit: once a type was dropped, or if only the session knew it, every
//! later commit of the database failed until the macro was dropped. `DEFAULT (SHOW TABLES)` had the same effect.

use pintaildb::{Connection, Database};
use std::io::Read;
use std::path::{Path, PathBuf};

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn value(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.value(0, 0).try_to_string().unwrap()
}

fn error(connection: &mut Connection, sql: &str) -> String {
    match connection.query(sql) {
        Ok(_) => panic!("{sql} should fail"),
        Err(error) => error.to_string(),
    }
}

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("macro_types_{name}"));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Folder(path)
    }

    fn file(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_string()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The database in `path` as `d`.
fn attach(path: &str, options: &str) -> (Database, Connection) {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    run(&mut connection, &format!("ATTACH '{path}' AS d {options}; USE d"));
    (database, connection)
}

/// What happens to the type of `m`'s parameter.
const CHANGES: [&str; 7] = [
    "CREATE MACRO m(p e) AS p; DROP TYPE e",
    "CREATE MACRO m(p e) AS p; DROP TYPE e CASCADE",
    "CREATE MACRO m(p e) AS p; DROP TYPE e; CREATE TYPE e AS ENUM ('other')",
    "CREATE MACRO m(p e) AS p; DROP TYPE e; COMMENT ON MACRO m IS 'a comment'",
    "BEGIN; CREATE MACRO m(p e) AS p; DROP TYPE e; COMMIT",
    "BEGIN; CREATE MACRO m(p e) AS p; DROP TYPE e CASCADE; COMMIT",
    "CREATE MACRO m(p s.e) AS p; DROP SCHEMA s CASCADE; COMMENT ON MACRO m IS 'a comment'",
];

const PARAMETER: &str = "SELECT parameter_types[1] FROM pintaildb_functions() WHERE function_name = 'm'";

#[test]
fn a_macro_keeps_the_types_it_was_created_with() {
    let folder = Folder::new("dropped");
    for version in ["v1.4.0", "v2.0.0", "v2.1.0"] {
        for (at, change) in CHANGES.iter().enumerate() {
            let context = format!("{version}: {change}");
            let path = folder.file(&format!("{version}_{at}.db"));
            {
                let (database, mut c) = attach(&path, &format!("(STORAGE_VERSION '{version}')"));
                let mut second = database.connect().unwrap();
                run(
                    &mut c,
                    "SET checkpoint_threshold = '1TB'; CREATE TABLE t(i INTEGER); CREATE SCHEMA s; \
                     CREATE TYPE e AS ENUM ('a', 'b'); CREATE TYPE s.e AS ENUM ('a', 'b')",
                );
                run(&mut c, change);
                run(&mut second, "INSERT INTO d.t VALUES (1)");
                assert_eq!(value(&mut c, "SELECT m('b'::ENUM ('a', 'b'))"), "b", "{context}");
                assert_eq!(value(&mut c, PARAMETER), "ENUM('a', 'b')", "{context}");
                // as a killed process leaves it
                let killed = folder.file("killed.db");
                std::fs::copy(&path, &killed).unwrap();
                std::fs::copy(format!("{path}.wal"), format!("{killed}.wal")).unwrap();
                run(&mut second, "CHECKPOINT d; INSERT INTO d.t VALUES (2)");

                let (_database, mut c) = attach(&killed, "");
                assert_eq!(value(&mut c, "SELECT list(i)::VARCHAR FROM t"), "[1]", "{context}");
                assert_eq!(value(&mut c, "SELECT m('b'::ENUM ('a', 'b'))"), "b", "{context}");
            }
            let mut c = Database::open(&path, false).unwrap().connect().unwrap();
            assert_eq!(value(&mut c, "SELECT list(i)::VARCHAR FROM t"), "[1, 2]", "{context}");
            assert_eq!(value(&mut c, "SELECT m('b'::ENUM ('a', 'b'))"), "b", "{context}");
            assert_eq!(value(&mut c, PARAMETER), "ENUM('a', 'b')", "{context}");
            run(&mut c, "DROP MACRO m; CHECKPOINT");
        }
    }
}

/// `RETURNS` is stored from v2.1.0 on. A type of the session alone, such as one of `CREATE TEMP TYPE`, can be used, too.
#[test]
fn what_a_macro_returns_and_types_of_the_session() {
    let folder = Folder::new("returns");
    let creates = [
        (
            "CREATE MACRO m(p) RETURNS e AS p; DROP TYPE e",
            "SELECT m('b')::VARCHAR",
            "b",
        ),
        (
            "CREATE TEMP TYPE own AS ENUM ('b'); CREATE MACRO m(p) RETURNS own AS p",
            "SELECT m('b')::VARCHAR",
            "b",
        ),
        (
            "CREATE TEMP TYPE own AS ENUM ('b'); CREATE MACRO m(p own) AS p",
            "SELECT m('b'::ENUM ('b'))::VARCHAR",
            "b",
        ),
    ];
    for (at, (create, call, expected)) in creates.into_iter().enumerate() {
        let path = folder.file(&format!("{at}.db"));
        {
            let (_database, mut c) = attach(&path, "(STORAGE_VERSION 'v2.1.0')");
            run(&mut c, "CREATE TABLE t(i INTEGER); CREATE TYPE e AS ENUM ('a', 'b')");
            run(&mut c, create);
            run(&mut c, "INSERT INTO t VALUES (1)");
            assert_eq!(value(&mut c, call), expected, "{create}");
        }
        let (_database, mut c) = attach(&path, "");
        assert_eq!(value(&mut c, "SELECT count(*) FROM t"), "1", "{create}");
        assert_eq!(value(&mut c, call), expected, "{create}");
    }
}

#[test]
fn a_default_has_no_subquery() {
    let folder = Folder::new("default");
    let path = folder.file("d.db");
    {
        let (_database, mut c) = attach(&path, "");
        run(&mut c, "CREATE TABLE t(i INTEGER)");
        for sql in [
            "CREATE TABLE bad(i INTEGER DEFAULT (SHOW TABLES))",
            "CREATE TABLE bad(i INTEGER DEFAULT ((SELECT 1)))",
            "CREATE TABLE bad(i BOOLEAN DEFAULT (EXISTS (DESCRIBE t)))",
            "ALTER TABLE t ALTER i SET DEFAULT (SHOW TABLES)",
            "ALTER TABLE t ADD COLUMN j INTEGER DEFAULT (1 + (SELECT 1))",
        ] {
            let message = error(&mut c, sql);
            assert!(
                message.contains("DEFAULT value cannot contain subqueries"),
                "{sql}: {message}"
            );
        }
        run(&mut c, "INSERT INTO t VALUES (1)");
    }
    let (_database, mut c) = attach(&path, "");
    assert_eq!(value(&mut c, "SELECT count(*) FROM t"), "1");
}

/// Files that 0.3.0 wrote, with such defaults and a macro `m(p e)` whose type `e` was dropped: `log` has all of it in its
/// log, `file` in the file. They open, can be written to, and the macro and the defaults can be dropped.
#[test]
fn files_of_an_older_version() {
    let folder = Folder::new("older");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/macro_types");
    for name in ["log.db", "log.db.wal", "file.db"] {
        let packed = std::fs::File::open(fixtures.join(format!("{name}.gz"))).unwrap();
        let mut bytes = Vec::new();
        flate2::read::GzDecoder::new(packed).read_to_end(&mut bytes).unwrap();
        std::fs::write(folder.file(name), bytes).unwrap();
    }
    for name in ["log.db", "file.db"] {
        let path = folder.file(name);
        for step in ["as it was left", "saved again"] {
            let mut c = Database::open(&path, false).unwrap().connect().unwrap();
            assert_eq!(
                value(&mut c, "SELECT list(t)::VARCHAR FROM t"),
                "[{'a': 1, 'one': 1, 'i': 7}]",
                "{name}, {step}"
            );
            assert_eq!(
                value(&mut c, "SELECT list(u)::VARCHAR FROM u"),
                "[{'x': 7, 'y': 2}, {'x': 8, 'y': 3}]",
                "{name}, {step}"
            );
            assert_eq!(value(&mut c, "SELECT m('b'::ENUM ('a', 'b'))"), "b", "{name}, {step}");
            assert_eq!(value(&mut c, PARAMETER), "ENUM('a', 'b')", "{name}, {step}");
            run(&mut c, "CREATE TABLE new(i INTEGER); DROP TABLE new; CHECKPOINT");
        }
        {
            let mut c = Database::open(&path, false).unwrap().connect().unwrap();
            run(
                &mut c,
                "ALTER TABLE t ALTER i DROP DEFAULT; ALTER TABLE t ALTER one SET DEFAULT 3; INSERT INTO t(a) VALUES (2)",
            );
        }
        let mut c = Database::open(&path, false).unwrap().connect().unwrap();
        assert_eq!(
            value(&mut c, "SELECT list(t ORDER BY a)::VARCHAR FROM t"),
            "[{'a': 1, 'one': 1, 'i': 7}, {'a': 2, 'one': 3, 'i': NULL}]",
            "{name}"
        );
        run(&mut c, "DROP MACRO m; DROP TABLE t; DROP TABLE u; CHECKPOINT");
    }
}
