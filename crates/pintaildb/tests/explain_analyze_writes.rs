//! EXPLAIN ANALYZE runs the statement it is about, so what holds for a write holds for it.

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
            "pintaildb-explain-analyze-writes-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let files = Files(folder);
        let mut c = files.connect("");
        for sql in [
            "CREATE TABLE t AS SELECT 1 AS i",
            "CREATE TABLE b.x AS SELECT 1 AS i UNION ALL SELECT 2",
        ] {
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

const WRITES: [&str; 5] = [
    "EXPLAIN ANALYZE DELETE FROM b.x WHERE i = 1",
    "EXPLAIN ANALYZE UPDATE b.x SET i = 7",
    "EXPLAIN ANALYZE INSERT INTO b.x FROM t",
    "EXPLAIN ANALYZE MERGE INTO b.x USING t ON x.i = t.i WHEN MATCHED THEN DELETE",
    "EXPLAIN ANALYZE CREATE TABLE b.made AS FROM t",
];

#[test]
fn a_read_only_database_is_not_written() {
    for sql in WRITES {
        let files = Files::new("read-only");
        let mut c = files.connect("(READ_ONLY)");
        let message = error(&mut c, sql);
        assert!(
            message.contains("Cannot execute statement of type \"EXPLAIN\" on database \"b\""),
            "{sql}: {message}"
        );
        assert_eq!(rows(&mut c, "SELECT count(*), sum(i) FROM b.x"), "2|3", "{sql}");
        // one that runs nothing is no write
        rows(&mut c, "EXPLAIN DELETE FROM b.x");
        rows(&mut c, "EXPLAIN ANALYZE FROM b.x");
    }
}

#[test]
fn a_transaction_writes_one_database() {
    for sql in WRITES {
        let files = Files::new("transaction");
        let mut c = files.connect("");
        rows(&mut c, "BEGIN");
        rows(&mut c, "INSERT INTO t VALUES (5)");
        let message = error(&mut c, sql);
        assert!(message.contains("already modified database"), "{sql}: {message}");
        rows(&mut c, "ROLLBACK");
        assert_eq!(rows(&mut c, "SELECT count(*), sum(i) FROM b.x"), "2|3", "{sql}");
        assert_eq!(rows(&mut c, "SELECT count(*) FROM t"), "1", "{sql}");
    }
}

#[test]
fn what_it_wrote_is_saved_or_rolled_back() {
    for (statements, expected) in [
        (vec!["EXPLAIN ANALYZE DELETE FROM b.x WHERE i = 1"], "1|2"),
        (vec!["BEGIN", "EXPLAIN ANALYZE INSERT INTO b.x FROM t", "COMMIT"], "3|4"),
        (vec!["BEGIN", "EXPLAIN ANALYZE UPDATE b.x SET i = 7", "ROLLBACK"], "2|3"),
    ] {
        let files = Files::new("saved");
        {
            let mut c = files.connect("");
            for sql in &statements {
                rows(&mut c, sql);
            }
        }
        let mut c = files.connect("");
        assert_eq!(
            rows(&mut c, "SELECT count(*), sum(i) FROM b.x"),
            expected,
            "{statements:?}"
        );
    }
}
