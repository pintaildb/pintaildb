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

/// The one value of `sql`.
fn value(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.value(0, 0).try_to_string().unwrap()
}

/// The error of `sql`.
fn failure(connection: &mut Connection, sql: &str) -> String {
    match connection.query(sql) {
        Ok(_) => panic!("{sql} should have failed"),
        Err(error) => error.to_string(),
    }
}

/// How many rows `t` has, whether their ids are all different, and how many the index or key finds of `keys`.
fn counts(connection: &mut Connection, keys: &[i64]) -> (String, bool, usize) {
    let rows = value(connection, "SELECT count(*) FROM t");
    let ids = value(connection, "SELECT count(DISTINCT rowid) FROM t");
    let found = keys
        .iter()
        .filter(|key| value(connection, &format!("SELECT count(*) FROM t WHERE i = {key}")) == "1")
        .count();
    (rows.clone(), rows == ids, found)
}

/// Two transactions add rows to a table, one of them deletes or updates rows as well, and they commit in either order.
#[test]
fn two_transactions_commit_in_either_order() {
    for (key, index) in [("", ""), ("PRIMARY KEY", ""), ("", "CREATE INDEX x ON t (i)")] {
        for change in ["DELETE FROM t WHERE i < 10", "UPDATE t SET s = 'changed' WHERE i < 10"] {
            for changing_first in [true, false] {
                let what = format!("{key} {index} {change} {changing_first}");
                let folder = Folder::new("transactions-in-order");
                let path = folder.0.join("rows.db");
                let deleted = change.starts_with("DELETE");
                // 5000 rows, 3000 and 1 of the transactions, less the deleted ones
                let rows = if deleted { "7991" } else { "8001" };
                let keys = [10, 4999, 100_000, 102_999, 200_000];
                {
                    let database = Database::open(&path, false).unwrap();
                    let (mut a, mut b) = (database.connect().unwrap(), database.connect().unwrap());
                    run(&mut a, "PRAGMA disable_checkpoint_on_shutdown");
                    run(&mut a, &format!("CREATE TABLE t (i BIGINT {key}, s VARCHAR)"));
                    if !index.is_empty() {
                        run(&mut a, index);
                    }
                    add(&mut a, 0, 4000);
                    run(&mut a, "CHECKPOINT");
                    add(&mut a, 4000, 5000);
                    run(&mut a, "BEGIN");
                    run(&mut b, "BEGIN");
                    run(&mut a, change);
                    add(&mut a, 100_000, 103_000);
                    add(&mut b, 200_000, 200_001);
                    // what one of them changed, the other can't
                    let error = failure(&mut b, change);
                    assert!(error.contains("Conflict"), "{what}: {error}");
                    run(&mut b, "ROLLBACK");
                    run(&mut b, "BEGIN");
                    add(&mut b, 200_000, 200_001);
                    if changing_first {
                        run(&mut a, "COMMIT");
                        run(&mut b, "COMMIT");
                    } else {
                        run(&mut b, "COMMIT");
                        run(&mut a, "COMMIT");
                    }
                    assert_eq!(counts(&mut b, &keys), (rows.to_string(), true, keys.len()), "{what}");
                    if !key.is_empty() {
                        for taken in keys {
                            let error = failure(&mut b, &format!("INSERT INTO t VALUES ({taken}, 'again')"));
                            assert!(error.contains("Duplicate key"), "{what}: {error}");
                        }
                    }
                }
                let mut c = Database::open(&path, false).unwrap().connect().unwrap();
                assert_eq!(
                    counts(&mut c, &keys),
                    (rows.to_string(), true, keys.len()),
                    "{what}, opened"
                );
                let changed = value(&mut c, "SELECT count(*) FROM t WHERE s = 'changed'");
                assert_eq!(changed, if deleted { "0" } else { "10" }, "{what}, opened");
            }
        }
    }
}

/// The same key in two transactions: the second commit fails and leaves nothing.
#[test]
fn a_key_that_another_transaction_added_fails_the_commit() {
    let folder = Folder::new("transactions-one-key");
    let database = Database::open(folder.0.join("rows.db"), false).unwrap();
    let (mut a, mut b) = (database.connect().unwrap(), database.connect().unwrap());
    run(&mut a, "CREATE TABLE t (i BIGINT PRIMARY KEY, s VARCHAR)");
    add(&mut a, 0, 3000);
    run(&mut a, "CHECKPOINT");
    run(&mut a, "BEGIN");
    run(&mut b, "BEGIN");
    add(&mut a, 3000, 3010);
    add(&mut b, 3009, 6000);
    run(&mut a, "COMMIT");
    let error = failure(&mut b, "COMMIT");
    assert!(error.contains("duplicate key \"3009\""), "{error}");
    assert_eq!(ranges(&mut b), "0-3009 true");
    add(&mut b, 3010, 3020);
    assert_eq!(ranges(&mut a), "0-3019 true");
}

/// A checkpoint of another connection while a transaction that added rows is open, then its commit, and the process
/// that ends right after it: the copy of the files as they are then has all rows.
#[test]
fn a_checkpoint_beside_the_transaction() {
    for commits in [true, false] {
        let folder = Folder::new(&format!("transaction-beside-checkpoint-{commits}"));
        let path = folder.0.join("rows.db");
        let copy = folder.0.join("copy.db");
        let database = Database::open(&path, false).unwrap();
        let (mut a, mut b) = (database.connect().unwrap(), database.connect().unwrap());
        run(&mut a, "CREATE TABLE t (i BIGINT, s VARCHAR)");
        add(&mut a, 0, 130_000);
        run(&mut a, "CHECKPOINT");
        add(&mut a, 130_000, 131_000);
        run(&mut a, "BEGIN");
        add(&mut a, 132_000, 135_000);
        run(&mut b, "CHECKPOINT");
        add(&mut b, 131_000, 131_999);
        run(&mut b, "CHECKPOINT");
        add(&mut b, 131_999, 132_000);
        run(&mut a, if commits { "COMMIT" } else { "ROLLBACK" });
        let rows = if commits { "0-134999 true" } else { "0-131999 true" };
        for (from, to) in [("rows.db", &copy), ("rows.db.wal", &folder.0.join("copy.db.wal"))] {
            std::fs::copy(folder.0.join(from), to).unwrap();
        }
        assert_eq!(ranges(&mut b), rows);
        let mut c = Database::open(&copy, false).unwrap().connect().unwrap();
        assert_eq!(ranges(&mut c), rows, "after a kill");
        run(&mut b, "CHECKPOINT");
        assert_eq!(ranges(&mut a), rows);
    }
}

/// The table is another one, or has other rows, by the time the transaction adds to it.
#[test]
fn a_table_that_the_transaction_changed_before() {
    let changes: [(&str, &str, &str); 5] = [
        (
            "ALTER TABLE t ADD COLUMN c INTEGER DEFAULT 7",
            ", 7",
            "0-2999 5000-5999",
        ),
        ("ALTER TABLE t RENAME COLUMN s TO r", "", "0-2999 5000-5999"),
        ("TRUNCATE t", "", "5000-5999"),
        ("DELETE FROM t", "", "5000-5999"),
        ("DROP TABLE t; CREATE TABLE t (i BIGINT, s VARCHAR)", "", "5000-5999"),
    ];
    for (change, column, expected) in changes {
        let folder = Folder::new("transaction-changed-table");
        let path = folder.0.join("rows.db");
        {
            let database = Database::open(&path, false).unwrap();
            let (mut a, mut b) = (database.connect().unwrap(), database.connect().unwrap());
            run(&mut a, "PRAGMA disable_checkpoint_on_shutdown");
            run(&mut a, "CREATE TABLE t (i BIGINT, s VARCHAR)");
            add(&mut a, 0, 2000);
            run(&mut a, "CHECKPOINT");
            add(&mut a, 2000, 3000);
            run(&mut a, "BEGIN");
            for statement in change.split("; ") {
                run(&mut a, statement);
            }
            let insert = format!("INSERT INTO t SELECT i, 'text ' || i {column} FROM range(5000, 6000) r(i)");
            run(&mut a, &insert);
            // others see the table as it was
            assert_eq!(ranges(&mut b), "0-2999 true", "{change}");
            run(&mut a, "COMMIT");
        }
        let mut c = Database::open(&path, false).unwrap().connect().unwrap();
        let sql = "SELECT string_agg(low || '-' || high, ' ' ORDER BY low) FROM (SELECT min(i) low, max(i) high \
                   FROM (SELECT i, i - row_number() OVER (ORDER BY i) AS part FROM t) GROUP BY part)";
        assert_eq!(value(&mut c, sql), expected, "{change}");
        assert_eq!(
            value(&mut c, "SELECT count(*) = count(DISTINCT rowid) FROM t"),
            "true",
            "{change}"
        );
    }
}

/// A transaction that started before a commit sees the rows as they were, before it and after.
#[test]
fn an_older_transaction_sees_none_of_the_added_rows() {
    let folder = Folder::new("transaction-older-reader");
    let database = Database::open(folder.0.join("rows.db"), false).unwrap();
    let (mut a, mut reader) = (database.connect().unwrap(), database.connect().unwrap());
    run(&mut a, "CREATE TABLE t (i BIGINT, s VARCHAR)");
    add(&mut a, 0, 130_000);
    run(&mut a, "CHECKPOINT");
    add(&mut a, 130_000, 131_000);
    run(&mut reader, "BEGIN");
    assert_eq!(ranges(&mut reader), "0-130999 true");
    for (from, to) in [(131_000, 131_001), (131_001, 260_000)] {
        run(&mut a, "BEGIN");
        add(&mut a, from, to);
        assert_eq!(ranges(&mut reader), "0-130999 true");
        run(&mut a, "COMMIT");
        assert_eq!(ranges(&mut reader), "0-130999 true");
    }
    run(&mut a, "CHECKPOINT");
    assert_eq!(ranges(&mut reader), "0-130999 true");
    run(&mut reader, "COMMIT");
    assert_eq!(ranges(&mut reader), "0-259999 true");
}

/// What is known of a table's values, by which scans skip rows, covers those that a commit added: filters find rows
/// beyond the old bounds, among them where another connection added some first.
#[test]
fn filters_find_the_added_rows() {
    for others in [false, true] {
        let folder = Folder::new(&format!("transaction-statistics-{others}"));
        let path = folder.0.join("rows.db");
        let look = |connection: &mut Connection, added: bool, what: &str| {
            let found = |connection: &mut Connection, filter: &str| {
                value(connection, &format!("SELECT count(*) FROM t WHERE {filter}"))
            };
            assert_eq!(found(connection, "i = 77"), "1", "{what}");
            assert_eq!(
                found(connection, "i > 900000"),
                if added { "3000" } else { "0" },
                "{what}"
            );
            assert_eq!(found(connection, "i < 0"), if added { "1" } else { "0" }, "{what}");
            assert_eq!(found(connection, "s IS NULL"), if added { "1" } else { "0" }, "{what}");
            let bounds = "SELECT min(i) || ' ' || max(i) || ' ' || count(s) FROM t";
            let rows = if others && added { 133_010 } else { 133_000 };
            let expected = if added {
                format!("-5 903000 {rows}")
            } else {
                "0 129999 130000".to_string()
            };
            assert_eq!(value(connection, bounds), expected, "{what}");
        };
        {
            let database = Database::open(&path, false).unwrap();
            let (mut a, mut b) = (database.connect().unwrap(), database.connect().unwrap());
            run(&mut a, "PRAGMA disable_checkpoint_on_shutdown");
            run(&mut a, "CREATE TABLE t (i BIGINT, s VARCHAR)");
            add(&mut a, 0, 130_000);
            run(&mut a, "CHECKPOINT");
            // the zones and statistics are made before the commit
            look(&mut a, false, "before");
            look(&mut b, false, "before");
            run(&mut a, "BEGIN");
            add(&mut a, 900_001, 903_001);
            run(&mut a, "INSERT INTO t VALUES (-5, NULL)");
            if others {
                add(&mut b, 200_000, 200_010);
            }
            run(&mut a, "COMMIT");
            look(&mut a, true, "after the commit");
            look(&mut b, true, "after the commit, another connection");
        }
        let mut c = Database::open(&path, false).unwrap().connect().unwrap();
        look(&mut c, true, "opened again");
    }
}

/// A commit of several tables of which one fails changes none, whichever of them it is.
#[test]
fn a_commit_that_fails_for_one_table_changes_none() {
    for failing in ["a", "b", "c"] {
        let folder = Folder::new(&format!("transaction-tables-{failing}"));
        let path = folder.0.join("rows.db");
        let expect = |connection: &mut Connection, what: &str| {
            for table in ["a", "b", "c"] {
                let rows = if table == failing { "3001" } else { "3000" };
                let sql = format!("SELECT count(*) || ' ' || count(DISTINCT rowid) FROM {table}");
                assert_eq!(value(connection, &sql), format!("{rows} {rows}"), "{what}, {table}");
            }
        };
        {
            let database = Database::open(&path, false).unwrap();
            let (mut first, mut second) = (database.connect().unwrap(), database.connect().unwrap());
            run(&mut first, "PRAGMA disable_checkpoint_on_shutdown");
            for table in ["a", "b", "c"] {
                let key = if table == failing { "PRIMARY KEY" } else { "" };
                run(&mut first, &format!("CREATE TABLE {table} (i BIGINT {key})"));
                run(&mut first, &format!("INSERT INTO {table} FROM range(3000)"));
            }
            run(&mut first, "CHECKPOINT");
            run(&mut second, "BEGIN");
            for table in ["a", "b", "c"] {
                run(&mut second, &format!("INSERT INTO {table} FROM range(5000, 8000)"));
            }
            run(&mut first, &format!("INSERT INTO {failing} VALUES (5000)"));
            let error = failure(&mut second, "COMMIT");
            assert!(error.contains("duplicate key \"5000\""), "{error}");
            expect(&mut first, failing);
            expect(&mut second, failing);
        }
        let mut third = Database::open(&path, false).unwrap().connect().unwrap();
        expect(&mut third, "opened again");
    }
}
