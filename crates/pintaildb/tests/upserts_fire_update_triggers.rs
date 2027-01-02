//! `ON CONFLICT DO UPDATE` and `INSERT OR REPLACE` set off the UPDATE triggers of their table, beside those of INSERT.

use pintaildb::{Connection, Database};

fn connection(setup: &[&str]) -> Connection {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in [
        "CREATE TABLE t (k INTEGER PRIMARY KEY, v INTEGER, w INTEGER)",
        "INSERT INTO t VALUES (1, 10, 0), (2, 20, 0)",
        "CREATE SEQUENCE s",
        "CREATE TABLE log (n INTEGER DEFAULT nextval('s'), what VARCHAR, k INTEGER, old INTEGER, new INTEGER)",
    ] {
        rows(&mut connection, sql);
    }
    for sql in setup {
        rows(&mut connection, sql);
    }
    connection
}

fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let value = |column, row| {
        let value = result.value(column, row);
        if value.is_null() {
            "-".to_string()
        } else {
            value.try_to_string().unwrap()
        }
    };
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| value(column, row))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

fn error(connection: &mut Connection, sql: &str) -> String {
    match connection.query(sql) {
        Ok(_) => panic!("{sql}: no error"),
        Err(error) => error.to_string(),
    }
}

fn log(connection: &mut Connection) -> Vec<String> {
    let found = rows(connection, "SELECT what, k, old, new FROM log ORDER BY n");
    rows(connection, "DELETE FROM log");
    found
}

const CHANGES: &str = "CREATE TRIGGER changes AFTER UPDATE ON t REFERENCING OLD TABLE AS o NEW TABLE AS n FOR EACH \
                       STATEMENT INSERT INTO log (what, k, old, new) SELECT 'update', n.k, o.v, n.v FROM o JOIN n \
                       USING (k) ORDER BY n.k";

fn logs(name: &str, when: &str) -> String {
    format!("CREATE TRIGGER {name} {when} ON t FOR EACH STATEMENT INSERT INTO log (what) VALUES ('{when}')")
}

#[test]
fn the_trigger_reads_the_updated_rows() {
    let mut c = connection(&[CHANGES]);
    rows(
        &mut c,
        "INSERT INTO t VALUES (1, 11, 1), (3, 30, 1) ON CONFLICT (k) DO UPDATE SET v = excluded.v",
    );
    assert_eq!(log(&mut c), ["update|1|10|11"]);
    assert_eq!(
        rows(&mut c, "SELECT * FROM t ORDER BY k"),
        ["1|11|0", "2|20|0", "3|30|1"]
    );

    rows(&mut c, "INSERT OR REPLACE INTO t VALUES (2, 21, 2), (4, 40, 2)");
    assert_eq!(log(&mut c), ["update|2|20|21"]);

    // in a transaction of its own, and by a prepared statement
    rows(&mut c, "BEGIN");
    rows(
        &mut c,
        "PREPARE p AS INSERT INTO t VALUES ($1, $2, 0) ON CONFLICT (k) DO UPDATE SET v = excluded.v",
    );
    rows(&mut c, "EXECUTE p(1, 12)");
    rows(&mut c, "EXECUTE p(1, 13)");
    assert_eq!(
        rows(&mut c, "SELECT what, k, old, new FROM log ORDER BY n"),
        ["update|1|11|12", "update|1|12|13"]
    );
    rows(&mut c, "ROLLBACK");
    assert_eq!(log(&mut c), Vec::<String>::new());
}

#[test]
fn a_row_counts_once_and_only_if_it_changed() {
    let mut c = connection(&[CHANGES]);
    // 1 twice; 2 is left out by the WHERE; 5 is added, then updated, so it is a new row
    rows(
        &mut c,
        "INSERT INTO t VALUES (1, 1, 0), (2, 0, 0), (5, 5, 0), (1, 2, 0), (5, 6, 0) ON CONFLICT (k) DO UPDATE \
         SET v = t.v + excluded.v WHERE excluded.v > 0",
    );
    assert_eq!(log(&mut c), ["update|1|10|13"]);
    assert_eq!(rows(&mut c, "SELECT k, v FROM t ORDER BY k"), ["1|13", "2|20", "5|11"]);
}

#[test]
fn more_rows_than_a_vector() {
    let mut c = connection(&[
        "INSERT INTO t SELECT i, i, 0 FROM range(3, 10001) r(i)",
        "CREATE TRIGGER sums AFTER UPDATE ON t REFERENCING OLD TABLE AS o NEW TABLE AS n FOR EACH STATEMENT \
         INSERT INTO log (what, k, old, new) SELECT 'sums', count(*), sum(o.v), sum(n.v) FROM o JOIN n USING (k)",
    ]);
    rows(
        &mut c,
        "INSERT INTO t SELECT i, 1, 0 FROM range(5001, 15001) r(i) ON CONFLICT (k) DO UPDATE SET v = t.v + excluded.v",
    );
    // the rows 5001 to 10000
    assert_eq!(log(&mut c), ["sums|5000|37502500|37507500"]);
}

#[test]
fn triggers_run_around_the_statement_in_order() {
    let when = ["AFTER INSERT", "AFTER UPDATE", "BEFORE UPDATE", "BEFORE INSERT"];
    let setup: Vec<String> = when
        .iter()
        .enumerate()
        .map(|(i, when)| logs(&format!("t{i}"), when))
        .collect();
    let mut c = connection(&setup.iter().map(String::as_str).collect::<Vec<_>>());
    let all = [
        "BEFORE INSERT|-|-|-",
        "BEFORE UPDATE|-|-|-",
        "AFTER UPDATE|-|-|-",
        "AFTER INSERT|-|-|-",
    ];
    rows(
        &mut c,
        "INSERT INTO t VALUES (1, 11, 1) ON CONFLICT (k) DO UPDATE SET v = excluded.v",
    );
    assert_eq!(log(&mut c), all);
    // also where no row conflicts, as for an UPDATE that finds no row
    rows(
        &mut c,
        "INSERT INTO t VALUES (7, 7, 7) ON CONFLICT (k) DO UPDATE SET v = excluded.v",
    );
    assert_eq!(log(&mut c), all);
    // these update nothing
    for sql in [
        "INSERT INTO t VALUES (1, 0, 0) ON CONFLICT DO NOTHING",
        "INSERT INTO t VALUES (8, 8, 8)",
    ] {
        rows(&mut c, sql);
        assert_eq!(log(&mut c), [all[0], all[3]], "{sql}");
    }
    rows(&mut c, "UPDATE t SET v = 0");
    assert_eq!(log(&mut c), all[1..3]);
}

#[test]
fn update_of_looks_at_the_columns_that_are_set() {
    let mut c = connection(&[&logs("of_v", "AFTER UPDATE OF v")]);
    let fired = ["AFTER UPDATE OF v|-|-|-"];
    for (sql, fires) in [
        (
            "INSERT INTO t VALUES (1, 1, 1) ON CONFLICT (k) DO UPDATE SET v = excluded.v",
            true,
        ),
        (
            "INSERT INTO t VALUES (1, 1, 1) ON CONFLICT (k) DO UPDATE SET w = excluded.w",
            false,
        ),
        ("INSERT OR REPLACE INTO t VALUES (1, 1, 1)", true),
        ("INSERT OR REPLACE INTO t (k, w) VALUES (1, 1)", false),
    ] {
        rows(&mut c, sql);
        assert_eq!(log(&mut c), if fires { &fired[..] } else { &[] }, "{sql}");
    }
}

#[test]
fn what_the_statement_returns_stays_the_same() {
    let upsert = "INSERT INTO t VALUES (1, 11, 1), (3, 30, 1) ON CONFLICT (k) DO UPDATE SET v = excluded.v";
    for sql in [upsert.to_string(), format!("{upsert} RETURNING k, v")] {
        let without = rows(&mut connection(&[]), &sql);
        assert_eq!(rows(&mut connection(&[CHANGES]), &sql), without, "{sql}");
    }
}

#[test]
fn generated_columns_are_in_the_rows() {
    let mut c = connection(&[
        "CREATE TABLE g (k INTEGER PRIMARY KEY, double INTEGER GENERATED ALWAYS AS (v * 2), v INTEGER)",
        "INSERT INTO g VALUES (1, 10)",
        "CREATE TRIGGER g_changes AFTER UPDATE ON g REFERENCING OLD TABLE AS o NEW TABLE AS n FOR EACH STATEMENT \
         INSERT INTO log (what, k, old, new) SELECT 'g', n.k, o.double, n.double FROM o JOIN n USING (k)",
    ]);
    rows(
        &mut c,
        "INSERT INTO g VALUES (1, 11) ON CONFLICT (k) DO UPDATE SET v = excluded.v",
    );
    assert_eq!(log(&mut c), ["g|1|20|22"]);
}

#[test]
fn a_trigger_that_fails_undoes_the_upsert() {
    let mut c = connection(&[
        "CREATE TABLE once (k INTEGER PRIMARY KEY)",
        "INSERT INTO once VALUES (1)",
        "CREATE TRIGGER fails AFTER UPDATE ON t REFERENCING NEW TABLE AS n FOR EACH STATEMENT INSERT INTO once SELECT k FROM n",
    ]);
    let message = error(
        &mut c,
        "INSERT INTO t VALUES (1, 11, 1), (3, 3, 3) ON CONFLICT (k) DO UPDATE SET v = excluded.v",
    );
    assert!(message.contains("Duplicate key"), "{message}");
    assert_eq!(rows(&mut c, "SELECT * FROM t ORDER BY k"), ["1|10|0", "2|20|0"]);
}

#[test]
fn an_upsert_in_a_trigger_sets_off_the_next_one() {
    let mut c = connection(&[
        CHANGES,
        "CREATE TABLE source (k INTEGER, v INTEGER)",
        "CREATE TRIGGER copies AFTER INSERT ON source REFERENCING NEW TABLE AS added FOR EACH STATEMENT \
         INSERT INTO t SELECT k, v, 0 FROM added ON CONFLICT (k) DO UPDATE SET v = excluded.v",
    ]);
    rows(&mut c, "INSERT INTO source VALUES (1, 15), (9, 9)");
    assert_eq!(log(&mut c), ["update|1|10|15"]);

    // a loop through the update of an upsert: t updates middle, whose trigger updates t
    rows(&mut c, "CREATE TABLE middle (k INTEGER PRIMARY KEY, v INTEGER)");
    rows(
        &mut c,
        "CREATE TRIGGER back AFTER UPDATE ON middle FOR EACH STATEMENT UPDATE t SET v = 0",
    );
    let message = error(
        &mut c,
        "CREATE TRIGGER there AFTER UPDATE ON t FOR EACH STATEMENT INSERT INTO middle VALUES (1, 1) ON CONFLICT (k) \
         DO UPDATE SET v = excluded.v",
    );
    assert!(message.contains("trigger cycle detected"), "{message}");
}

#[test]
fn new_rows_of_insert_triggers_are_still_refused() {
    let mut c = connection(&[
        "CREATE TRIGGER added AFTER INSERT ON t REFERENCING NEW TABLE AS n FOR EACH STATEMENT INSERT INTO log (k) SELECT k FROM n",
    ]);
    let message = error(
        &mut c,
        "INSERT INTO t VALUES (1, 1, 1) ON CONFLICT (k) DO UPDATE SET v = excluded.v",
    );
    assert!(
        message.contains("ON CONFLICT DO UPDATE is not yet supported with REFERENCING NEW TABLE AS triggers"),
        "{message}"
    );
}

#[test]
fn two_upserts_in_one_statement_keep_their_rows_apart() {
    let upsert = "ON CONFLICT (k) DO UPDATE SET v = excluded.v";
    // another table, with other types, whose own trigger reads its rows
    let mut c = connection(&[
        CHANGES,
        "CREATE TABLE other (name VARCHAR, k VARCHAR PRIMARY KEY, v VARCHAR)",
        "INSERT INTO other VALUES ('a', '1', 'x'), ('b', '2', 'y')",
        "CREATE TRIGGER others AFTER UPDATE ON other REFERENCING OLD TABLE AS o NEW TABLE AS n FOR EACH STATEMENT \
         INSERT INTO log (what) SELECT 'other ' || n.name || ' ' || o.v || ' ' || n.v FROM o JOIN n USING (k)",
    ]);
    let both = format!(
        "WITH x AS (INSERT INTO other VALUES ('a', '1', 'z') {upsert} RETURNING k) \
         INSERT INTO t SELECT k::INTEGER, 5, 0 FROM x {upsert}"
    );
    rows(&mut c, &both);
    assert_eq!(log(&mut c), ["other a x z|-|-|-", "update|1|10|5"]);
    // that table without a trigger
    rows(&mut c, "DROP TRIGGER others ON other");
    rows(&mut c, &both);
    assert_eq!(log(&mut c), ["update|1|5|5"]);

    // the same table twice
    rows(
        &mut c,
        &format!(
            "WITH x AS (INSERT INTO t VALUES (2, 21, 0) {upsert} RETURNING k) \
             INSERT INTO t SELECT k - 1, 6, 0 FROM x {upsert}"
        ),
    );
    assert_eq!(log(&mut c), ["update|2|20|21", "update|1|5|6"]);
}

#[test]
fn row_triggers() {
    let mut c = connection(&["CREATE TABLE r (k INTEGER PRIMARY KEY, v INTEGER)"]);
    let create = |event: &str, row: &str| {
        format!("CREATE TRIGGER each AFTER {event} ON r FOR EACH ROW INSERT INTO log (k) VALUES ({row}.k)")
    };
    // there are none for UPDATE that an upsert could set off
    let message = error(&mut c, &create("UPDATE", "new"));
    assert!(
        message.contains("UPDATE FOR EACH ROW triggers are not yet supported"),
        "{message}"
    );
    // one for DELETE has nothing to do with an upsert, and one for INSERT refuses it
    let upsert = "INSERT INTO r VALUES (1, 1) ON CONFLICT (k) DO UPDATE SET v = excluded.v";
    rows(&mut c, &create("DELETE", "old"));
    rows(&mut c, upsert);
    rows(&mut c, upsert);
    assert_eq!(log(&mut c), Vec::<String>::new());
    rows(&mut c, "DROP TRIGGER each ON r");
    rows(&mut c, &create("INSERT", "new"));
    let message = error(&mut c, upsert);
    assert!(
        message.contains("ON CONFLICT is not yet supported on tables with FOR EACH ROW triggers"),
        "{message}"
    );
}
