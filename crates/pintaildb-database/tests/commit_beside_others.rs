//! What a transaction did to a table that others changed meanwhile: after its commit the table has all of it, and all
//! that they did, as if one had come after the other.

use pintaildb_database::{ClientContext, DatabaseInstance};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "beside-others-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let folder = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }

    fn open(&self) -> Arc<DatabaseInstance> {
        DatabaseInstance::open_file(&self.0.join("rows.db"), false).unwrap()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(connection: &mut ClientContext, sql: &str) {
    for statement in sql.split("; ") {
        if let Err(error) = connection.query(statement) {
            // a checkpoint is refused while a transaction has written
            let refused = statement == "CHECKPOINT" && error.to_string().contains("other write transactions active");
            assert!(refused, "{statement}: {error}");
        }
    }
}

/// All values of `t`: how many rows there are, a hash over them, the rows the statements below are about, and how many
/// of the rows have an id that another has too.
fn look(connection: &mut ClientContext) -> String {
    let sql = "SELECT count(*) || ' rows, ' || coalesce(sum(hash(t.i, t.s, t.v)::HUGEINT), 0) || ', ' \
               || coalesce(string_agg(i || ':' || coalesce(s, '-') || ':' || coalesce(v::VARCHAR, '-'), ' ' ORDER BY i, s) \
               FILTER (i NOT BETWEEN 20 AND 2999), '') || ', same ids: ' || count(*) - count(DISTINCT rowid) FROM t";
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{error}"));
    result.value(0, 0).try_to_string().unwrap()
}

/// Where the rows are when the transaction starts.
#[derive(Debug, Clone, Copy)]
enum Rows {
    File,
    Log,
    Both,
}

/// A database with 3,000 rows in `t`.
fn with_table(rows: Rows, key: bool) -> (Folder, Arc<DatabaseInstance>) {
    let folder = Folder::new();
    {
        let mut connection = ClientContext::new(folder.open());
        let key = if key { " PRIMARY KEY" } else { "" };
        run(
            &mut connection,
            &format!("CREATE TABLE t (i BIGINT{key}, s VARCHAR, v INTEGER)"),
        );
        let first = "INSERT INTO t SELECT i, 'text ' || i, i % 7 FROM range(1500) r(i)";
        let second = "INSERT INTO t SELECT i, 'text ' || i, i % 7 FROM range(1500, 3000) r(i)";
        run(&mut connection, "SET wal_autocheckpoint = '1TB'");
        run(&mut connection, "PRAGMA disable_checkpoint_on_shutdown");
        run(&mut connection, first);
        if matches!(rows, Rows::Both) {
            run(&mut connection, "CHECKPOINT");
        }
        run(&mut connection, second);
        if matches!(rows, Rows::File) {
            run(&mut connection, "CHECKPOINT");
        }
    }
    let db = folder.open();
    (folder, db)
}

/// What others do, to rows that the transaction leaves alone.
const OTHERS: [&str; 5] = [
    "INSERT INTO t VALUES (-1, 'other', 1), (-2, NULL, NULL)",
    "UPDATE t SET s = 'other' WHERE i = 7",
    "DELETE FROM t WHERE i = 8",
    "DELETE FROM t WHERE i IN (9, 2998); INSERT INTO t VALUES (-3, 'other', 3); UPDATE t SET v = -1 WHERE i IN (10, 2997)",
    "INSERT INTO t VALUES (-4, 'other', 4); CHECKPOINT",
];

const CHANGES: [&str; 12] = [
    "DELETE FROM t WHERE i = 5; INSERT INTO t VALUES (4000, 'new', 1)",
    "UPDATE t SET s = 'mine' WHERE i = 5; INSERT INTO t VALUES (4000, 'new', 1)",
    "DELETE FROM t WHERE i < 5; INSERT INTO t SELECT 4000 + i, 'new', i FROM range(3000) r(i)",
    "INSERT INTO t VALUES (4000, 'new', 1); DELETE FROM t WHERE i = 5; INSERT INTO t VALUES (4001, 'new', 1)",
    "DELETE FROM t WHERE i = 5; INSERT INTO t VALUES (4000, 'new', 1), (4001, 'new', 2), (4002, 'new', 3); \
     DELETE FROM t WHERE i IN (4, 4001); INSERT INTO t VALUES (4003, 'new', 4)",
    "UPDATE t SET v = 100 WHERE i = 5; INSERT INTO t VALUES (4000, 'new', 1), (4001, 'new', 2); \
     UPDATE t SET s = 'again' WHERE i IN (5, 4, 4001); INSERT INTO t VALUES (4002, 'new', 3)",
    "DELETE FROM t WHERE i = 5; INSERT INTO t VALUES (4000, 'new', 1), (4001, 'new', 2); \
     DELETE FROM t WHERE i >= 4000; INSERT INTO t VALUES (4002, 'new', 3)",
    "DELETE FROM t WHERE i = 5; SELECT max(rowid) FROM t; INSERT INTO t VALUES (5, 'back', 1); \
     UPDATE t SET v = v + 1 WHERE i = 5",
    "UPDATE t SET s = 'mine' WHERE i = 2999; DELETE FROM t WHERE i = 2999; INSERT INTO t VALUES (2999, 'back', 1)",
    "MERGE INTO t USING (VALUES (5, 'merged'), (4000, 'merged')) m(i, s) ON t.i = m.i \
     WHEN MATCHED THEN UPDATE SET s = m.s WHEN NOT MATCHED THEN INSERT VALUES (m.i, m.s, 0)",
    "MERGE INTO t USING (VALUES (5, 'merged'), (4000, 'merged')) m(i, s) ON t.i = m.i \
     WHEN MATCHED THEN DELETE WHEN NOT MATCHED THEN INSERT VALUES (m.i, m.s, 0); INSERT INTO t VALUES (4001, 'new', 1)",
    "INSERT INTO t SELECT i + 4000, s, v FROM t WHERE i < 6; DELETE FROM t WHERE i < 6; \
     INSERT INTO t SELECT i + 1000, s, v FROM t WHERE i >= 4000",
];

/// Of a table with a key.
const CONFLICTS: [&str; 3] = [
    "INSERT INTO t VALUES (5, 'mine', 1), (4000, 'new', 1) ON CONFLICT DO UPDATE SET s = excluded.s",
    "INSERT OR REPLACE INTO t VALUES (5, 'mine', 1), (4000, 'new', 1); INSERT INTO t VALUES (4001, 'new', 1)",
    "DELETE FROM t WHERE i = 5; INSERT INTO t VALUES (5, 'back', 1), (6, 'no', 1), (4000, 'new', 1) ON CONFLICT DO NOTHING",
];

/// Runs each of `changes` in a transaction beside each of `others`, and says where what is there after it, or in the
/// file opened again, isn't what both leave one after the other. `altered`: the changes alter the table, so that the
/// others are refused after them.
fn differences(rows: Rows, key: bool, changes: &[&str], others: &[&str], altered: bool) -> Vec<String> {
    let mut found = Vec::new();
    for change in changes {
        for other in others {
            let expected = |change: &str, other: &str| {
                let (_folder, db) = with_table(rows, key);
                let mut connection = ClientContext::new(db);
                run(&mut connection, change);
                run(&mut connection, other);
                look(&mut connection)
            };
            // what others say is of the table before an ALTER
            let right = expected(change, if altered { "SELECT 1" } else { other });
            // whether the others come before what the transaction does
            for first in [true, false].into_iter().filter(|first| !(altered && *first)) {
                let (folder, db) = with_table(rows, key);
                let (mut one, mut two) = (ClientContext::new(db.clone()), ClientContext::new(db.clone()));
                run(&mut one, "BEGIN; SELECT count(*) FROM t");
                if first {
                    run(&mut two, other);
                }
                let changed = change.split("; ").try_for_each(|sql| one.query(sql).map(|_| ()));
                if altered {
                    let refused = two
                        .query(other)
                        .is_err_and(|error| error.to_string().contains("TransactionContext Error"));
                    assert!(refused, "{change} | {other}");
                } else if !first {
                    run(&mut two, other);
                }
                if let Err(error) = changed.and_then(|()| one.query("COMMIT").map(|_| ())) {
                    found.push(format!("{change} | {other} | first {first}: {error}"));
                    continue;
                }
                let after = look(&mut two);
                drop((one, two, db));
                let again = look(&mut ClientContext::new(folder.open()));
                for (when, got) in [("after the commit", after), ("opened again", again)] {
                    if got != right {
                        found.push(format!(
                            "{change} | {other} | first {first}, {when}: {} not {}",
                            &got[..got.len().min(60)],
                            &right[..right.len().min(60)]
                        ));
                    }
                }
            }
        }
    }
    found
}

fn check(rows: Rows, key: bool) {
    let mut found = differences(rows, key, &CHANGES, &OTHERS, false);
    if key {
        found.extend(differences(rows, key, &CONFLICTS, &OTHERS, false));
    }
    assert!(
        found.is_empty(),
        "{} differ, {rows:?}:\n{}",
        found.len(),
        found.join("\n")
    );
}

#[test]
fn rows_in_the_file() {
    check(Rows::File, false);
}

#[test]
fn rows_in_the_log() {
    check(Rows::Log, false);
}

#[test]
fn rows_in_the_file_and_the_log() {
    check(Rows::Both, false);
}

#[test]
fn rows_in_the_file_with_a_key() {
    check(Rows::File, true);
}

#[test]
fn rows_in_the_file_and_the_log_with_a_key() {
    check(Rows::Both, true);
}

/// All rows away, and others in their place, beside rows that others added.
#[test]
fn all_rows_replaced() {
    let changes = [
        "DELETE FROM t; INSERT INTO t SELECT i, 'new', 0 FROM range(3000) r(i)",
        "TRUNCATE t; INSERT INTO t VALUES (1, 'new', 0)",
        "UPDATE t SET v = v + 1; INSERT INTO t VALUES (4000, 'new', 0)",
    ];
    let mut found = Vec::new();
    for rows in [Rows::File, Rows::Log, Rows::Both] {
        found.extend(differences(rows, false, &changes, &OTHERS[..1], false));
    }
    assert!(found.is_empty(), "{}", found.join("\n"));
}

/// Others can't write to a table that a transaction altered: they are told so, and what the transaction did is all there.
#[test]
fn altered_tables() {
    let changes = [
        "ALTER TABLE t ADD COLUMN z INTEGER; DELETE FROM t WHERE i = 5; INSERT INTO t VALUES (4000, 'new', 1, 2)",
        "DELETE FROM t WHERE i = 5; ALTER TABLE t ADD COLUMN z INTEGER; INSERT INTO t VALUES (4000, 'new', 1, 2)",
        "DELETE FROM t WHERE i = 5; INSERT INTO t VALUES (4000, 'new', 1); ALTER TABLE t ALTER v TYPE BIGINT; \
         UPDATE t SET v = 3 WHERE i = 4; INSERT INTO t VALUES (4001, 'new', 1)",
    ];
    let mut found = Vec::new();
    for rows in [Rows::File, Rows::Both] {
        found.extend(differences(rows, false, &changes, &OTHERS[..3], true));
    }
    assert!(found.is_empty(), "{}", found.join("\n"));
}

/// Both change rows and add some, in transactions that are open at the same time, and either commits first.
#[test]
fn two_transactions() {
    let mine = [
        "DELETE FROM t WHERE i = 5; INSERT INTO t VALUES (4000, 'new', 1), (4001, 'new', 2)",
        "UPDATE t SET s = 'mine' WHERE i = 5; INSERT INTO t VALUES (4000, 'new', 1)",
    ];
    let theirs = [
        "DELETE FROM t WHERE i = 7; INSERT INTO t VALUES (5000, 'other', 1), (5001, 'other', 2), (5002, 'other', 3)",
        "UPDATE t SET s = 'theirs' WHERE i = 2999; INSERT INTO t VALUES (5000, 'other', 1)",
    ];
    let mut found = Vec::new();
    for (rows, key) in [
        (Rows::File, false),
        (Rows::Log, false),
        (Rows::Both, false),
        (Rows::File, true),
    ] {
        for (mine, theirs) in mine
            .iter()
            .flat_map(|mine| theirs.iter().map(move |theirs| (mine, theirs)))
        {
            let right = {
                let (_folder, db) = with_table(rows, key);
                let mut connection = ClientContext::new(db);
                run(&mut connection, mine);
                run(&mut connection, theirs);
                look(&mut connection)
            };
            for mine_first in [true, false] {
                let (folder, db) = with_table(rows, key);
                let (mut one, mut two) = (ClientContext::new(db.clone()), ClientContext::new(db.clone()));
                for connection in [&mut one, &mut two] {
                    run(connection, "BEGIN; SELECT count(*) FROM t");
                }
                run(&mut one, mine);
                run(&mut two, theirs);
                let (first, second) = if mine_first {
                    (&mut one, &mut two)
                } else {
                    (&mut two, &mut one)
                };
                run(first, "COMMIT");
                run(second, "COMMIT");
                let after = look(&mut two);
                drop((one, two, db));
                let again = look(&mut ClientContext::new(folder.open()));
                if after != right || again != right {
                    found.push(format!(
                        "{rows:?}, key {key}: {mine} | {theirs} | mine first {mine_first}:\n  {after}\n  {again}\n  not {right}"
                    ));
                }
            }
        }
    }
    assert!(found.is_empty(), "{} differ:\n{}", found.len(), found.join("\n"));
}

/// A statement whose commit a DEFERRED key refuses takes back what it did, and nothing that another connection
/// committed while it waited for it.
#[test]
fn a_refused_statement_takes_back_nothing_of_others() {
    for table in ["d", "t"] {
        let db = DatabaseInstance::new();
        let mut one = ClientContext::new(db.clone());
        run(
            &mut one,
            "CREATE TABLE d (i BIGINT PRIMARY KEY DEFERRED); INSERT INTO d VALUES (-1)",
        );
        run(&mut one, "CREATE TABLE t (i BIGINT)");
        let mut two = ClientContext::new(db.clone());
        let waiting = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            two.query("INSERT INTO d VALUES (-1)")
                .map(drop)
                .map_err(|error| error.to_string())
        });
        run(
            &mut one,
            &format!("INSERT INTO {table} SELECT i FROM range(600000) r(i) ORDER BY hash(i)"),
        );
        assert!(waiting.join().unwrap().is_err());
        let rows = one
            .query(&format!("SELECT count(*) FROM {table} WHERE i >= 0"))
            .unwrap();
        assert_eq!(rows.value(0, 0).try_to_string().unwrap(), "600000", "{table}");
    }
}

/// A DEFERRED key that another connection made while a statement waited is checked like any other.
#[test]
fn a_deferred_key_made_meanwhile_is_checked() {
    // on a busy machine the INSERT can come before the CREATE TABLE, which says nothing
    let mut checked = 0;
    for _ in 0..50 {
        if checked == 3 {
            break;
        }
        let db = DatabaseInstance::new();
        let mut one = ClientContext::new(db.clone());
        let after = |millis: u64, sql: &'static str| {
            let mut connection = ClientContext::new(db.clone());
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(millis));
                connection.query(sql).map(drop).map_err(|error| error.to_string())
            })
        };
        let made = after(50, "CREATE TABLE d (i BIGINT PRIMARY KEY DEFERRED)");
        let added = after(100, "INSERT INTO d VALUES (1), (1)");
        run(
            &mut one,
            "CREATE TABLE t AS SELECT i FROM range(3000000) r(i) ORDER BY hash(i)",
        );
        made.join().unwrap().unwrap();
        let error = added.join().unwrap().expect_err("a duplicate went in");
        if error.contains("does not exist") {
            continue;
        }
        checked += 1;
        assert!(error.contains("duplicate key"), "{error}");
        let rows = one.query("SELECT count(*) FROM d").unwrap();
        assert_eq!(rows.value(0, 0).try_to_string().unwrap(), "0");
    }
    assert_eq!(checked, 3, "the INSERT never came after the CREATE TABLE");
}
