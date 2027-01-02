//! `ALTER SEQUENCE ... OWNED BY` belongs to its transaction: a rollback undoes it.

use pintaildb::{Connection, Database};
use std::path::{Path, PathBuf};

fn run(connection: &mut Connection, statements: &[&str]) {
    for statement in statements {
        connection
            .query(statement)
            .unwrap_or_else(|e| panic!("{statement}: {e}"));
    }
}

/// The first value of the first row.
fn value(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

fn next(connection: &mut Connection, sequence: &str) -> String {
    value(connection, &format!("SELECT nextval('{sequence}')"))
}

fn count(connection: &mut Connection) -> String {
    value(connection, "SELECT count(*) FROM pintaildb_sequences()")
}

fn file(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!("pintaildb-sequence-owners-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    folder.join("a.db")
}

/// The file as a crash now would leave it, opened.
fn after_a_crash(path: &Path) -> Database {
    let copy = path.with_file_name("crashed.db");
    std::fs::copy(path, &copy).unwrap();
    let log = |path: &Path| PathBuf::from(format!("{}.wal", path.display()));
    if log(path).exists() {
        std::fs::copy(log(path), log(&copy)).unwrap();
    }
    Database::open(&copy, false).unwrap()
}

#[test]
fn a_rollback_undoes_the_owner() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    run(
        &mut connection,
        &[
            "CREATE SEQUENCE s",
            "CREATE TABLE a (i INTEGER)",
            "CREATE TABLE b (i INTEGER)",
        ],
    );
    assert_eq!(next(&mut connection, "s"), "1");
    run(&mut connection, &["BEGIN", "ALTER SEQUENCE s OWNED BY a"]);
    assert_eq!(next(&mut connection, "s"), "2");
    run(&mut connection, &["ROLLBACK", "DROP TABLE a"]);
    assert_eq!(next(&mut connection, "s"), "3");
    // it has no owner, so another table can still become that, and takes it along
    run(&mut connection, &["BEGIN", "ALTER SEQUENCE s OWNED BY b", "COMMIT"]);
    assert_eq!(next(&mut connection, "s"), "4");
    run(&mut connection, &["DROP TABLE b"]);
    assert_eq!(count(&mut connection), "0");
}

#[test]
fn a_rollback_undoes_the_new_name_of_an_owner() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    run(
        &mut connection,
        &[
            "CREATE SEQUENCE s",
            "CREATE TABLE a (i INTEGER)",
            "ALTER SEQUENCE s OWNED BY a",
            "BEGIN",
            "ALTER TABLE a RENAME TO b",
            "ROLLBACK",
            "CREATE TABLE b (i INTEGER)",
            "DROP TABLE b",
        ],
    );
    assert_eq!(next(&mut connection, "s"), "1");
    run(&mut connection, &["ALTER TABLE a RENAME TO c", "DROP TABLE c"]);
    assert_eq!(count(&mut connection), "0");
}

#[test]
fn the_sequence_stays_in_the_file() {
    for (name, end) in [("rollback", "ROLLBACK"), ("commit", "COMMIT")] {
        let path = file(name);
        {
            let database = Database::open(&path, false).unwrap();
            let mut connection = database.connect().unwrap();
            run(
                &mut connection,
                &["CREATE SEQUENCE s", "CREATE TABLE a (i INTEGER)", "CHECKPOINT"],
            );
            assert_eq!(next(&mut connection, "s"), "1");
            run(&mut connection, &["BEGIN", "ALTER SEQUENCE s OWNED BY a", end]);
            assert_eq!(next(&mut connection, "s"), "2");
            {
                let crashed = after_a_crash(&path);
                let mut connection = crashed.connect().unwrap();
                run(&mut connection, &["DROP TABLE a"]);
                assert_eq!(next(&mut connection, "s"), "3", "{end}, after a crash");
            }
            if end == "ROLLBACK" {
                run(&mut connection, &["DROP TABLE a"]);
                let crashed = after_a_crash(&path);
                assert_eq!(next(&mut crashed.connect().unwrap(), "s"), "3", "after a crash");
            }
        }
        let database = Database::open(&path, false).unwrap();
        assert_eq!(next(&mut database.connect().unwrap(), "s"), "3", "{end}, opened again");
        drop(database);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}

#[test]
fn an_owner_conflicts_with_no_other_transaction() {
    // what one transaction does, what another one does to the same sequence, and whether the drop of the table that owns
    // it in the end takes it along
    for (first, second, table) in [
        ("ALTER TABLE a RENAME TO c", "COMMENT ON SEQUENCE s IS 'x'", "c"),
        ("COMMENT ON SEQUENCE s IS 'x'", "ALTER TABLE a RENAME TO c", "c"),
        ("ALTER TABLE a RENAME TO c", "SELECT nextval('s')", "c"),
    ] {
        let database = Database::open_in_memory().unwrap();
        let (mut one, mut other) = (database.connect().unwrap(), database.connect().unwrap());
        run(
            &mut one,
            &[
                "CREATE SEQUENCE s",
                "CREATE TABLE a (i INTEGER)",
                "ALTER SEQUENCE s OWNED BY a",
                "BEGIN",
            ],
        );
        run(&mut other, &["BEGIN", "SELECT count(*) FROM a"]);
        run(&mut one, &[first]);
        run(&mut other, &[second]);
        let before: i64 = next(&mut one, "s").parse().unwrap();
        run(&mut one, &["COMMIT"]);
        run(&mut other, &["COMMIT"]);
        assert_eq!(next(&mut one, "s"), (before + 1).to_string(), "{first}; {second}");
        if first.contains("COMMENT") || second.contains("COMMENT") {
            assert_eq!(value(&mut one, "SELECT comment FROM pintaildb_sequences()"), "x");
        }
        run(&mut one, &[&format!("DROP TABLE {table}")]);
        assert_eq!(count(&mut one), "0", "{first}; {second}");
    }
}

#[test]
fn the_owner_that_was_committed_first_stays() {
    let database = Database::open_in_memory().unwrap();
    let (mut one, mut other) = (database.connect().unwrap(), database.connect().unwrap());
    run(
        &mut one,
        &[
            "CREATE SEQUENCE s",
            "CREATE TABLE a (i INTEGER)",
            "CREATE TABLE b (i INTEGER)",
            "BEGIN",
        ],
    );
    run(&mut other, &["BEGIN", "SELECT count(*) FROM a"]);
    run(&mut one, &["ALTER SEQUENCE s OWNED BY a"]);
    run(&mut other, &["ALTER SEQUENCE s OWNED BY b"]);
    run(&mut one, &["COMMIT"]);
    let error = other.query("COMMIT").expect_err("another table owns it").to_string();
    assert!(error.contains("already owned by"), "{error}");
    run(&mut other, &["DROP TABLE b"]);
    assert_eq!(next(&mut one, "s"), "1");
    run(&mut one, &["DROP TABLE a"]);
    assert_eq!(count(&mut one), "0");
}

/// A comment replaces the entry of the sequence. That keeps the owner that it got since the transaction started, whichever
/// of the two commits first.
#[test]
fn a_comment_keeps_an_owner_that_is_new() {
    let comment = ["BEGIN", "COMMENT ON SEQUENCE s IS 'x'"];
    for renamed in [false, true] {
        for comment_first in [false, true] {
            let database = Database::open_in_memory().unwrap();
            let (mut one, mut other) = (database.connect().unwrap(), database.connect().unwrap());
            run(&mut one, &["CREATE SEQUENCE s", "CREATE TABLE a (i INTEGER)"]);
            let (change, table) = if renamed {
                run(&mut one, &["ALTER SEQUENCE s OWNED BY a"]);
                ("ALTER TABLE a RENAME TO c", "c")
            } else {
                ("ALTER SEQUENCE s OWNED BY a", "a")
            };
            if comment_first {
                run(&mut one, &["BEGIN", change]);
                run(&mut other, &comment);
                run(&mut other, &["COMMIT"]);
                run(&mut one, &["COMMIT"]);
            } else {
                run(&mut other, &comment);
                run(&mut one, &[change]);
                run(&mut other, &["COMMIT"]);
            }
            let case = format!("{change}, comment first: {comment_first}");
            assert_eq!(
                value(&mut one, "SELECT comment FROM pintaildb_sequences()"),
                "x",
                "{case}"
            );
            if renamed {
                // a new table with the old name of the owner has nothing to do with it
                run(&mut one, &["CREATE TABLE a (i INTEGER)", "DROP TABLE a"]);
                assert_eq!(next(&mut one, "s"), "1", "{case}");
            }
            run(&mut one, &[&format!("DROP TABLE {table}")]);
            assert_eq!(count(&mut one), "0", "{case}");
        }
    }
}

/// A table that is dropped takes its sequence along. That and a comment on the sequence don't go together: the second of
/// the two is refused, so a comment doesn't bring a dropped owner back.
#[test]
fn a_comment_brings_no_dropped_owner_back() {
    let (drop, comment) = ("DROP TABLE a", "COMMENT ON SEQUENCE s IS 'x'");
    for (first, second, left) in [(drop, comment, "0"), (comment, drop, "1")] {
        for committed in [false, true] {
            let database = Database::open_in_memory().unwrap();
            let (mut one, mut other) = (database.connect().unwrap(), database.connect().unwrap());
            run(
                &mut one,
                &[
                    "CREATE SEQUENCE s",
                    "CREATE TABLE a (i INTEGER)",
                    "ALTER SEQUENCE s OWNED BY a",
                    "BEGIN",
                ],
            );
            // (the other transaction starts before the first one commits)
            run(&mut other, &["BEGIN", "SELECT count(*) FROM a"]);
            run(&mut one, &[first]);
            if committed {
                run(&mut one, &["COMMIT"]);
            }
            let case = format!("{first}; {second}, committed between: {committed}");
            assert!(other.query(second).is_err() || other.query("COMMIT").is_err(), "{case}");
            if !committed {
                run(&mut one, &["COMMIT"]);
            }
            assert_eq!(count(&mut one), left, "{case}");
            if left == "1" {
                run(&mut one, &[drop]);
                assert_eq!(count(&mut one), "0", "{case}");
            }
        }
    }
}
