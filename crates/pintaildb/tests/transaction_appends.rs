//! Rows that a transaction adds to a table, whose rows are in the file, in the log and in memory: the commit adds them
//! after all others, also those that others added since, and a rollback leaves none.

use pintaildb::{Connection, Database};
use std::path::{Path, PathBuf};

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let folder = Self(Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id())));
        std::fs::create_dir_all(&folder.0).unwrap();
        folder
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// The rows of table `t` in the order of their ids, as ranges of values that follow each other, and whether their ids
/// are those of their places.
fn ranges(connection: &mut Connection) -> String {
    let sql = "SELECT coalesce(string_agg(low || '-' || high, ' ' ORDER BY low_id), '') || ' ' || \
               coalesce(bool_and(high_id - low_id = high - low), true) \
               FROM (SELECT min(i) low, max(i) high, min(rowid) low_id, max(rowid) high_id \
               FROM (SELECT i, rowid, i - row_number() OVER (ORDER BY rowid) AS part FROM t WHERE s = 'text ' || i) \
               GROUP BY part)";
    let result = connection.query(sql).unwrap();
    result.value(0, 0).try_to_string().unwrap()
}

fn add(connection: &mut Connection, from: usize, to: usize) {
    run(
        connection,
        &format!("INSERT INTO t SELECT i, 'text ' || i FROM range({from}, {to}) r(i)"),
    );
}

/// Where the table's rows are before the transaction: `file` of them in the file and `log` in the log.
fn check(key: &str, file: usize, log: usize) {
    let folder = Folder::new(&format!("transaction-appends-{}-{file}-{log}", key.len()));
    let path = folder.0.join("rows.db");
    let what = format!("{key} {file} {log}");
    let last;
    {
        let database = Database::open(&path, false).unwrap();
        let (mut a, mut b) = (database.connect().unwrap(), database.connect().unwrap());
        run(&mut a, "PRAGMA disable_checkpoint_on_shutdown");
        run(&mut a, &format!("CREATE TABLE t (i BIGINT {key}, s VARCHAR)"));
        if file > 0 {
            add(&mut a, 0, file);
            run(&mut a, "CHECKPOINT");
        }
        if log > 0 {
            add(&mut a, file, file + log);
        }
        let start = file + log;
        let before = match start {
            0 => " true".to_string(),
            _ => format!("0-{} true", start - 1),
        };
        assert_eq!(ranges(&mut a), before, "{what}");
        // a rollback leaves none
        run(&mut a, "BEGIN");
        add(&mut a, 700_000, 703_000);
        run(&mut a, "ROLLBACK");
        assert_eq!(ranges(&mut a), before, "{what}");
        // two inserts, and others that commit first, which come before them
        run(&mut a, "BEGIN");
        add(&mut a, start + 5000, start + 5001);
        add(&mut a, start + 5001, start + 8000);
        add(&mut b, start, start + 10);
        run(&mut b, "BEGIN");
        add(&mut b, start + 10, start + 5000);
        run(&mut b, "COMMIT");
        run(&mut a, "COMMIT");
        let after = format!("0-{} true", start + 7999);
        assert_eq!(ranges(&mut a), after, "{what}");
        assert_eq!(ranges(&mut b), after, "{what}");
        // rows of its own that it deleted again, and an update of them
        run(&mut a, "BEGIN");
        add(&mut a, start + 8000, start + 9000);
        run(&mut a, &format!("DELETE FROM t WHERE i >= {}", start + 8500));
        run(
            &mut a,
            &format!("UPDATE t SET s = 'text ' || i WHERE i >= {}", start + 8000),
        );
        run(&mut a, "COMMIT");
        last = format!("0-{} true", start + 8499);
        assert_eq!(ranges(&mut b), last, "{what}");
    }
    for round in 0..2 {
        let database = Database::open(&path, false).unwrap();
        let mut c = database.connect().unwrap();
        assert_eq!(ranges(&mut c), last, "{what}, opened {round}");
    }
}

#[test]
fn a_commit_adds_the_rows_of_the_transaction_after_all_others() {
    for file in [0, 3000, 250_000] {
        for log in [0, 1, 2048, 5000] {
            check("", file, log);
        }
    }
}

#[test]
fn and_to_a_table_with_a_key() {
    for (file, log) in [(0, 0), (3000, 0), (3000, 1), (0, 5000)] {
        check("PRIMARY KEY", file, log);
    }
}
