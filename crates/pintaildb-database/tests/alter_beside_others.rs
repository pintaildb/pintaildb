//! A transaction alters a table whose rows others changed since it started: it takes their rows along, or its commit
//! fails. It never puts the rows it started with in the place of theirs.

use pintaildb_database::{ClientContext, DatabaseInstance};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!("alter-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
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
        connection
            .query(statement)
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
    }
}

/// How many rows `table` has, a hash over them, and those that the statements below are about.
fn look(connection: &mut ClientContext, table: &str) -> String {
    let sql = format!(
        "SELECT count(*) || ' rows, ' || sum(hash(i, s)::HUGEINT) || ', ' || string_agg(i || ':' || s, ' ' ORDER BY i) \
         FILTER (i NOT BETWEEN 10 AND 2999) FROM {table}"
    );
    let result = connection.query(&sql).unwrap_or_else(|error| panic!("{error}"));
    result.value(0, 0).try_to_string().unwrap()
}

/// 3,000 rows in the file, or in the log only.
fn with_table(in_file: bool) -> (Folder, Arc<DatabaseInstance>) {
    let folder = Folder::new();
    {
        let mut connection = ClientContext::new(folder.open());
        run(&mut connection, "PRAGMA disable_checkpoint_on_shutdown");
        run(&mut connection, "CREATE TABLE t (i BIGINT, s VARCHAR, w INTEGER)");
        run(
            &mut connection,
            "INSERT INTO t SELECT i, 'text ' || i, 1 FROM range(3000) r(i)",
        );
        if in_file {
            run(&mut connection, "CHECKPOINT");
        }
    }
    let db = folder.open();
    (folder, db)
}

const OTHERS: [&str; 4] = [
    "INSERT INTO t VALUES (-1, 'other', 1)",
    "UPDATE t SET s = 'other' WHERE i = 7",
    "DELETE FROM t WHERE i = 8",
    "INSERT INTO t VALUES (-1, 'other', 1); CHECKPOINT; DELETE FROM t WHERE i = 8",
];

/// ALTERs that say nothing about the rows, and the name of the table after them.
const ALTERS: [(&str, &str); 9] = [
    ("ALTER TABLE t ADD COLUMN z INTEGER DEFAULT 3", "t"),
    ("ALTER TABLE t DROP COLUMN w", "t"),
    ("ALTER TABLE t ALTER w TYPE VARCHAR", "t"),
    ("ALTER TABLE t RENAME w TO x", "t"),
    ("ALTER TABLE t RENAME TO q", "q"),
    ("ALTER TABLE t ALTER s SET DEFAULT 'none'", "t"),
    ("COMMENT ON TABLE t IS 'text'", "t"),
    ("COMMENT ON COLUMN t.s IS 'text'", "t"),
    (
        "ALTER TABLE t ADD COLUMN z INTEGER; ALTER TABLE t RENAME TO q; COMMENT ON TABLE q IS 'text'",
        "q",
    ),
];

/// What `one` does in a transaction, with `other` done between its start and that, and how the commit went.
fn beside(in_file: bool, one: &str, other: &str, name: &str) -> (Result<(), String>, String, String) {
    let (folder, db) = with_table(in_file);
    let (mut first, mut second) = (ClientContext::new(db.clone()), ClientContext::new(db.clone()));
    run(&mut first, "BEGIN; SELECT count(*) FROM t");
    run(&mut second, other);
    run(&mut first, one);
    let committed = first.query("COMMIT").map(drop).map_err(|error| error.to_string());
    let name = if committed.is_ok() { name } else { "t" };
    let after = look(&mut second, name);
    drop((first, second, db));
    let again = look(&mut ClientContext::new(folder.open()), name);
    (committed, after, again)
}

/// Each of `statements` after the other, without transactions.
fn in_turn(in_file: bool, statements: &[&str], name: &str) -> String {
    let (_folder, db) = with_table(in_file);
    let mut connection = ClientContext::new(db);
    statements.iter().for_each(|sql| run(&mut connection, sql));
    look(&mut connection, name)
}

/// A transaction that changed no rows itself alters the table with those of others, as it is then.
#[test]
fn an_alter_takes_the_rows_of_others_along() {
    let mut found = Vec::new();
    for in_file in [true, false] {
        for (alter, name) in ALTERS {
            for other in OTHERS {
                for more in [
                    "",
                    "DELETE FROM {} WHERE i = 5; INSERT INTO {} (i, s) VALUES (4000, 'new')",
                ] {
                    let more = more.replace("{}", name);
                    let one = if more.is_empty() {
                        alter.to_string()
                    } else {
                        format!("{alter}; {more}")
                    };
                    let right = in_turn(in_file, &[other, &one], name);
                    let (committed, after, again) = beside(in_file, &one, other, name);
                    if committed.is_err() || after != right || again != right {
                        found.push(format!(
                            "{one} | {other} | in file {in_file}: {committed:?}\n  {after}\n  {again}\n  not {right}"
                        ));
                    }
                }
            }
        }
    }
    assert!(found.is_empty(), "{} are wrong:\n{}", found.len(), found.join("\n"));
}

/// One that did has rows of its own that aren't those of the others: its commit fails, and what they did stays.
#[test]
fn an_alter_after_changes_fails_beside_those_of_others() {
    let changes = [
        "DELETE FROM t WHERE i = 5",
        "UPDATE t SET s = 'mine' WHERE i = 5",
        "INSERT INTO t VALUES (4000, 'new', 1)",
    ];
    let mut found = Vec::new();
    for in_file in [true, false] {
        for change in changes {
            for (alter, name) in ALTERS {
                for other in OTHERS {
                    let one = format!("{change}; {alter}");
                    let right = in_turn(in_file, &[other], "t");
                    let (committed, after, again) = beside(in_file, &one, other, name);
                    let refused = committed
                        .as_ref()
                        .is_err_and(|error| error.contains("Transaction conflict"));
                    if !refused || after != right || again != right {
                        found.push(format!(
                            "{one} | {other} | in file {in_file}: {committed:?}\n  {after}\n  {again}\n  not {right}"
                        ));
                    }
                }
            }
        }
    }
    assert!(found.is_empty(), "{} are wrong:\n{}", found.len(), found.join("\n"));
}

/// Where nobody else changed rows there is nothing to refuse.
#[test]
fn an_alter_is_not_refused_without_changes_of_others() {
    let others = [
        "SELECT 1",
        "CHECKPOINT",
        "BEGIN; DELETE FROM t WHERE i = 8; INSERT INTO t VALUES (-1, 'other', 1); ROLLBACK",
        "DELETE FROM t WHERE i = -5",
        "UPDATE t SET s = 'none' WHERE i = -5",
        "DELETE FROM t WHERE i = -5 RETURNING *",
        "UPDATE t SET s = 'none' WHERE i = -5 RETURNING i, s",
        "INSERT INTO t SELECT * FROM t WHERE i = -5",
        "CREATE TABLE u (i BIGINT); INSERT INTO u VALUES (1)",
    ];
    let mut found = Vec::new();
    for in_file in [true, false] {
        for change in [
            "DELETE FROM t WHERE i = 5; ",
            "INSERT INTO t VALUES (4000, 'new', 1); ",
            "",
        ] {
            for (alter, name) in ALTERS {
                for other in others {
                    let one = format!("{change}{alter}");
                    let right = in_turn(in_file, &[&one], name);
                    let (committed, after, again) = beside(in_file, &one, other, name);
                    if committed.is_err() || after != right || again != right {
                        found.push(format!(
                            "{one} | {other} | in file {in_file}: {committed:?}\n  {after}\n  {again}\n  not {right}"
                        ));
                    }
                }
            }
        }
    }
    assert!(found.is_empty(), "{} are wrong:\n{}", found.len(), found.join("\n"));
}

/// A DROP wins over what others wrote to the table, and so does a table made in its place.
#[test]
fn a_dropped_table_is_gone_with_the_rows_of_others() {
    for (one, right) in [
        (
            "DROP TABLE t; CREATE TABLE t (i BIGINT, s VARCHAR); INSERT INTO t VALUES (4000, 'new')",
            "1 rows",
        ),
        (
            "CREATE OR REPLACE TABLE t AS SELECT 4000::BIGINT AS i, 'new' AS s",
            "1 rows",
        ),
    ] {
        let (committed, after, again) = beside(true, one, "INSERT INTO t VALUES (-1, 'other', 1)", "t");
        assert_eq!(committed, Ok(()), "{one}");
        assert!(after.starts_with(right) && after == again, "{one}: {after}, {again}");
    }
}

/// A statement of another connection that failed changed nothing, so there is nothing to refuse.
#[test]
fn an_alter_is_not_refused_after_a_failed_statement_of_others() {
    for in_file in [true, false] {
        let (folder, db) = with_table(in_file);
        let (mut first, mut second) = (ClientContext::new(db.clone()), ClientContext::new(db.clone()));
        run(&mut first, "BEGIN; DELETE FROM t WHERE i = 5");
        for failing in [
            "INSERT INTO t SELECT i, s, error('no')::INTEGER FROM t",
            "UPDATE t SET w = CAST(s AS INTEGER)",
            "DELETE FROM t WHERE CAST(s AS INTEGER) = 1",
        ] {
            assert!(second.query(failing).is_err(), "{failing}");
        }
        run(&mut first, "ALTER TABLE t ADD COLUMN z INTEGER; COMMIT");
        let right = in_turn(in_file, &["DELETE FROM t WHERE i = 5"], "t");
        assert_eq!(look(&mut second, "t"), right, "in file {in_file}");
        drop((first, second, db));
        assert_eq!(
            look(&mut ClientContext::new(folder.open()), "t"),
            right,
            "in file {in_file}"
        );
    }
}

/// Between two ALTERs of a transaction, a change of others is refused, or the commit of the transaction is: one of
/// both goes through, and nothing of it is missing.
#[test]
fn a_change_of_others_between_two_alters_is_not_lost() {
    let alters = [
        "COMMENT ON TABLE t IS 'text'",
        "ALTER TABLE t ADD COLUMN z INTEGER",
        "ALTER TABLE t ALTER s SET DEFAULT 'x'",
    ];
    for in_file in [true, false] {
        for (one, two) in alters.iter().flat_map(|one| alters.iter().map(move |two| (one, two))) {
            // a column can be added once
            if one == two && one.contains("ADD COLUMN") {
                continue;
            }
            for before in ["", "DELETE FROM t WHERE i = 5"] {
                for other in &OTHERS[..3] {
                    let what = format!("{before} | {one} | {other} | {two} | in file {in_file}");
                    let (folder, db) = with_table(in_file);
                    let (mut first, mut second) = (ClientContext::new(db.clone()), ClientContext::new(db.clone()));
                    run(&mut first, "BEGIN; SELECT count(*) FROM t");
                    if !before.is_empty() {
                        run(&mut first, before);
                    }
                    run(&mut first, one);
                    let changed = second.query(other).is_ok();
                    run(&mut first, two);
                    let committed = first.query("COMMIT").is_ok();
                    assert!(changed != committed, "{what}: changed {changed}, committed {committed}");
                    let kept: &[&str] = match (changed, before.is_empty()) {
                        (true, _) => &[other],
                        (false, false) => &[before],
                        (false, true) => &[],
                    };
                    let right = in_turn(in_file, kept, "t");
                    assert_eq!(look(&mut second, "t"), right, "{what}");
                    drop((first, second, db));
                    assert_eq!(look(&mut ClientContext::new(folder.open()), "t"), right, "{what}");
                }
            }
        }
    }
}

/// After such a refusal, the connection and the table take changes as before, also the same ones.
#[test]
fn a_refused_alter_leaves_the_connection_and_the_table_usable() {
    for in_file in [true, false] {
        let (folder, db) = with_table(in_file);
        let (mut first, mut second) = (ClientContext::new(db.clone()), ClientContext::new(db.clone()));
        let mine = "DELETE FROM t WHERE i = 5; ALTER TABLE t ADD COLUMN z INTEGER DEFAULT 3";
        run(&mut first, "BEGIN");
        run(&mut first, "SELECT count(*) FROM t");
        run(&mut first, "DELETE FROM t WHERE i = 5");
        run(&mut second, OTHERS[0]);
        run(&mut first, "ALTER TABLE t ADD COLUMN z INTEGER DEFAULT 3");
        let error = first.query("COMMIT").map(drop).unwrap_err().to_string();
        assert!(error.contains("Transaction conflict"), "{error}");
        run(&mut first, "BEGIN");
        run(&mut first, mine);
        run(&mut first, "COMMIT; CHECKPOINT");
        run(&mut second, "INSERT INTO t VALUES (4000, 'new', 1, 2)");
        let right = in_turn(
            in_file,
            &[OTHERS[0], mine, "INSERT INTO t VALUES (4000, 'new', 1, 2)"],
            "t",
        );
        for connection in [&mut first, &mut second] {
            assert_eq!(look(connection, "t"), right, "in file {in_file}");
        }
        drop((first, second, db));
        assert_eq!(
            look(&mut ClientContext::new(folder.open()), "t"),
            right,
            "in file {in_file}"
        );
    }
}

/// A MERGE or an INSERT that ends up changing nothing may count as a change, but nothing is lost either way.
#[test]
fn nothing_is_lost_beside_a_merge_or_insert_that_changes_nothing() {
    let key = "CREATE UNIQUE INDEX k ON t (i)";
    for in_file in [true, false] {
        for other in [
            "INSERT INTO t VALUES (7, 'other', 1) ON CONFLICT DO NOTHING",
            "MERGE INTO t USING (SELECT 7 AS i) u ON t.i = u.i WHEN MATCHED AND t.w = 100 THEN DELETE",
        ] {
            let (folder, db) = with_table(in_file);
            let (mut first, mut second) = (ClientContext::new(db.clone()), ClientContext::new(db.clone()));
            run(&mut second, key);
            run(&mut first, "BEGIN; DELETE FROM t WHERE i = 5");
            run(&mut second, other);
            run(&mut first, "ALTER TABLE t ALTER s SET DEFAULT 'none'");
            let committed = first.query("COMMIT").map(drop).map_err(|error| error.to_string());
            eprintln!("{other} | in file {in_file}: {committed:?}");
            let kept: &[&str] = if committed.is_ok() {
                &["DELETE FROM t WHERE i = 5"]
            } else {
                &[]
            };
            let right = in_turn(in_file, kept, "t");
            assert_eq!(look(&mut second, "t"), right, "{other}");
            drop((first, second, db));
            assert_eq!(look(&mut ClientContext::new(folder.open()), "t"), right, "{other}");
        }
    }
}

/// What another connection did and had to take back, as its statement was refused or failed after it wrote rows, is no
/// change either: not of the table itself, nor of another one.
#[test]
fn an_alter_is_not_refused_after_statements_of_others_that_were_undone() {
    for in_file in [true, false] {
        for change in ["", "DELETE FROM t WHERE i = 5; "] {
            for (alter, name) in ALTERS {
                let (folder, db) = with_table(in_file);
                let (mut first, mut second) = (ClientContext::new(db.clone()), ClientContext::new(db.clone()));
                run(&mut second, "CREATE TABLE u (i BIGINT PRIMARY KEY)");
                run(&mut second, "INSERT INTO u VALUES (1)");
                run(&mut first, "BEGIN; SELECT count(*) FROM t");
                run(&mut first, &format!("{change}{alter}"));
                run(&mut first, "ALTER TABLE u ADD COLUMN s VARCHAR");
                for refused in [
                    "ALTER TABLE t RENAME TO other",
                    "ALTER TABLE t ADD COLUMN other INTEGER",
                    "ALTER TABLE u RENAME TO other",
                    "INSERT INTO t VALUES (-1, 'other', 1)",
                    "INSERT INTO u SELECT 5000 - i FROM range(5000) r(i)",
                ] {
                    assert!(second.query(refused).is_err(), "{alter} | {refused}");
                }
                let committed = first.query("COMMIT").map(drop).map_err(|error| error.to_string());
                assert_eq!(committed, Ok(()), "{change}{alter} | in file {in_file}");
                let right = in_turn(in_file, &[&format!("{change}{alter}")], name);
                assert_eq!(look(&mut second, name), right, "{change}{alter}");
                drop((first, second, db));
                assert_eq!(
                    look(&mut ClientContext::new(folder.open()), name),
                    right,
                    "{change}{alter}"
                );
            }
        }
    }
}

/// An INSERT that failed after it had added rows, before the ALTER, isn't one either.
#[test]
fn an_alter_is_not_refused_after_an_insert_that_was_cut_back() {
    for in_file in [true, false] {
        let (folder, db) = with_table(in_file);
        let (mut first, mut second) = (ClientContext::new(db.clone()), ClientContext::new(db.clone()));
        run(&mut first, "BEGIN; DELETE FROM t WHERE i = 5");
        // the first vectors are added before the value that is no number
        let failing =
            "INSERT INTO t SELECT i, 'x', (CASE WHEN i = 9000 THEN 'no' ELSE '1' END)::INTEGER FROM range(10000) r(i)";
        assert!(second.query(failing).is_err());
        run(&mut first, "ALTER TABLE t ADD COLUMN z INTEGER; COMMIT");
        let right = in_turn(in_file, &["DELETE FROM t WHERE i = 5"], "t");
        assert_eq!(look(&mut second, "t"), right, "in file {in_file}");
        drop((first, second, db));
        assert_eq!(
            look(&mut ClientContext::new(folder.open()), "t"),
            right,
            "in file {in_file}"
        );
    }
}
