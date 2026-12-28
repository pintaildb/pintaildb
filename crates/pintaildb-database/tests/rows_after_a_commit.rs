//! Rows that come after a transaction changed a table in a file are rows like any other: later transactions change them
//! and a checkpoint writes them.

use pintaildb_database::{ClientContext, DatabaseInstance};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn file(name: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("rows_after_{name}.db"));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("db.wal"));
    path
}

fn run(db: &Arc<DatabaseInstance>, sql: &str) {
    let mut connection = ClientContext::new(db.clone());
    for statement in sql.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        connection
            .query(statement)
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
    }
}

fn text(db: &Arc<DatabaseInstance>, sql: &str) -> String {
    let result = ClientContext::new(db.clone()).query(sql).unwrap();
    result.value(0, 0).try_to_string().unwrap()
}

/// All rows, whatever is known of them.
const ROWS: &str = "SELECT count(*) || ' ' || sum(i + 0) || ' ' || sum(v + 0) || ' ' || min(s || '') || ' ' || \
                    count(*) FILTER (v + 0 = 9999) || ' ' || count(*) FILTER (v + 0 = 77) FROM t";
const NEW_ROWS: &str = "INSERT INTO t BY NAME SELECT -1 AS i, 77 AS v, 'new' AS s FROM range(30)";

#[test]
fn transactions_change_them() {
    let before = ["", "INSERT INTO t SELECT -1, 5, 'x' FROM range(30)"];
    let commits = [
        "BEGIN; UPDATE t SET v = 6 WHERE i = 7; COMMIT",
        "BEGIN; DELETE FROM t WHERE i = 7; COMMIT",
        "BEGIN; UPDATE t SET v = 6 WHERE i = 7; INSERT INTO t SELECT -2, 8, 'y' FROM range(30); COMMIT",
        "BEGIN; INSERT INTO t SELECT -2, 8, 'y' FROM range(30); DELETE FROM t WHERE i = 7 OR i = -2; COMMIT",
    ];
    let between = [
        "",
        "DELETE FROM t WHERE i = 2000",
        "UPDATE t SET v = 4 WHERE i = 2000",
        "ALTER TABLE t ADD COLUMN extra INTEGER DEFAULT 3",
        "DELETE FROM t WHERE i = 2000; ALTER TABLE t ALTER v TYPE BIGINT",
    ];
    let last = [
        "BEGIN; UPDATE t SET v = 9999 WHERE v = 77; COMMIT",
        "BEGIN; DELETE FROM t WHERE v = 77; COMMIT",
        "UPDATE t SET v = 9999 WHERE v = 77",
        "DELETE FROM t WHERE v = 77",
    ];
    let mut wrong = Vec::new();
    for before in before {
        for commit in commits {
            for between in between {
                for last in last {
                    let path = file("commits");
                    let db = DatabaseInstance::open_file(&path, false).unwrap();
                    let memory = DatabaseInstance::new();
                    for db in [&db, &memory] {
                        run(
                            db,
                            "SET checkpoint_threshold='1TB'; PRAGMA disable_checkpoint_on_shutdown; CREATE TABLE t AS \
                             SELECT range::INTEGER AS i, (range % 50)::INTEGER AS v, 'k' || range AS s FROM \
                             range(5000); CHECKPOINT",
                        );
                        [before, commit, between, NEW_ROWS].iter().for_each(|sql| run(db, sql));
                    }
                    let steps = format!("{before}; {commit}; {between}; {last}");
                    // (a checkpoint would go through all the ids in between)
                    let highest: i64 = text(&db, "SELECT max(rowid) FROM t").parse().unwrap();
                    if highest > 10_000 {
                        wrong.push(format!("{steps}: a row has the id {highest}"));
                        continue;
                    }
                    [&db, &memory].iter().for_each(|db| run(db, last));
                    let expected = text(&memory, ROWS);
                    let mut check = |db: &Arc<DatabaseInstance>, when: &str| {
                        let found = text(db, ROWS);
                        if found != expected {
                            wrong.push(format!("{steps}: {found} {when}, not {expected}"));
                        }
                    };
                    check(&db, "after the commit");
                    drop(db);
                    let db = DatabaseInstance::open_file(&path, false).unwrap();
                    check(&db, "from the log");
                    run(&db, "CHECKPOINT");
                    drop(db);
                    check(&DatabaseInstance::open_file(&path, false).unwrap(), "from the file");
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
}

#[test]
fn a_checkpoint_of_the_same_session_writes_them() {
    let path = file("checkpoint");
    let db = DatabaseInstance::open_file(&path, false).unwrap();
    run(
        &db,
        "PRAGMA disable_checkpoint_on_shutdown; CREATE TABLE t AS SELECT range::INTEGER AS i, 5 AS v, 'k' AS s FROM range(5000); CHECKPOINT; \
         INSERT INTO t SELECT -1, 5, 'x' FROM range(30); BEGIN; UPDATE t SET v = 6 WHERE i = 7; COMMIT; \
         DELETE FROM t WHERE i = 2000",
    );
    run(&db, NEW_ROWS);
    let highest: i64 = text(&db, "SELECT max(rowid) FROM t").parse().unwrap();
    assert!(highest < 10_000, "a row has the id {highest}");
    let before = text(&db, ROWS);
    run(&db, "CHECKPOINT");
    assert_eq!(text(&db, ROWS), before);
    drop(db);
    assert_eq!(text(&DatabaseInstance::open_file(&path, false).unwrap(), ROWS), before);
}

/// The rows that were there before come from a transaction, or beside one that was rolled back, another connection has a
/// transaction open meanwhile, and the last change is a MERGE or an INSERT with ON CONFLICT.
#[test]
fn other_statements_change_them() {
    let before = [
        "BEGIN; INSERT INTO t SELECT -1, 5, 'x' FROM range(30); COMMIT",
        "INSERT INTO t SELECT -1, 5, 'x' FROM range(30); BEGIN; INSERT INTO t SELECT -3, 5, 'z' FROM range(30); ROLLBACK",
    ];
    let commits = [
        "BEGIN; UPDATE t SET v = 6 WHERE i = 7; COMMIT",
        "BEGIN; INSERT INTO t SELECT -2, 8, 'y' FROM range(30); COMMIT",
    ];
    let last = [
        "BEGIN; MERGE INTO t USING (SELECT 77 AS w) ON v = w WHEN MATCHED THEN UPDATE SET v = 9999; COMMIT",
        "BEGIN; MERGE INTO t USING (SELECT 77 AS w) ON v = w WHEN MATCHED THEN DELETE; COMMIT",
        "BEGIN; ALTER TABLE t ALTER v TYPE BIGINT; UPDATE t SET v = 9999 WHERE v = 77; COMMIT",
    ];
    for before in before {
        for commit in commits {
            for last in last {
                for beside in [false, true] {
                    let steps = format!("{before}; {commit}; {last} (beside another: {beside})");
                    let path = file("others");
                    let db = DatabaseInstance::open_file(&path, false).unwrap();
                    let memory = DatabaseInstance::new();
                    for db in [&db, &memory] {
                        run(
                            db,
                            "SET checkpoint_threshold='1TB'; PRAGMA disable_checkpoint_on_shutdown; CREATE TABLE t AS \
                             SELECT range::INTEGER AS i, (range % 50)::INTEGER AS v, 'k' || range AS s FROM \
                             range(5000); CHECKPOINT",
                        );
                        run(db, before);
                        let mut other = ClientContext::new(db.clone());
                        if beside {
                            other.query("BEGIN").unwrap();
                            other.query("SELECT count(*) FROM t").unwrap();
                        }
                        [commit, "DELETE FROM t WHERE i = 2000", NEW_ROWS, last]
                            .iter()
                            .for_each(|sql| run(db, sql));
                    }
                    let expected = text(&memory, ROWS);
                    assert_eq!(text(&db, ROWS), expected, "{steps}");
                    drop(db);
                    let db = DatabaseInstance::open_file(&path, false).unwrap();
                    assert_eq!(text(&db, ROWS), expected, "{steps}, from the log");
                }
            }
        }
    }
}

#[test]
fn a_table_with_a_key() {
    let last = [
        "BEGIN; INSERT INTO t SELECT 9000 + range, 1 FROM range(30) ON CONFLICT DO UPDATE SET v = 9999; COMMIT",
        "BEGIN; UPDATE t SET v = 9999 WHERE v = 77; COMMIT",
        "BEGIN; DELETE FROM t WHERE v = 77; COMMIT",
    ];
    for change in ["DELETE FROM t WHERE i = 2000", "UPDATE t SET v = 4 WHERE i = 2000"] {
        for last in last {
            let path = file("key");
            let db = DatabaseInstance::open_file(&path, false).unwrap();
            let memory = DatabaseInstance::new();
            for db in [&db, &memory] {
                run(
                    db,
                    "PRAGMA disable_checkpoint_on_shutdown; CREATE TABLE t (i INTEGER PRIMARY KEY, v INTEGER); \
                     INSERT INTO t SELECT range, range % 50 FROM range(5000); CHECKPOINT; \
                     INSERT INTO t SELECT 8000 + range, 5 FROM range(30); BEGIN; UPDATE t SET v = 6 WHERE i = 7; COMMIT",
                );
                run(db, change);
                run(db, "INSERT INTO t SELECT 9000 + range, 77 FROM range(30)");
                run(db, last);
            }
            let rows = "SELECT count(*) || ' ' || sum(i + 0) || ' ' || sum(v + 0) FROM t";
            assert_eq!(text(&db, rows), text(&memory, rows), "{change}; {last}");
            drop(db);
            let db = DatabaseInstance::open_file(&path, false).unwrap();
            assert_eq!(text(&db, rows), text(&memory, rows), "{change}; {last}, from the log");
        }
    }
}

/// The transaction also alters the table, or makes it, for which the commit puts a new entry in the database.
#[test]
fn a_transaction_that_alters_the_table() {
    let before = ["", "INSERT INTO t SELECT -1, 5, 'x' FROM range(30)"];
    let add = "ALTER TABLE t ADD COLUMN e INTEGER DEFAULT 3";
    let more = "INSERT INTO t BY NAME SELECT -2 AS i, 8 AS v, 'y' AS s FROM range(30)";
    let update = "UPDATE t SET v = 6 WHERE i = 7";
    let commits = [
        add.to_string(),
        format!("{update}; {add}"),
        format!("{add}; {update}"),
        format!("{add}; {more}"),
        format!("{update}; {more}; {add}"),
        format!("DELETE FROM t WHERE i = 7; {more}; ALTER TABLE t ALTER v TYPE BIGINT"),
        format!("{update}; COMMENT ON TABLE t IS 'c'"),
        format!("{update}; ALTER TABLE t RENAME TO u; ALTER TABLE u RENAME TO t"),
        format!("CREATE TABLE u AS FROM t; DROP TABLE t; ALTER TABLE u RENAME TO t; {update}"),
        format!("CREATE TABLE u AS FROM t; DROP TABLE t; ALTER TABLE u RENAME TO t; DELETE FROM t; {more}"),
    ];
    let last = [
        "BEGIN; UPDATE t SET v = 9999 WHERE v = 77; COMMIT",
        "BEGIN; DELETE FROM t WHERE v = 77; COMMIT",
    ];
    let mut wrong = Vec::new();
    for before in before {
        for commit in &commits {
            for between in ["DELETE FROM t WHERE i = 2000", "UPDATE t SET v = 4 WHERE i = 2000"] {
                for last in last {
                    let path = file("altered");
                    let db = DatabaseInstance::open_file(&path, false).unwrap();
                    let memory = DatabaseInstance::new();
                    for db in [&db, &memory] {
                        run(
                            db,
                            "SET checkpoint_threshold='1TB'; PRAGMA disable_checkpoint_on_shutdown; CREATE TABLE t AS \
                             SELECT range::INTEGER AS i, (range % 50)::INTEGER AS v, 'k' || range AS s FROM \
                             range(5000); CHECKPOINT",
                        );
                        run(db, before);
                        run(db, &format!("BEGIN; {commit}; COMMIT"));
                        [between, NEW_ROWS, last].iter().for_each(|sql| run(db, sql));
                    }
                    let steps = format!("{before}; {commit}; {between}; {last}");
                    let (found, expected) = (text(&db, ROWS), text(&memory, ROWS));
                    if found != expected {
                        wrong.push(format!("{steps}: {found}, not {expected}"));
                        continue;
                    }
                    drop(db);
                    for when in ["from the log", "from the file"] {
                        let db = DatabaseInstance::open_file(&path, false).unwrap();
                        let found = text(&db, ROWS);
                        if found != expected {
                            wrong.push(format!("{steps}: {found} {when}, not {expected}"));
                        }
                        run(&db, "CHECKPOINT");
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
}

/// Whatever else a transaction does with the table, in the database that was opened and in one that is attached.
#[test]
fn whatever_the_transaction_does() {
    let update = "UPDATE t SET v = 6 WHERE i = 7";
    let ends = "DELETE FROM t WHERE k >= 4990";
    let alters = [
        "ALTER TABLE t ADD COLUMN e INTEGER DEFAULT 3",
        "ALTER TABLE t DROP COLUMN x",
        "ALTER TABLE t ALTER v TYPE BIGINT",
        "ALTER TABLE t ALTER v SET DEFAULT 5",
        "ALTER TABLE t ALTER k DROP DEFAULT",
        "ALTER TABLE t ALTER i SET NOT NULL",
        "ALTER TABLE t ALTER x DROP NOT NULL",
        "ALTER TABLE t ADD PRIMARY KEY (k)",
        "ALTER TABLE t RENAME x TO y",
        "ALTER TABLE t RENAME TO u; ALTER TABLE u RENAME TO t",
        "CREATE INDEX at_v ON t(v)",
        "CREATE INDEX at_v ON t(v); DROP INDEX at_v",
        "COMMENT ON TABLE t IS 'c'",
        "COMMENT ON COLUMN t.v IS 'c'",
        "TRUNCATE t",
        "MERGE INTO t USING (SELECT 7 AS i) AS n ON t.i = n.i WHEN MATCHED THEN DELETE",
        "CREATE OR REPLACE TABLE t AS FROM t",
        "",
    ];
    let mut wrong = Vec::new();
    let mut refused = Vec::new();
    for attached in [false, true] {
        for alter in alters {
            for with in ["", update, ends] {
                for (after, last) in [
                    (false, "BEGIN; UPDATE t SET v = 9999 WHERE v = 77; COMMIT"),
                    (true, "BEGIN; DELETE FROM t WHERE v = 77; COMMIT"),
                ] {
                    // the change comes before the ALTER or after it; and one in two is tried first and rolled back
                    let work = if after {
                        format!("{alter}; {with}")
                    } else {
                        format!("{with}; {alter}")
                    };
                    let first = if after {
                        format!("BEGIN; {work}; ROLLBACK; ")
                    } else {
                        String::new()
                    };
                    let commit = format!("{first}BEGIN; {work}; COMMIT");
                    let steps = format!("attached {attached}: {commit}; {last}");
                    let path = file("whatever");
                    let db = if attached {
                        let db = DatabaseInstance::new();
                        run(&db, &format!("ATTACH '{}' AS other", path.display()));
                        db
                    } else {
                        DatabaseInstance::open_file(&path, false).unwrap()
                    };
                    let memory = DatabaseInstance::new();
                    let used = |db: &Arc<DatabaseInstance>| {
                        if attached && !Arc::ptr_eq(db, &memory) {
                            "USE other; "
                        } else {
                            ""
                        }
                    };
                    let rows = |db: &Arc<DatabaseInstance>, name: &str| {
                        text(db, &ROWS.replace("FROM t", &format!("FROM {name}")))
                    };
                    for db in [&db, &memory] {
                        run(
                            db,
                            &format!(
                                "SET checkpoint_threshold='1TB'; PRAGMA disable_checkpoint_on_shutdown; {}CREATE \
                                 SEQUENCE q START 100000; CREATE TABLE t(i INTEGER, v INTEGER, s VARCHAR, k BIGINT \
                                 DEFAULT nextval('q'), x INTEGER); INSERT INTO t SELECT range, range % 50, 'k' || range, \
                                 range, 1 FROM range(5000); CHECKPOINT; INSERT INTO t BY NAME SELECT -1 AS i, 5 AS v, \
                                 'x' AS s FROM range(30)",
                                used(db)
                            ),
                        );
                    }
                    let mut failed = false;
                    for db in [&db, &memory] {
                        let mut connection = ClientContext::new(db.clone());
                        for sql in format!("{}{commit}", used(db))
                            .split(';')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            if let Err(error) = connection.query(sql) {
                                refused.push(format!("{steps}: {sql}: {error}"));
                                failed = true;
                                break;
                            }
                        }
                    }
                    if failed {
                        continue;
                    }
                    let between = "DELETE FROM t WHERE i = 2000";
                    let new = NEW_ROWS.replace("'new' AS s", "'new' AS s, 200000 + range AS k");
                    for db in [&db, &memory] {
                        [between, new.as_str(), last]
                            .iter()
                            .for_each(|sql| run(db, &format!("{}{sql}", used(db))));
                    }
                    let (found, expected) = (rows(&db, if attached { "other.t" } else { "t" }), rows(&memory, "t"));
                    if found != expected {
                        wrong.push(format!("{steps}: {found}, not {expected}"));
                        continue;
                    }
                    drop(db);
                    for when in ["from the log", "from the file"] {
                        match DatabaseInstance::open_file(&path, false) {
                            Ok(db) => {
                                let found = rows(&db, "t");
                                if found != expected {
                                    wrong.push(format!("{steps}: {found} {when}, not {expected}"));
                                }
                                run(&db, "CHECKPOINT");
                            }
                            Err(error) => wrong.push(format!("{steps}: not opened {when}: {error}")),
                        }
                    }
                }
            }
        }
    }
    println!("{} refused:\n{}", refused.len(), refused.join("\n"));
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
}

/// A database with 5,000 rows in the file, and 30 in the log if `in_log`, and one in memory with the same.
fn with_and_without_a_file(name: &str, in_log: bool) -> (PathBuf, Arc<DatabaseInstance>, Arc<DatabaseInstance>) {
    let path = file(name);
    let db = DatabaseInstance::open_file(&path, false).unwrap();
    let memory = DatabaseInstance::new();
    for db in [&db, &memory] {
        run(
            db,
            "SET checkpoint_threshold='1TB'; PRAGMA disable_checkpoint_on_shutdown; CREATE TABLE t AS SELECT \
             range::INTEGER AS i, (range % 50)::INTEGER AS v, 'k' || range AS s, 1 AS x FROM range(5000); CHECKPOINT",
        );
        if in_log {
            run(db, "INSERT INTO t SELECT 5000 + range, 5, 'x', 1 FROM range(30)");
        }
    }
    (path, db, memory)
}

/// All values of the rows, and how many have an id that another has too.
fn all_rows(db: &Arc<DatabaseInstance>) -> String {
    text(
        db,
        "SELECT count(*) || ' rows, ' || sum(hash(i, v, s)::HUGEINT) || ', new: ' || count(*) FILTER (i < 0) || \
         ', same ids: ' || count(*) - count(DISTINCT rowid) FROM t",
    )
}

/// What the file has when it is opened after a crash, and after a checkpoint and another opening.
fn after_a_crash(path: &Path, steps: &str, expected: &str, wrong: &mut Vec<String>) {
    for when in ["from the log", "from the file"] {
        match DatabaseInstance::open_file(path, false) {
            Ok(db) => {
                let found = all_rows(&db);
                if found != expected {
                    wrong.push(format!("{steps}: {found} {when}, not {expected}"));
                }
                run(&db, "CHECKPOINT");
            }
            Err(error) => wrong.push(format!("{steps}: not opened {when}: {error}")),
        }
    }
}

/// The last rows go and others come, in the transaction that altered the table or after it: no row gets the id of one
/// that is gone, by which the log would take it for that one.
#[test]
fn new_rows_after_the_last_ones_went() {
    let alters = [
        "ALTER TABLE t ADD COLUMN e INTEGER DEFAULT 3",
        "ALTER TABLE t DROP COLUMN x",
        "ALTER TABLE t ALTER v TYPE BIGINT",
        "ALTER TABLE t ALTER v SET DEFAULT 5",
        "ALTER TABLE t RENAME x TO y",
        "ALTER TABLE t RENAME TO u; ALTER TABLE u RENAME TO t",
        "COMMENT ON TABLE t IS 'c'",
        "CREATE INDEX at_v ON t(v)",
        "",
    ];
    let ends = [
        "DELETE FROM t WHERE i >= 4990",
        "DELETE FROM t WHERE i >= 5010",
        "TRUNCATE t",
    ];
    let mut wrong = Vec::new();
    for alter in alters {
        for end in ends {
            for (count, in_log) in [(3, true), (3, false), (60, true), (60, false)] {
                let new =
                    format!("INSERT INTO t BY NAME SELECT -1 - range AS i, 77 AS v, 'new' AS s FROM range({count})");
                for steps in [
                    format!("BEGIN; {alter}; {end}; {new}; COMMIT"),
                    format!("BEGIN; {end}; {alter}; {new}; COMMIT"),
                    format!("BEGIN; {end}; {new}; {alter}; COMMIT"),
                    format!("BEGIN; {alter}; {end}; COMMIT; {new}; UPDATE t SET v = 78 WHERE i = -2"),
                    format!("BEGIN; {alter}; {new}; {end}; COMMIT; {new}; DELETE FROM t WHERE i = -2"),
                ] {
                    let (path, db, memory) = with_and_without_a_file("ends", in_log);
                    let mut refused = None;
                    for db in [&db, &memory] {
                        let mut connection = ClientContext::new(db.clone());
                        for sql in steps.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                            if let Err(error) = connection.query(sql) {
                                refused = Some(format!("{sql}: {error}"));
                                break;
                            }
                        }
                    }
                    if let Some(refused) = refused {
                        println!("refused: {steps}: {refused}");
                        continue;
                    }
                    let expected = all_rows(&memory);
                    let found = all_rows(&db);
                    if found != expected {
                        wrong.push(format!("{steps}: {found} after the commit, not {expected}"));
                    }
                    drop(db);
                    after_a_crash(
                        &path,
                        &format!("rows in the log {in_log}: {steps}"),
                        &expected,
                        &mut wrong,
                    );
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
}

/// A transaction that altered the table is refused at its commit, as another changed the rows, and then done again.
#[test]
fn a_transaction_done_again_after_a_conflict() {
    let others = [
        "INSERT INTO t BY NAME SELECT -100 AS i, 1 AS v, 'other' AS s",
        "UPDATE t SET v = 12 WHERE i = 9",
        "DELETE FROM t WHERE i >= 5020",
    ];
    let works = [
        "ALTER TABLE t ADD COLUMN e INTEGER DEFAULT 3; UPDATE t SET v = 6 WHERE i = 7",
        "ALTER TABLE t DROP COLUMN x; DELETE FROM t WHERE i >= 4990",
        "UPDATE t SET v = 6 WHERE i = 7; ALTER TABLE t ALTER v TYPE BIGINT",
        "ALTER TABLE t RENAME x TO y; DELETE FROM t WHERE i = 7",
    ];
    let new = "INSERT INTO t BY NAME SELECT -1 - range AS i, 77 AS v, 'new' AS s FROM range(30)";
    let (mut wrong, mut conflicts) = (Vec::new(), 0);
    for other in others {
        for work in works {
            let steps = format!("{other} | {work}");
            let (path, db, memory) = with_and_without_a_file("conflict", true);
            let mut one = ClientContext::new(db.clone());
            let other_done = std::cell::Cell::new(false);
            // (another connection commits between the first two changes of the transaction)
            let mut attempt = |beside: Option<&str>| -> Result<(), String> {
                let done = (|| {
                    one.query("BEGIN")?;
                    one.query("SELECT count(*) FROM t")?;
                    let (first, rest) = work.split_once("; ").unwrap();
                    one.query(first)?;
                    beside.into_iter().for_each(|sql| {
                        other_done.set(ClientContext::new(db.clone()).query(sql).is_ok());
                    });
                    one.query(rest)?;
                    one.query(new)?;
                    one.query("COMMIT").map(|_| ())
                })();
                if done.is_err() {
                    let _ = one.query("ROLLBACK");
                }
                done.map_err(|error| error.to_string())
            };
            if attempt(Some(other)).is_err() {
                conflicts += 1;
                if let Err(error) = attempt(None) {
                    wrong.push(format!("{steps}: refused again: {error}"));
                    continue;
                }
            }
            drop(one);
            // (the other one is refused where the table is altered already)
            if other_done.get() {
                run(&memory, other);
            }
            run(&memory, &format!("{work}; {new}"));
            for db in [&db, &memory] {
                run(db, "UPDATE t SET v = 9999 WHERE v = 77 AND i > -20");
            }
            let (found, expected) = (all_rows(&db), all_rows(&memory));
            if found != expected {
                wrong.push(format!("{steps}: {found} after the commit, not {expected}"));
            }
            drop(db);
            after_a_crash(&path, &steps, &expected, &mut wrong);
        }
    }
    assert!(conflicts > 0);
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
}

/// Another transaction that is open while the table is altered reads what was there when it began, and what the other
/// one did is all in the file.
#[test]
fn a_transaction_open_beside_an_alter() {
    let works = [
        "ALTER TABLE t ADD COLUMN e INTEGER DEFAULT 3; DELETE FROM t WHERE i >= 4990",
        "UPDATE t SET v = 6 WHERE i = 7; ALTER TABLE t ALTER v TYPE BIGINT",
        "ALTER TABLE t DROP COLUMN x; UPDATE t SET v = 6 WHERE i = 7",
        "ALTER TABLE t RENAME x TO y; DELETE FROM t WHERE i = 7",
    ];
    let new = "INSERT INTO t BY NAME SELECT -1 - range AS i, 77 AS v, 'new' AS s FROM range(30)";
    let last = "DELETE FROM t WHERE i BETWEEN -5 AND -1; UPDATE t SET v = 9999 WHERE v = 77";
    let mut wrong = Vec::new();
    for work in works {
        for its_end in ["COMMIT", "ROLLBACK"] {
            let steps = format!("{work}, beside one that ends with {its_end}");
            let (path, db, memory) = with_and_without_a_file("open", true);
            let mut beside = ClientContext::new(db.clone());
            beside.query("BEGIN").unwrap();
            let sum = "SELECT count(*) || ' ' || sum(hash(i, v, s)::HUGEINT) FROM t";
            let mut read = || beside.query(sum).unwrap().value(0, 0).try_to_string().unwrap();
            let before = read();
            for db in [&db, &memory] {
                run(db, &format!("BEGIN; {work}; {new}; COMMIT; {last}"));
            }
            let after = read();
            if after != before {
                wrong.push(format!("{steps}: the open one read {before}, then {after}"));
            }
            beside.query(its_end).unwrap();
            drop(beside);
            for db in [&db, &memory] {
                run(
                    db,
                    "INSERT INTO t BY NAME SELECT -200 AS i, 8 AS v, 'late' AS s; DELETE FROM t WHERE i = -30",
                );
            }
            let (found, expected) = (all_rows(&db), all_rows(&memory));
            if found != expected {
                wrong.push(format!("{steps}: {found} after the commit, not {expected}"));
            }
            drop(db);
            after_a_crash(&path, &steps, &expected, &mut wrong);
        }
    }
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
}
