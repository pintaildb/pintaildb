//! What tables, sequences and macros need of each other, also when transactions overlap.

use pintaildb::{Connection, Database};

fn connections() -> (Connection, Connection) {
    let database = Database::open_in_memory().unwrap();
    (database.connect().unwrap(), database.connect().unwrap())
}

fn run(connection: &mut Connection, statements: &[&str]) {
    for sql in statements {
        connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

fn fails(connection: &mut Connection, sql: &str, message: &str) {
    let error = connection.query(sql).expect_err(sql).to_string();
    assert!(error.contains(message), "{sql}: {error}");
}

fn count(connection: &mut Connection, sql: &str) -> String {
    connection
        .query(sql)
        .unwrap()
        .try_value(0, 0)
        .unwrap()
        .try_to_string()
        .unwrap()
}

#[test]
fn a_macro_that_a_table_calls_stays() {
    for table in [
        "CREATE TABLE t (i INTEGER, CHECK (positive(i)))",
        "CREATE TABLE t (i INTEGER, b BOOLEAN DEFAULT positive(1))",
        "CREATE TABLE t (i INTEGER, b BOOLEAN AS (positive(i)))",
        "CREATE TABLE t (i INTEGER, CHECK (main.positive(i)))",
    ] {
        let (mut one, _) = connections();
        run(&mut one, &["CREATE MACRO positive(x) AS x > 0", table]);
        fails(&mut one, "DROP MACRO positive", "table \"t\" depends on");
        run(
            &mut one,
            &["INSERT INTO t (i) VALUES (1)", "DROP MACRO positive CASCADE"],
        );
        fails(&mut one, "FROM t", "does not exist");
    }
    // one of the same name in another schema is another one
    let (mut one, _) = connections();
    run(
        &mut one,
        &[
            "CREATE SCHEMA s",
            "CREATE MACRO positive(x) AS x > 0",
            "CREATE MACRO s.positive(x) AS x > 1",
            "CREATE TABLE t (i INTEGER, CHECK (positive(i)))",
            "DROP MACRO s.positive",
        ],
    );
}

#[test]
fn a_table_is_not_committed_without_what_it_uses() {
    for (create, table, drop) in [
        (
            "CREATE SEQUENCE s",
            "CREATE TABLE t (i INTEGER DEFAULT nextval('s'))",
            "DROP SEQUENCE s",
        ),
        (
            "CREATE MACRO s(x) AS x > 0",
            "CREATE TABLE t (i INTEGER, CHECK (s(i)))",
            "DROP MACRO s",
        ),
    ] {
        let (mut one, mut two) = connections();
        run(&mut one, &[create, "BEGIN", table]);
        run(&mut two, &[drop]);
        fails(&mut one, "COMMIT", "subject \"s\" has been deleted");
        fails(&mut one, "FROM t", "does not exist");

        // and the other way round
        let (mut one, mut two) = connections();
        run(&mut one, &[create, "BEGIN", drop]);
        run(&mut two, &[table]);
        fails(&mut one, "COMMIT", "Could not commit DROP of \"s\"");
        run(&mut two, &["INSERT INTO t (i) VALUES (1)"]);
    }
    let (mut one, mut two) = connections();
    run(
        &mut one,
        &[
            "CREATE SEQUENCE s",
            "BEGIN",
            "CREATE TABLE t (i INTEGER DEFAULT nextval('s'))",
        ],
    );
    run(&mut two, &["DROP SEQUENCE s", "CREATE SEQUENCE s"]);
    fails(&mut one, "COMMIT", "\"s\" was dropped and re-created");
}

/// A table that calls a built-in function, or a macro of another schema, needs no macro of the same name.
#[test]
fn a_macro_of_the_same_name_can_go_meanwhile() {
    for (table, name) in [
        ("CREATE TABLE t (i VARCHAR, g VARCHAR AS (lower(i)))", "s.lower"),
        ("CREATE TABLE t (i VARCHAR DEFAULT lower('A'))", "s.lower"),
        ("CREATE TABLE t (i VARCHAR DEFAULT m('A'))", "s.m"),
        ("CREATE TABLE t (i VARCHAR DEFAULT s.m('A'))", "main.m"),
    ] {
        for table_first in [true, false] {
            let (mut one, mut two) = connections();
            run(
                &mut one,
                &[
                    "CREATE SCHEMA s",
                    "CREATE MACRO s.lower(x) AS 'b'",
                    "CREATE MACRO m(x) AS x",
                    "CREATE MACRO s.m(x) AS x",
                ],
            );
            let drop = format!("DROP MACRO {name}");
            let (first, second) = if table_first { (table, &*drop) } else { (&*drop, table) };
            run(&mut one, &["BEGIN", first]);
            run(&mut two, &["BEGIN", second, "COMMIT"]);
            run(&mut one, &["COMMIT", "INSERT INTO t(i) VALUES ('A')"]);
            assert_eq!(count(&mut two, "SELECT count(*) FROM t"), "1");
        }
    }
}

/// Where more than one macro can be meant, the commit fails: the table would else be without its macro.
#[test]
fn a_macro_that_may_be_meant_stays() {
    let (mut one, mut two) = connections();
    run(
        &mut one,
        &[
            "CREATE SCHEMA s",
            "CREATE SCHEMA s2",
            "CREATE MACRO s.m(x) AS x + 1",
            "CREATE MACRO s2.m(x) AS x + 2",
            "SET search_path = 's,main'",
            "BEGIN",
            "CREATE TABLE main.t (i INTEGER DEFAULT m(1))",
        ],
    );
    run(&mut two, &["DROP MACRO s.m"]);
    fails(&mut one, "COMMIT", "subject \"m\" has been deleted");

    // also through another macro
    let (mut one, mut two) = connections();
    run(
        &mut one,
        &[
            "CREATE MACRO inner_one(x) AS x + 1",
            "BEGIN",
            "CREATE MACRO outer_one(x) AS inner_one(x)",
            "CREATE TABLE t (i INTEGER DEFAULT outer_one(1))",
        ],
    );
    run(&mut two, &["DROP MACRO inner_one"]);
    fails(&mut one, "COMMIT", "subject \"inner_one\" has been deleted");
}

#[test]
fn the_owner_of_a_sequence_is_part_of_the_transaction() {
    let sequences = "SELECT count(*) FROM pintaildb_sequences()";
    let (mut one, mut two) = connections();
    run(
        &mut one,
        &[
            "CREATE SEQUENCE s",
            "CREATE TABLE a (i INTEGER)",
            "CREATE TABLE b (i INTEGER)",
        ],
    );
    fails(&mut one, "ALTER SEQUENCE s OWNED BY s", "can not become its own owner");
    run(
        &mut one,
        &["BEGIN", "ALTER SEQUENCE s OWNED BY a", "ROLLBACK", "DROP TABLE a"],
    );
    assert_eq!(count(&mut one, sequences), "1");

    run(
        &mut one,
        &["CREATE TABLE a (i INTEGER)", "BEGIN", "ALTER SEQUENCE s OWNED BY a"],
    );
    run(&mut two, &["ALTER SEQUENCE s OWNED BY b"]);
    fails(&mut one, "COMMIT", "\"s\" is already owned by \"b\"");
    run(&mut one, &["DROP TABLE a"]);
    assert_eq!(count(&mut one, sequences), "1");

    run(&mut one, &["CREATE SEQUENCE r", "BEGIN", "DROP TABLE b CASCADE"]);
    run(&mut two, &["ALTER SEQUENCE r OWNED BY b"]);
    fails(&mut one, "COMMIT", "Could not commit DROP of \"b\"");
    run(&mut two, &["DROP TABLE b"]);
    assert_eq!(count(&mut one, sequences), "0");

    run(
        &mut one,
        &[
            "CREATE SEQUENCE s",
            "CREATE TABLE a (i INTEGER)",
            "BEGIN",
            "ALTER SEQUENCE s OWNED BY a",
            "COMMIT",
        ],
    );
    // a comment keeps the owner, and the tables that use it
    run(
        &mut one,
        &[
            "CREATE TABLE u (i INTEGER DEFAULT nextval('s'))",
            "COMMENT ON SEQUENCE s IS 'c'",
        ],
    );
    fails(&mut one, "DROP SEQUENCE s", "depend");
    run(&mut one, &["DROP TABLE u", "DROP TABLE a"]);
    assert_eq!(count(&mut one, sequences), "0");
}

#[test]
fn a_trigger_is_not_committed_without_what_it_reads() {
    let trigger = "CREATE TRIGGER tr AFTER UPDATE OF j ON t INSERT INTO audit VALUES (1)";
    for change in ["ALTER TABLE t RENAME COLUMN j TO k", "DROP TABLE t", "DROP TABLE audit"] {
        for trigger_first in [true, false] {
            let (mut one, mut two) = connections();
            run(
                &mut one,
                &[
                    "CREATE TABLE t (i INTEGER, j INTEGER)",
                    "CREATE TABLE audit (x INTEGER)",
                    "INSERT INTO t VALUES (1, 1)",
                ],
            );
            let (first, second) = if trigger_first {
                (trigger, change)
            } else {
                (change, trigger)
            };
            run(&mut one, &["BEGIN", first]);
            run(&mut two, &["BEGIN", second, "COMMIT"]);
            assert!(one.query("COMMIT").is_err(), "{first}; {second}");
            // what was committed works
            if trigger_first {
                assert_eq!(count(&mut two, "SELECT count(*) FROM pintaildb_triggers()"), "0");
            } else {
                run(&mut two, &["UPDATE t SET j = 2"]);
                assert_eq!(count(&mut two, "SELECT count(*) FROM audit"), "1");
            }
        }
    }
    // a change of the trigger's table that leaves its columns alone is none of its business
    let (mut one, mut two) = connections();
    run(
        &mut one,
        &[
            "CREATE TABLE t (i INTEGER, j INTEGER)",
            "CREATE TABLE audit (x INTEGER)",
            "BEGIN",
            "ALTER TABLE t RENAME COLUMN j TO k",
            "CREATE TRIGGER tr AFTER UPDATE OF k ON t INSERT INTO audit VALUES (1)",
        ],
    );
    run(&mut two, &["CREATE TABLE other (i INTEGER)"]);
    run(
        &mut one,
        &["COMMIT", "INSERT INTO t VALUES (1, 1)", "UPDATE t SET k = 2"],
    );
    assert_eq!(count(&mut one, "SELECT count(*) FROM audit"), "1");
}
