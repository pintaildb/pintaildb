//! Tables that one transaction drops or alters while another makes a table with a foreign key to them: only one of the
//! two goes through. And files of older versions, where both did.

use pintaildb::{Connection, Database};
use std::path::{Path, PathBuf};

fn run(connection: &mut Connection, sql: &str) {
    for sql in sql.split("; ") {
        connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
}

/// The values of the first column.
fn rows(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    (0..result.row_count())
        .map(|row| result.try_value(0, row).unwrap().try_to_string().unwrap())
        .collect::<Vec<_>>()
        .join(" ")
}

const TABLES: &str = "SELECT table_name FROM information_schema.tables ORDER BY 1";
const CHILD: &str =
    "CREATE TABLE child(id INTEGER, pid INTEGER REFERENCES parent(id)); INSERT INTO child VALUES (10, 1)";

/// A new folder for the files of a test, which goes with it.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("pintaildb-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A database with parents 1 and 2, and a table that has nothing to do with them.
fn database(path: &Path) -> Database {
    let database = Database::open(path, false).unwrap();
    let mut connection = database.connect().unwrap();
    run(
        &mut connection,
        "CREATE TABLE apart(i INTEGER); INSERT INTO apart VALUES (7); CREATE SCHEMA s; USE s",
    );
    run(
        &mut connection,
        "CREATE TABLE parent(id INTEGER PRIMARY KEY, name VARCHAR); INSERT INTO parent VALUES (1, 'a'), (2, 'b')",
    );
    database
}

/// A connection that uses the schema of the parents.
fn connect(database: &Database) -> Connection {
    let mut connection = database.connect().unwrap();
    run(&mut connection, "USE s");
    connection
}

/// The child's key finds its parents, and keeps them.
fn check_child(connection: &mut Connection) {
    assert_eq!(rows(connection, "SELECT pid FROM child"), "1");
    assert!(connection.query("INSERT INTO child VALUES (11, 9)").is_err());
    assert!(connection.query("DELETE FROM parent WHERE id = 1").is_err());
    assert!(connection.query("DROP TABLE parent").is_err());
    run(
        connection,
        "INSERT INTO child VALUES (12, 2); DELETE FROM child WHERE id = 12",
    );
}

/// The table that `sql` drops, if it does, is gone.
fn check_dropped(connection: &mut Connection, sql: &str) {
    if let Some(table) = sql.strip_prefix("DROP TABLE ") {
        let tables = rows(connection, TABLES);
        assert!(!tables.split(' ').any(|name| name == table), "{sql}: {tables}");
    }
}

#[test]
fn the_second_to_commit_fails() {
    // what is there before, what takes the parent away, the tables it leaves, and whether the error names both tables
    let takes = [
        ("", "DROP TABLE parent", "apart", true),
        (
            "CREATE TABLE first(pid INTEGER REFERENCES parent(id))",
            "DROP TABLE first; DROP TABLE parent",
            "apart",
            true,
        ),
        ("", "DROP SCHEMA s CASCADE", "apart", false),
        (
            "",
            "CREATE OR REPLACE TABLE parent(id INTEGER PRIMARY KEY)",
            "apart parent",
            true,
        ),
        ("", "ALTER TABLE parent RENAME TO renamed", "apart renamed", true),
        ("", "ALTER TABLE parent RENAME COLUMN id TO k", "apart parent", true),
    ];
    let folder = Folder::new("dropped-parents");
    for (number, (before, take, left, names_both)) in takes.into_iter().enumerate() {
        for take_first in [true, false] {
            let what = format!("{take}, first: {take_first}");
            let path = folder.0.join(format!("{number}-{take_first}.db"));
            {
                let database = database(&path);
                let (mut a, mut b) = (connect(&database), connect(&database));
                if !before.is_empty() {
                    run(&mut a, before);
                }
                run(&mut a, "BEGIN");
                run(&mut b, "BEGIN");
                run(&mut a, take);
                run(&mut b, CHILD);
                let (first, second) = if take_first { (&mut a, &mut b) } else { (&mut b, &mut a) };
                run(first, "COMMIT");
                let error = second.query("COMMIT").expect_err(&what).to_string();
                assert!(error.contains("Failed to commit"), "{what}: {error}");
                if names_both {
                    assert!(
                        error.contains("\"parent\"") && error.contains("\"child\""),
                        "{what}: {error}"
                    );
                }
                // a connection that has seen none of this goes on
                let mut other = database.connect().unwrap();
                run(&mut other, "INSERT INTO apart VALUES (8)");
                assert_eq!(rows(&mut other, "SELECT i FROM apart ORDER BY i"), "7 8", "{what}");
                let kept = if before.is_empty() {
                    "apart child parent"
                } else {
                    "apart child first parent"
                };
                assert_eq!(rows(&mut other, TABLES), if take_first { left } else { kept }, "{what}");
                if !take_first {
                    check_child(&mut b);
                }
            }
            let database = Database::open(&path, false).unwrap_or_else(|error| panic!("{what}: {error}"));
            let mut again = database.connect().unwrap();
            assert_eq!(rows(&mut again, "SELECT i FROM apart ORDER BY i"), "7 8", "{what}");
            if !take_first {
                check_child(&mut connect(&database));
            }
        }
    }
}

/// A statement outside of a transaction is as another transaction that commits at once.
#[test]
fn a_statement_by_itself_counts_too() {
    for drop_waits in [true, false] {
        let folder = Folder::new("dropped-parents-alone");
        let database = database(&folder.0.join("alone.db"));
        let (mut a, mut b) = (connect(&database), connect(&database));
        run(&mut a, "BEGIN");
        if drop_waits {
            run(&mut a, "DROP TABLE parent");
            run(&mut b, CHILD);
        } else {
            run(&mut a, CHILD);
            run(&mut b, "DROP TABLE parent");
        }
        let error = a.query("COMMIT").unwrap_err().to_string();
        assert!(error.contains("\"parent\"") && error.contains("\"child\""), "{error}");
        let mut other = database.connect().unwrap();
        let tables = if drop_waits { "apart child parent" } else { "apart" };
        assert_eq!(rows(&mut other, TABLES), tables);
    }
}

/// What leaves the key of the parent as it is goes through, whichever commits first.
#[test]
fn other_changes_are_committed() {
    let node = "CREATE TABLE node(id INTEGER PRIMARY KEY, up INTEGER REFERENCES node(id)); INSERT INTO node VALUES (1, NULL), (2, NULL)";
    // what is there before, and what the two transactions do
    let pairs = [
        ("", "ALTER TABLE parent ADD COLUMN extra INTEGER", CHILD),
        ("", "COMMENT ON TABLE parent IS 'those with children'", CHILD),
        (
            "CREATE TABLE first(pid INTEGER REFERENCES parent(id))",
            "DROP TABLE first",
            CHILD,
        ),
        ("", "CREATE TABLE second(pid INTEGER REFERENCES parent(id))", CHILD),
        ("", node, CHILD),
        (node, "DROP TABLE node", CHILD),
    ];
    for (before, one, other) in pairs {
        for one_first in [true, false] {
            let folder = Folder::new("kept-parents");
            let path = folder.0.join("kept.db");
            {
                let database = database(&path);
                let (mut a, mut b) = (connect(&database), connect(&database));
                if !before.is_empty() {
                    run(&mut a, before);
                }
                run(&mut a, "BEGIN");
                run(&mut b, "BEGIN");
                run(&mut a, one);
                run(&mut b, other);
                let (first, second) = if one_first { (&mut a, &mut b) } else { (&mut b, &mut a) };
                run(first, "COMMIT");
                run(second, "COMMIT");
                check_child(&mut a);
                check_dropped(&mut a, one);
            }
            let database = Database::open(&path, false).unwrap_or_else(|error| panic!("{one}: {error}"));
            check_child(&mut connect(&database));
            check_dropped(&mut connect(&database), one);
        }
    }
}

/// The log of the database at `path`, a copy of `start`, after `sql`.
fn log_of(start: &Path, path: &Path, sql: &str) -> Vec<u8> {
    std::fs::copy(start, path).unwrap();
    {
        let database = Database::open(path, false).unwrap();
        let mut connection = connect(&database);
        run(&mut connection, "PRAGMA disable_checkpoint_on_shutdown");
        run(&mut connection, sql);
    }
    std::fs::read(format!("{}.wal", path.display())).unwrap()
}

/// Whether entries, each with its size in front of a checksum, go from `position` to the end of `log`.
fn has_entries_from(log: &[u8], mut position: usize) -> bool {
    while position < log.len() {
        let Some(size) = log.get(position..position + 8) else {
            return false;
        };
        let size = u64::from_le_bytes(size.try_into().unwrap());
        if size == 0 || size > log.len() as u64 {
            return false;
        }
        position += 16 + size as usize;
    }
    position == log.len()
}

/// Older versions committed both, so that the log has the foreign key and then the drop, and the file didn't open.
#[test]
fn files_where_both_were_committed_open() {
    let folder = Folder::new("files-without-parents");
    let start = folder.0.join("start.db");
    run(&mut connect(&database(&start)), "CHECKPOINT");
    let created = log_of(&start, &folder.0.join("created.db"), CHILD);
    let dropped = log_of(
        &start,
        &folder.0.join("dropped.db"),
        "DROP TABLE parent; INSERT INTO main.apart VALUES (8)",
    );
    // both logs begin with the same version entry, and the rest of the second comes after the first
    let same = created.iter().zip(&dropped).take_while(|(a, b)| a == b).count();
    let entries = (1..=same)
        .find(|at| has_entries_from(&created, *at) && has_entries_from(&dropped, *at))
        .expect("where the entries start");
    let path = folder.0.join("both.db");
    std::fs::copy(&start, &path).unwrap();
    std::fs::write(
        format!("{}.wal", path.display()),
        [&created[..], &dropped[entries..]].concat(),
    )
    .unwrap();

    // from the log, then from a log that goes on, then from the file
    for end in ["PRAGMA disable_checkpoint_on_shutdown", "CHECKPOINT", "CHECKPOINT"] {
        let database = Database::open(&path, false).unwrap();
        let mut connection = connect(&database);
        assert_eq!(rows(&mut connection, TABLES), "apart child parent");
        assert_eq!(rows(&mut connection, "SELECT id FROM parent ORDER BY id"), "1 2");
        assert_eq!(rows(&mut connection, "SELECT i FROM main.apart ORDER BY i"), "7 8");
        check_child(&mut connection);
        run(&mut connection, end);
    }
    let database = Database::open(&path, false).unwrap();
    run(&mut connect(&database), "DROP TABLE child; DROP TABLE parent");
}
