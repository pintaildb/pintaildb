//! Changes that only the C++ baseline writes to a log: comments, a view's new name, fields of a STRUCT, a key added to a
//! table, and updates of STRUCTs. `tests/fixtures/log_changes.sh` makes the files.

mod common;

use pintaildb::{Connection, Database, ErrorKind};
use std::path::{Path, PathBuf};

const VERSIONS: [&str; 2] = ["v156", "v201"];

/// A copy of the file and its log, as opening it to write changes both.
fn copy(version: &str, name: &str) -> PathBuf {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let directory = common::directory("pintail-log-changes-");
    let path = directory.join(format!("{name}_{version}.db"));
    for end in ["", ".wal"] {
        let source = fixtures.join(format!("log_changes_{version}.db{end}"));
        std::fs::copy(source, directory.join(format!("{name}_{version}.db{end}"))).unwrap();
    }
    path
}

fn open(path: &Path, read_only: bool) -> (Database, Connection) {
    let database = Database::open(path, read_only).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let connection = database.connect().unwrap();
    (database, connection)
}

fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let text = |row: usize| -> Vec<String> {
        let values = result.collection.row(row).unwrap();
        values.iter().map(|v| v.try_to_string().unwrap()).collect()
    };
    (0..result.row_count()).map(|row| text(row).join("|")).collect()
}

fn check(c: &mut Connection, version: &str) {
    let mut same = |sql: &str, expected: &[&str]| assert_eq!(rows(c, sql), expected, "{version}: {sql}");
    same("FROM t ORDER BY i", &["0|0", "1|2", "2|4", "3|6"]);
    same(
        "SELECT comment FROM pintaildb_tables() WHERE table_name = 't' AND schema_name = 'main'",
        &["a table's comment"],
    );
    same(
        "SELECT comment IS NULL FROM pintaildb_tables() WHERE table_name = 'uncommented'",
        &["true"],
    );
    same(
        "SELECT table_name, column_name, comment FROM pintaildb_columns() WHERE comment IS NOT NULL ORDER BY ALL",
        &["t|k|a column", "v|n|a column of a view"],
    );
    for (function, comment) in [
        ("views", "a view"),
        ("indexes", "an index"),
        ("sequences", "a sequence"),
        ("types", "a type"),
    ] {
        let sql = format!("SELECT comment FROM pintaildb_{function}() WHERE comment IS NOT NULL");
        same(&sql, &[comment]);
    }
    same(
        "SELECT function_name, comment FROM pintaildb_functions() WHERE comment IS NOT NULL ORDER BY ALL",
        &["f|a macro", "g|a table macro"],
    );
    same("FROM renamed_to", &["7"]);
    same("FROM keyed ORDER BY i", &["1|1", "2|0", "3|1", "4|0", "5|1"]);
    same("SELECT j FROM keyed WHERE i = 5", &["1"]);
    same(
        "SELECT k, a::VARCHAR FROM fields ORDER BY k",
        &[
            "1|{'renamed': 1, 'added': 5}",
            "2|NULL",
            "3|{'renamed': 3, 'added': 5}",
            "4|{'renamed': 4, 'added': 44}",
        ],
    );
    same(
        "SELECT k, a::VARCHAR FROM updated ORDER BY k",
        &[
            "0|{'b': 0, 'c': {'d': d0, 'l': [0, 0]}}",
            "1|NULL",
            "2|{'b': 20, 'c': {'d': NULL, 'l': NULL}}",
            "3|{'b': 30, 'c': {'d': new, 'l': [3]}}",
            "4|{'b': NULL, 'c': NULL}",
            "5|{'b': 5, 'c': {'d': d5, 'l': [5, 5]}}",
            "6|{'b': 60, 'c': {'d': d60, 'l': [6, NULL]}}",
        ],
    );
    // nested schemas came with v2.0.0
    if version == "v201" {
        same("FROM a.b.t", &["1|5"]);
        same(
            "SELECT count(*) FROM pintaildb_tables() WHERE comment = 'in a nested schema'",
            &["1"],
        );
    }
    assert!(c.query("FROM renamed_from").is_err(), "{version}");
}

#[test]
fn logged_changes_are_replayed() {
    for version in VERSIONS {
        let (_database, mut c) = open(&copy(version, "read"), true);
        check(&mut c, version);
    }
}

/// The checkpoint writes what the log said to the file.
#[test]
fn logged_changes_stay_after_a_checkpoint() {
    for version in VERSIONS {
        let path = copy(version, "kept");
        {
            let (_database, mut c) = open(&path, false);
            check(&mut c, version);
            c.query("CHECKPOINT").unwrap();
        }
        let log = path.with_extension("db.wal");
        assert!(std::fs::metadata(log).map_or(0, |log| log.len()) == 0, "{version}");
        let (_database, mut c) = open(&path, false);
        check(&mut c, version);
    }
}

/// A key that the log adds refuses the rows it has, those of the log too.
#[test]
fn a_logged_key_is_enforced() {
    for version in VERSIONS {
        let (_database, mut c) = open(&copy(version, "keyed"), false);
        for taken in [1, 5] {
            let error = c.query(&format!("INSERT INTO keyed VALUES ({taken}, 9)")).unwrap_err();
            assert_eq!(error.kind, ErrorKind::Constraint, "{version}: {error}");
        }
        // the log deleted this one
        c.query("INSERT INTO keyed VALUES (0, 9)").unwrap();
    }
}
