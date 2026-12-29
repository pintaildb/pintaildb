//! A transaction that advances a sequence of an attached database saves that with its COMMIT, whatever else it did, so
//! that no value comes twice.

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

/// A folder with `m.db` and `b.db`.
struct Files(PathBuf);

impl Files {
    fn new(name: &str) -> Self {
        let folder = std::env::temp_dir().join(format!(
            "pintaildb-sequences-of-attached-databases-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let files = Files(folder);
        let mut c = files.connect("");
        for sql in [
            "CREATE SEQUENCE q",
            "CREATE SEQUENCE b.q",
            "CREATE TABLE b.x AS SELECT 1 AS i",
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

#[test]
fn nextval_in_a_transaction_is_saved() {
    for (statements, expected) in [
        (vec!["SELECT nextval('b.q')"], "2"),
        (
            vec!["BEGIN", "SELECT nextval('b.q')", "SELECT nextval('b.q')", "COMMIT"],
            "3",
        ),
        (vec!["BEGIN", "FROM b.x", "SELECT nextval('b.main.q')", "COMMIT"], "2"),
        (vec!["BEGIN", "SELECT nextval('q')", "COMMIT"], "1"),
        (vec!["BEGIN", "INSERT INTO b.x SELECT nextval('b.q')", "COMMIT"], "2"),
    ] {
        let files = Files::new("saved");
        {
            let mut c = files.connect("");
            for sql in &statements {
                rows(&mut c, sql);
            }
        }
        let mut c = files.connect("");
        assert_eq!(rows(&mut c, "SELECT nextval('b.q')"), expected, "{statements:?}");
    }
}
