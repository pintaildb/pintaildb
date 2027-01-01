//! A MERGE or an upsert that changes no row leaves the table as it was: another connection can alter it meanwhile.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap_or("NULL".into()))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

const ALTER: &str = "ALTER TABLE t ADD COLUMN w INTEGER";

const MERGES: &[&str] = &[
    "MERGE INTO t USING (SELECT 9 AS k) s ON t.k = s.k WHEN MATCHED THEN UPDATE SET v = 0",
    "MERGE INTO t USING (SELECT 1 AS k) s ON t.k = s.k WHEN MATCHED THEN DO NOTHING",
    "MERGE INTO t USING (SELECT 1 AS k) s ON t.k = s.k WHEN MATCHED AND t.v > 5 THEN DELETE",
    "MERGE INTO t USING (SELECT 1 AS k WHERE false) s ON t.k = s.k WHEN NOT MATCHED THEN INSERT VALUES (3, 3)",
];
const UPSERTS: &[&str] = &[
    "INSERT INTO t VALUES (1, 5) ON CONFLICT DO NOTHING",
    "INSERT INTO t VALUES (1, 5), (2, 5) ON CONFLICT (k) DO NOTHING",
    "INSERT INTO t VALUES (1, 5) ON CONFLICT (k) DO UPDATE SET v = 9 WHERE false",
];

/// Two connections to a database with `t`, in memory or in `file`, where a checkpoint has written its rows.
fn two(file: Option<&std::path::Path>, key: &str) -> (Connection, Connection) {
    let database = match file {
        Some(file) => Database::open(file, false).unwrap(),
        None => Database::open_in_memory().unwrap(),
    };
    let (mut first, second) = (database.connect().unwrap(), database.connect().unwrap());
    rows(
        &mut first,
        &format!("CREATE OR REPLACE TABLE t (k INTEGER {key}, v INTEGER)"),
    );
    rows(&mut first, "INSERT INTO t VALUES (1, 1), (2, 2)");
    if file.is_some() {
        rows(&mut first, "CHECKPOINT");
    }
    (first, second)
}

/// `statement` in an open transaction, and the ALTER of another connection before it commits.
fn alter_beside_open(file: Option<&std::path::Path>, key: &str, statement: &str) {
    let (mut first, mut second) = two(file, key);
    rows(&mut first, "BEGIN");
    assert_eq!(rows(&mut first, statement), ["0"], "{statement}");
    rows(&mut second, ALTER);
    rows(&mut first, "COMMIT");
    assert_eq!(
        rows(&mut second, "FROM t ORDER BY k"),
        ["1|1|NULL", "2|2|NULL"],
        "{statement}"
    );
}

#[test]
fn another_connection_can_alter_the_table_before_the_commit() {
    let file = std::env::temp_dir().join(format!("pintail_change_nothing_{}.db", std::process::id()));
    let log = format!("{}.wal", file.display());
    let _ = (std::fs::remove_file(&file), std::fs::remove_file(&log));
    for file in [None, Some(file.as_path())] {
        for statement in MERGES {
            alter_beside_open(file, "", statement);
            alter_beside_open(file, "PRIMARY KEY", statement);
        }
        for statement in UPSERTS {
            alter_beside_open(file, "PRIMARY KEY", statement);
        }
    }
    let _ = (std::fs::remove_file(&file), std::fs::remove_file(&log));
}

#[test]
fn a_merge_runs_while_another_connection_alters_the_table() {
    for statement in MERGES {
        for key in ["", "PRIMARY KEY"] {
            let (mut first, mut second) = two(None, key);
            rows(&mut first, "BEGIN");
            rows(&mut first, ALTER);
            assert_eq!(rows(&mut second, statement), ["0"], "{statement}");
            rows(&mut first, "COMMIT");
            assert_eq!(
                rows(&mut second, "FROM t ORDER BY k"),
                ["1|1|NULL", "2|2|NULL"],
                "{statement}"
            );
        }
    }
}

/// One that does change rows is still a conflict, whichever of the two commits first.
#[test]
fn a_change_still_conflicts() {
    for statement in [
        "MERGE INTO t USING (SELECT 1 AS k) s ON t.k = s.k WHEN MATCHED THEN UPDATE SET v = 7",
        "MERGE INTO t USING (SELECT 1 AS k) s ON t.k = s.k WHEN MATCHED THEN DELETE",
        "MERGE INTO t USING (SELECT 3 AS k) s ON t.k = s.k WHEN NOT MATCHED THEN INSERT VALUES (3, 3)",
        "INSERT INTO t VALUES (1, 5), (3, 5) ON CONFLICT DO NOTHING",
        "INSERT INTO t VALUES (1, 5) ON CONFLICT (k) DO UPDATE SET v = 9",
    ] {
        let (mut first, mut second) = two(None, "PRIMARY KEY");
        rows(&mut first, "BEGIN");
        assert_eq!(rows(&mut first, statement), ["1"], "{statement}");
        rows(&mut second, ALTER);
        assert!(first.query("COMMIT").is_err(), "{statement}");
        assert_eq!(
            rows(&mut second, "FROM t ORDER BY k"),
            ["1|1|NULL", "2|2|NULL"],
            "{statement}"
        );
    }
}

/// In one transaction, and with RETURNING: what comes after a statement that changed nothing is saved.
#[test]
fn changes_after_it_are_kept() {
    let (mut first, mut second) = two(None, "PRIMARY KEY");
    rows(&mut first, "BEGIN");
    for statement in MERGES.iter().chain(UPSERTS) {
        let none: [&str; 0] = [];
        assert_eq!(
            rows(&mut first, &format!("{statement} RETURNING *")),
            none,
            "{statement}"
        );
        assert_eq!(rows(&mut first, statement), ["0"], "{statement}");
    }
    rows(
        &mut first,
        "INSERT INTO t VALUES (1, 8), (3, 3) ON CONFLICT (k) DO UPDATE SET v = excluded.v",
    );
    for statement in &UPSERTS[..2] {
        assert_eq!(rows(&mut first, statement), ["0"], "{statement}");
    }
    rows(&mut first, "COMMIT");
    assert_eq!(rows(&mut second, "FROM t ORDER BY k"), ["1|8", "2|2", "3|3"]);
    assert!(second.query("INSERT INTO t VALUES (3, 4)").is_err());
}

const ROWS: i64 = 5000;

/// A file with the table `t (k, v)` of [`ROWS`] rows, each with a 1, which a checkpoint has written.
struct File(std::path::PathBuf);

impl File {
    fn new(name: &str, key: &str) -> Self {
        let name = format!("pintail_change_nothing_{name}_{}.db", std::process::id());
        let file = Self(std::env::temp_dir().join(name));
        file.remove();
        let mut connection = file.open();
        rows(
            &mut connection,
            &format!("CREATE TABLE t (k BIGINT {key}, v BIGINT NOT NULL)"),
        );
        rows(
            &mut connection,
            &format!("INSERT INTO t SELECT i, 1 FROM range({ROWS}) r(i)"),
        );
        rows(&mut connection, "CHECKPOINT");
        file
    }

    fn open(&self) -> Connection {
        Database::open(&self.0, false).unwrap().connect().unwrap()
    }

    fn remove(&self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(format!("{}.wal", self.0.display()));
    }

    /// The rows with another value than 1, and that the others are all there, once the file is opened again: what the
    /// log has, and then what a checkpoint wrote.
    fn changed_rows(&self) -> Vec<String> {
        let [from_log, from_file] = [0, 1].map(|_| {
            let mut connection = self.open();
            let all = rows(&mut connection, "SELECT count(*), count(DISTINCT k), min(k) FROM t");
            assert_eq!(all, [format!("{ROWS}|{ROWS}|0")]);
            let changed = rows(&mut connection, "FROM t WHERE v <> 1 ORDER BY k");
            rows(&mut connection, "CHECKPOINT");
            changed
        });
        assert_eq!(from_log, from_file);
        from_log
    }
}

impl Drop for File {
    fn drop(&mut self) {
        self.remove();
    }
}

/// Statements that find all rows and change only the one with `k = 4321`.
const ONE_OF_MANY: &[&str] = &[
    "INSERT INTO t SELECT i, 7 FROM range(5000) r(i) ON CONFLICT (k) DO UPDATE SET v = excluded.v WHERE t.k = 4321",
    "MERGE INTO t USING (SELECT i AS k FROM range(5000) r(i)) s ON t.k = s.k \
     WHEN MATCHED AND s.k = 4321 THEN UPDATE SET v = 7 WHEN MATCHED THEN DO NOTHING",
];
/// As [`ONE_OF_MANY`], but they change none.
const NONE_OF_MANY: &[&str] = &[
    "INSERT INTO t SELECT i, 8 FROM range(5000) r(i) ON CONFLICT DO NOTHING",
    "INSERT INTO t SELECT i, 8 FROM range(5000) r(i) ON CONFLICT (k) DO UPDATE SET v = excluded.v WHERE t.k = -1",
    "MERGE INTO t USING (SELECT i AS k FROM range(5000) r(i)) s ON t.k = s.k WHEN MATCHED THEN DO NOTHING",
];

/// A change that the table isn't told of would be lost at the COMMIT, without an error.
#[test]
fn one_changed_row_among_many_is_saved() {
    for statement in ONE_OF_MANY {
        for (begin, commit) in [("SELECT 1", "SELECT 1"), ("BEGIN", "COMMIT")] {
            let file = File::new("saved", "PRIMARY KEY");
            let mut connection = file.open();
            rows(&mut connection, begin);
            // what changes nothing, before it and after it, takes nothing away
            for nothing in NONE_OF_MANY {
                assert_eq!(rows(&mut connection, nothing), ["0"], "{nothing}");
            }
            assert_eq!(rows(&mut connection, statement), ["1"], "{statement}");
            for nothing in NONE_OF_MANY {
                assert_eq!(rows(&mut connection, nothing), ["0"], "{nothing}");
            }
            rows(&mut connection, commit);
            drop(connection);
            assert_eq!(file.changed_rows(), ["4321|7"], "{begin}: {statement}");
        }
    }
    // a table without a key is rewritten in another way
    let file = File::new("saved_without_key", "");
    let mut connection = file.open();
    rows(&mut connection, "BEGIN");
    assert_eq!(rows(&mut connection, NONE_OF_MANY[2]), ["0"]);
    assert_eq!(rows(&mut connection, ONE_OF_MANY[1]), ["1"]);
    assert_eq!(rows(&mut connection, NONE_OF_MANY[2]), ["0"]);
    rows(&mut connection, "COMMIT");
    drop(connection);
    assert_eq!(file.changed_rows(), ["4321|7"]);
}

#[test]
fn a_rollback_takes_it_back() {
    for statement in ONE_OF_MANY {
        let file = File::new("rollback", "PRIMARY KEY");
        let mut connection = file.open();
        rows(&mut connection, "BEGIN");
        assert_eq!(rows(&mut connection, NONE_OF_MANY[0]), ["0"]);
        assert_eq!(rows(&mut connection, statement), ["1"], "{statement}");
        rows(&mut connection, "ROLLBACK");
        let none: [&str; 0] = [];
        assert_eq!(rows(&mut connection, "FROM t WHERE v <> 1"), none, "{statement}");
        // the next change is found again
        rows(&mut connection, "UPDATE t SET v = 3 WHERE k = 10");
        assert_eq!(rows(&mut connection, NONE_OF_MANY[0]), ["0"]);
        drop(connection);
        assert_eq!(file.changed_rows(), ["10|3"], "{statement}");
    }
}

/// A statement that fails at a late row changes none of the earlier ones. In a transaction, it takes the changes of the
/// statements before it along; outside of one, they are saved already.
#[test]
fn a_statement_that_fails_midway_changes_nothing() {
    for failing in [
        "INSERT INTO t SELECT i, CASE WHEN i = 4999 THEN NULL ELSE 7 END FROM range(5000) r(i) \
         ON CONFLICT (k) DO UPDATE SET v = excluded.v",
        "INSERT INTO t SELECT i, 7 FROM range(5000) r(i) \
         ON CONFLICT (k) DO UPDATE SET v = CASE WHEN t.k = 4999 THEN error('late') ELSE 7 END",
        "MERGE INTO t USING (SELECT i AS k FROM range(5000) r(i)) s ON t.k = s.k \
         WHEN MATCHED THEN UPDATE SET v = CASE WHEN s.k = 4999 THEN NULL ELSE 7 END",
        "MERGE INTO t USING (SELECT i AS k FROM range(5000) r(i)) s ON t.k = s.k \
         WHEN MATCHED AND s.k = 4999 THEN ERROR WHEN MATCHED THEN UPDATE SET v = 7",
    ] {
        for (in_transaction, left) in [(true, &[][..]), (false, &["20|5"][..])] {
            let file = File::new("fails", "PRIMARY KEY");
            let mut connection = file.open();
            if in_transaction {
                rows(&mut connection, "BEGIN");
            }
            assert_eq!(rows(&mut connection, "UPDATE t SET v = 5 WHERE k = 20"), ["1"]);
            assert_eq!(rows(&mut connection, NONE_OF_MANY[0]), ["0"]);
            assert!(connection.query(failing).is_err(), "{failing}");
            if in_transaction {
                // (whether the COMMIT says so or not)
                let _ = connection.query("COMMIT");
            }
            assert_eq!(rows(&mut connection, "FROM t WHERE v <> 1"), left, "{failing}");
            drop(connection);
            assert_eq!(file.changed_rows(), left, "{failing}");
        }
    }
}

/// Rows of one statement with the same key: each of them counts.
#[test]
fn repeated_keys_are_saved() {
    let file = File::new("repeated", "PRIMARY KEY");
    let mut connection = file.open();
    rows(&mut connection, "BEGIN");
    let nothing = "INSERT INTO t SELECT 30, 8 FROM range(3000) ON CONFLICT";
    assert_eq!(rows(&mut connection, &format!("{nothing} DO NOTHING")), ["0"]);
    let none_met = format!("{nothing} (k) DO UPDATE SET v = t.v + 1 WHERE t.v > 100");
    assert_eq!(rows(&mut connection, &none_met), ["0"]);
    // the condition holds for the last of the rows only
    let late = "INSERT INTO t SELECT 31, i FROM range(3000) r(i) \
                ON CONFLICT (k) DO UPDATE SET v = excluded.v WHERE excluded.v = 2999";
    assert_eq!(rows(&mut connection, late), ["1"]);
    let counted = "INSERT INTO t SELECT 32, 1 FROM range(1000) ON CONFLICT (k) DO UPDATE SET v = t.v + excluded.v";
    assert_eq!(rows(&mut connection, counted), ["1"]);
    assert_eq!(rows(&mut connection, &none_met), ["0"]);
    rows(&mut connection, "COMMIT");
    drop(connection);
    assert_eq!(file.changed_rows(), ["31|2999", "32|1001"]);
}
