//! Foreign keys between rows that two transactions change at the same time.

use pintaildb::{Connection, Database};

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
}

/// The commit has to fail because of the foreign key.
fn commit_fails(connection: &mut Connection) {
    let error = connection.query("COMMIT").unwrap_err().to_string();
    assert!(error.contains("Violates foreign key constraint"), "{error}");
}

/// The values of the first column.
fn rows(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    (0..result.row_count())
        .map(|row| result.try_value(0, row).unwrap().try_to_string().unwrap())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Two connections to a database with parents 1 to 3, and a child of 3.
fn family() -> (Connection, Connection) {
    let database = Database::open_in_memory().unwrap();
    let (mut a, b) = (database.connect().unwrap(), database.connect().unwrap());
    run(&mut a, "CREATE TABLE parent(id INTEGER PRIMARY KEY, name VARCHAR)");
    run(
        &mut a,
        "CREATE TABLE child(id INTEGER, pid INTEGER REFERENCES parent(id))",
    );
    run(&mut a, "INSERT INTO parent VALUES (1, 'a'), (2, 'b'), (3, 'c')");
    run(&mut a, "INSERT INTO child VALUES (30, 3)");
    (a, b)
}

const PARENTS: &str = "SELECT id FROM parent ORDER BY id";
const ORPHANS: &str = "SELECT count(*) FROM child WHERE pid IS NOT NULL AND pid NOT IN (SELECT id FROM parent)";

#[test]
fn the_second_to_commit_fails() {
    // what takes the key of parent 1 away, and what references it
    let takes = [
        "DELETE FROM parent WHERE id = 1",
        "UPDATE parent SET id = 9 WHERE id = 1",
        "MERGE INTO parent USING (SELECT 1 AS k) s ON parent.id = s.k WHEN MATCHED THEN DELETE",
    ];
    let references = [
        "INSERT INTO child VALUES (10, 1)",
        "UPDATE child SET pid = 1 WHERE id = 30",
    ];
    for take in takes {
        for reference in references {
            for deletes_first in [true, false] {
                let (mut a, mut b) = family();
                run(&mut a, "BEGIN");
                run(&mut b, "BEGIN");
                run(&mut a, take);
                run(&mut b, reference);
                let (first, second) = if deletes_first {
                    (&mut a, &mut b)
                } else {
                    (&mut b, &mut a)
                };
                run(first, "COMMIT");
                commit_fails(second);
                assert_eq!(rows(&mut a, ORPHANS), "0", "{take}, {reference}, {deletes_first}");
                let left = if deletes_first {
                    "SELECT count(*) FROM child WHERE pid = 1"
                } else {
                    PARENTS
                };
                assert_eq!(rows(&mut b, left), if deletes_first { "0" } else { "1 2 3" });
            }
        }
    }
}

/// A statement outside of a transaction is checked against the rows of the database, and a transaction that is open
/// meanwhile at its commit.
#[test]
fn a_statement_by_itself_counts_too() {
    let (mut a, mut b) = family();
    run(&mut a, "BEGIN");
    run(&mut a, "INSERT INTO child VALUES (10, 1)");
    run(&mut b, "DELETE FROM parent WHERE id = 1");
    commit_fails(&mut a);
    run(&mut a, "BEGIN");
    run(&mut a, "DELETE FROM parent WHERE id = 2");
    run(&mut b, "INSERT INTO child VALUES (20, 2)");
    commit_fails(&mut a);
    assert_eq!(rows(&mut a, PARENTS), "2 3");
    assert_eq!(rows(&mut a, ORPHANS), "0");
}

#[test]
fn a_table_that_references_itself() {
    for deletes_first in [true, false] {
        let database = Database::open_in_memory().unwrap();
        let (mut a, mut b) = (database.connect().unwrap(), database.connect().unwrap());
        run(
            &mut a,
            "CREATE TABLE node(id INTEGER PRIMARY KEY, up INTEGER REFERENCES node(id))",
        );
        run(&mut a, "INSERT INTO node VALUES (1, NULL), (2, NULL)");
        run(&mut a, "BEGIN");
        run(&mut b, "BEGIN");
        run(&mut a, "DELETE FROM node WHERE id = 1");
        run(&mut b, "INSERT INTO node VALUES (3, 1)");
        let (first, second) = if deletes_first {
            (&mut a, &mut b)
        } else {
            (&mut b, &mut a)
        };
        run(first, "COMMIT");
        commit_fails(second);
        let left = if deletes_first { "2" } else { "1 2 3" };
        assert_eq!(rows(&mut a, "SELECT id FROM node ORDER BY id"), left);
    }
}

#[test]
fn a_table_made_in_the_transaction() {
    for deletes_first in [true, false] {
        let (mut a, mut b) = family();
        run(&mut a, "BEGIN");
        run(&mut b, "BEGIN");
        run(&mut a, "DELETE FROM parent WHERE id = 1");
        run(&mut b, "CREATE TABLE other(pid INTEGER REFERENCES parent(id))");
        run(&mut b, "INSERT INTO other VALUES (1)");
        let (first, second) = if deletes_first {
            (&mut a, &mut b)
        } else {
            (&mut b, &mut a)
        };
        run(first, "COMMIT");
        commit_fails(second);
        assert_eq!(rows(&mut a, PARENTS), if deletes_first { "2 3" } else { "1 2 3" });
    }
}

/// What doesn't touch the same key goes through, whichever commits first.
#[test]
fn other_changes_are_committed() {
    // of one transaction, and of the other
    let pairs = [
        (
            "DELETE FROM parent WHERE id = 1",
            "INSERT INTO child VALUES (20, 2), (21, NULL)",
        ),
        (
            "UPDATE parent SET name = 'z' WHERE id = 1",
            "INSERT INTO child VALUES (10, 1)",
        ),
        (
            "DELETE FROM child WHERE id = 30; DELETE FROM parent WHERE id = 3",
            "INSERT INTO child VALUES (10, 1)",
        ),
        (
            "DELETE FROM parent WHERE id = 1",
            "INSERT INTO parent VALUES (4, 'd'); INSERT INTO child VALUES (40, 4)",
        ),
        ("INSERT INTO parent VALUES (5, 'e')", "INSERT INTO child VALUES (10, 1)"),
        (
            "DELETE FROM parent WHERE id = 1",
            "UPDATE child SET id = 31 WHERE id = 30",
        ),
    ];
    for (one, other) in pairs {
        for one_first in [true, false] {
            let (mut a, mut b) = family();
            run(&mut a, "BEGIN");
            run(&mut b, "BEGIN");
            one.split("; ").for_each(|sql| run(&mut a, sql));
            other.split("; ").for_each(|sql| run(&mut b, sql));
            let (first, second) = if one_first { (&mut a, &mut b) } else { (&mut b, &mut a) };
            run(first, "COMMIT");
            run(second, "COMMIT");
            assert_eq!(rows(&mut a, ORPHANS), "0", "{one}, {other}");
        }
    }
}

/// A key that is deleted and added again in one transaction is there for the rows of another.
#[test]
fn a_key_that_comes_back() {
    let (mut a, mut b) = family();
    run(&mut a, "BEGIN");
    run(&mut b, "BEGIN");
    run(&mut a, "DELETE FROM parent WHERE id = 1");
    run(&mut a, "INSERT INTO parent VALUES (1, 'again')");
    run(&mut b, "INSERT INTO child VALUES (10, 1)");
    run(&mut a, "COMMIT");
    run(&mut b, "COMMIT");
    assert_eq!(
        rows(
            &mut a,
            "SELECT name FROM parent JOIN child ON pid = parent.id ORDER BY 1"
        ),
        "again c"
    );
}
