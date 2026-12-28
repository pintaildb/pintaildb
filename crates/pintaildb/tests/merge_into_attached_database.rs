//! A MERGE runs in the database of its target, as an UPDATE does: it is saved there, rolled back there, and refused
//! where that database is read-only. Reading the database afterwards saves what is pending in it, so each case is
//! tested without and with a read before the file is opened again.

use std::path::{Path, PathBuf};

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

/// A folder with `m.db`, whose `t` has the rows 1 and 3, `b.db`, whose `x` has 1 and 2, and `c.db` with `z` as `t`.
struct Files(PathBuf);

impl Files {
    fn new(name: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("pintaildb-merge-attached-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let files = Files(folder);
        let mut c = files.connect("");
        for sql in [
            "CREATE TABLE t AS SELECT 1 AS i, 10 AS j UNION ALL SELECT 3, 30",
            "CREATE TABLE c.z AS FROM t",
            "CREATE TABLE b.x AS SELECT 1 AS i, 70 AS j UNION ALL SELECT 2, 70",
            "CREATE TABLE b.y AS FROM t",
        ] {
            rows(&mut c, sql);
        }
        files
    }

    fn path(&self, name: &str) -> String {
        Path::new(&self.0).join(name).to_str().unwrap().to_string()
    }

    /// `m.db` with the other two attached, `b` with `options`.
    fn connect(&self, options: &str) -> Connection {
        let mut c = Database::open(self.path("m.db"), false).unwrap().connect().unwrap();
        rows(&mut c, &format!("ATTACH '{}' AS b {options}", self.path("b.db")));
        rows(&mut c, &format!("ATTACH '{}' AS c", self.path("c.db")));
        c
    }

    /// `x` as `b.db` has it when it is opened on its own.
    fn saved(&self) -> String {
        let mut c = Database::open(self.path("b.db"), false).unwrap().connect().unwrap();
        rows(&mut c, "SELECT i, j FROM x ORDER BY i")
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const BEFORE: &str = "1|70\n2|70";
const MERGE: &str = "MERGE INTO b.x USING t AS q ON q.i = x.i \
                     WHEN MATCHED THEN UPDATE SET j = q.j WHEN NOT MATCHED THEN INSERT VALUES (q.i, q.j)";
const MERGED: &str = "1|10\n2|70\n3|30";

/// Runs `statements`, with a read of `b` after them or not, and compares what `b.db` has after it is opened again.
fn saves(name: &str, statements: &[&str], expected: &str) {
    for read in [false, true] {
        let files = Files::new(&format!("{name}-{read}"));
        {
            let mut c = files.connect("");
            for sql in statements {
                rows(&mut c, sql);
            }
            if read {
                assert_eq!(
                    rows(&mut c, "SELECT i, j FROM b.x ORDER BY i"),
                    expected,
                    "{statements:?}"
                );
            }
        }
        assert_eq!(files.saved(), expected, "{statements:?}, read: {read}");
    }
}

#[test]
fn a_merge_is_saved() {
    let actions = "WHEN MATCHED THEN UPDATE SET j = q.j WHEN NOT MATCHED THEN INSERT VALUES (q.i, q.j)";
    let into = |target: &str, source: &str| format!("MERGE INTO {target} USING {source} AS q ON q.i = x.i {actions}");
    for (at, (sql, expected)) in [
        (into("b.x", "t"), MERGED),
        (into("b.main.x", "m.main.t"), MERGED),
        (into("b.x", "b.y"), MERGED),
        (into("b.x", "c.z"), MERGED),
        (into("b.x", "(SELECT * FROM t)"), MERGED),
        (format!("{} RETURNING i", into("b.x", "t")), MERGED),
        (
            format!("WITH q AS (FROM t) MERGE INTO b.x USING q ON q.i = x.i {actions}"),
            MERGED,
        ),
        (
            format!(
                "WITH q AS (INSERT INTO b.y VALUES (9, 9) RETURNING i, j) MERGE INTO b.x USING q ON q.i = x.i {actions}"
            ),
            "1|70\n2|70\n9|9",
        ),
        (format!("EXPLAIN ANALYZE {MERGE}"), MERGED),
        (
            "MERGE INTO b.x USING t AS q ON q.i = x.i WHEN MATCHED THEN DELETE".to_string(),
            "2|70",
        ),
        (
            "MERGE INTO b.x USING t AS q ON q.i = x.i WHEN NOT MATCHED BY SOURCE THEN DELETE".to_string(),
            "1|70",
        ),
        (
            "MERGE INTO b.x USING t AS q ON q.i = x.i WHEN NOT MATCHED BY SOURCE THEN UPDATE SET j = 0".to_string(),
            "1|70\n2|0",
        ),
        (
            "MERGE INTO b.x USING t AS q ON q.i = x.i WHEN MATCHED THEN DO NOTHING".to_string(),
            BEFORE,
        ),
    ]
    .iter()
    .enumerate()
    {
        saves(&format!("saved-{at}"), &[sql], expected);
    }
}

#[test]
fn however_the_connection_goes_on() {
    saves("commit", &["BEGIN", MERGE, "COMMIT"], MERGED);
    saves("checkpoint-b", &[MERGE, "CHECKPOINT b"], MERGED);
    saves("checkpoint", &[MERGE, "CHECKPOINT"], MERGED);
    saves("rollback", &["BEGIN", MERGE, "ROLLBACK"], BEFORE);
    saves("two", &["BEGIN", "UPDATE b.x SET j = 5", MERGE, "ROLLBACK"], BEFORE);
    for (name, statements, expected) in [
        ("detach", vec![MERGE, "DETACH b"], MERGED),
        ("commit-detach", vec!["BEGIN", MERGE, "COMMIT", "DETACH b"], MERGED),
        ("rollback-detach", vec!["BEGIN", MERGE, "ROLLBACK", "DETACH b"], BEFORE),
    ] {
        let files = Files::new(name);
        let mut c = files.connect("");
        for sql in statements {
            rows(&mut c, sql);
        }
        assert_eq!(files.saved(), expected, "{name}");
    }
}

/// The log has it as soon as the statement is done: a copy of the files at that moment is what a crash leaves.
#[test]
fn a_merge_is_in_the_log() {
    for (name, statements, expected) in [
        ("log", vec![MERGE], MERGED),
        ("log-commit", vec!["BEGIN", MERGE, "COMMIT"], MERGED),
        ("log-rollback", vec!["BEGIN", MERGE, "ROLLBACK"], BEFORE),
    ] {
        let files = Files::new(name);
        let mut c = files.connect("");
        for sql in statements {
            rows(&mut c, sql);
        }
        std::fs::copy(files.path("b.db"), files.path("crash.db")).unwrap();
        if Path::new(&files.path("b.db.wal")).exists() {
            std::fs::copy(files.path("b.db.wal"), files.path("crash.db.wal")).unwrap();
        }
        let mut crashed = Database::open(files.path("crash.db"), false)
            .unwrap()
            .connect()
            .unwrap();
        assert_eq!(rows(&mut crashed, "SELECT i, j FROM x ORDER BY i"), expected, "{name}");
    }
}

#[test]
fn a_read_only_database_is_not_merged_into() {
    for sql in [
        MERGE,
        "MERGE INTO b.main.x USING m.t AS q ON q.i = x.i WHEN MATCHED THEN DO NOTHING",
        "MERGE INTO b.x USING t AS q ON q.i = x.i WHEN NOT MATCHED BY SOURCE THEN DELETE",
    ] {
        let files = Files::new("read-only");
        {
            let mut c = files.connect("(READ_ONLY)");
            let message = error(&mut c, sql);
            assert!(
                message.contains("Cannot execute statement of type \"MERGE_INTO\" on database \"b\""),
                "{sql}: {message}"
            );
            assert_eq!(rows(&mut c, "SELECT i, j FROM b.x ORDER BY i"), BEFORE, "{sql}");
        }
        assert_eq!(files.saved(), BEFORE, "{sql}");
    }
}

#[test]
fn a_transaction_writes_one_database() {
    let files = Files::new("one-database");
    let mut c = files.connect("");
    rows(&mut c, "BEGIN");
    rows(&mut c, "INSERT INTO t VALUES (4, 40)");
    let message = error(&mut c, MERGE);
    assert!(message.contains("already modified database"), "{message}");
    rows(&mut c, "ROLLBACK");
    assert_eq!(rows(&mut c, "SELECT i, j FROM b.x ORDER BY i"), BEFORE);
    assert_eq!(rows(&mut c, "SELECT count(*) FROM t"), "2");
}

#[test]
fn a_database_in_memory() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in [
        "ATTACH ':memory:' AS b",
        "CREATE TABLE t AS SELECT 1 AS i, 10 AS j UNION ALL SELECT 3, 30",
        "CREATE TABLE b.x AS SELECT 1 AS i, 70 AS j UNION ALL SELECT 2, 70",
        "BEGIN",
        MERGE,
        "ROLLBACK",
    ] {
        rows(&mut c, sql);
    }
    assert_eq!(rows(&mut c, "SELECT i, j FROM b.x ORDER BY i"), BEFORE);
    rows(&mut c, MERGE);
    assert_eq!(rows(&mut c, "SELECT i, j FROM b.x ORDER BY i"), MERGED);
}

#[test]
fn the_names_of_a_merge_mean_the_databases_they_say() {
    let files = Files::new("names");
    let mut c = files.connect("");
    // `b` has no `t`, and the default database no `x`
    for sql in [
        "MERGE INTO b.t USING b.x AS q ON q.i = t.i WHEN MATCHED THEN DELETE",
        "MERGE INTO b.main.t USING b.x AS q ON q.i = t.i WHEN MATCHED THEN DELETE",
        "MERGE INTO b.x USING b.t AS q ON q.i = x.i WHEN MATCHED THEN DELETE",
        "MERGE INTO b.x USING b.main.t AS q ON q.i = x.i WHEN MATCHED THEN DELETE",
        "DELETE FROM b.x USING b.t AS q WHERE q.i = x.i",
        "DELETE FROM b.x WHERE i IN (SELECT i FROM b.t)",
        "UPDATE b.x SET j = 0 WHERE i IN (SELECT i FROM b.main.t)",
    ] {
        assert!(error(&mut c, sql).contains("does not exist"), "{sql}");
    }
    assert_eq!(rows(&mut c, "SELECT count(*) FROM t"), "2");
    assert_eq!(rows(&mut c, "SELECT i, j FROM b.x ORDER BY i"), BEFORE);
    // the default database's own table, with a source elsewhere
    rows(
        &mut c,
        "MERGE INTO t USING b.x AS q ON q.i = t.i WHEN MATCHED THEN DELETE",
    );
    assert_eq!(rows(&mut c, "SELECT i FROM t"), "3");
    rows(&mut c, "USE b");
    rows(
        &mut c,
        "MERGE INTO x USING m.t AS q ON q.i = x.i WHEN NOT MATCHED THEN INSERT VALUES (q.i, q.j)",
    );
    assert_eq!(rows(&mut c, "SELECT i, j FROM b.x ORDER BY i"), "1|70\n2|70\n3|30");
}
