//! The ids of the rows of a file with deleted rows, when it is opened again: each row has the one it had, and is found,
//! changed and deleted by it.

use pintaildb::{Connection, Database};
use std::collections::BTreeMap;

const GROUP: i64 = 2048;

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap_or("NULL".into()))
                .collect()
        })
        .collect()
}

fn open(path: &str) -> Connection {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    // a checkpoint that puts row groups together gives their rows other ids
    rows(&mut connection, "SET max_vacuum_tasks = 0");
    rows(
        &mut connection,
        &format!("ATTACH '{path}' AS f (ROW_GROUP_SIZE {GROUP})"),
    );
    rows(&mut connection, "USE f");
    connection
}

/// The rows by their ids.
fn all(connection: &mut Connection) -> BTreeMap<i64, String> {
    let found = rows(connection, "SELECT rowid, k FROM t");
    let count = found.len();
    let found: BTreeMap<i64, String> = found
        .into_iter()
        .map(|row| (row[0].parse().unwrap(), row[1].clone()))
        .collect();
    assert_eq!(found.len(), count, "ids that two rows have");
    found
}

fn check(what: &str, path: &str, inserts: i64, delete: &str) {
    let _ = std::fs::remove_file(path);
    let mut connection = open(path);
    rows(&mut connection, "CREATE TABLE t (k BIGINT, note VARCHAR)");
    let total = 5 * GROUP - 100;
    for part in 0..inserts {
        let (from, to) = (total * part / inserts, total * (part + 1) / inserts);
        rows(
            &mut connection,
            &format!("INSERT INTO t SELECT i, 'note ' || i FROM range({from}, {to}) r(i)"),
        );
        rows(&mut connection, "CHECKPOINT");
    }
    rows(&mut connection, &format!("DELETE FROM t WHERE {delete}"));
    let before = all(&mut connection);
    rows(&mut connection, "CHECKPOINT");
    drop(connection);

    let mut connection = open(path);
    let mut expected = all(&mut connection);
    assert!(expected == before, "{what}: other rows or ids");
    let ids: Vec<i64> = expected.keys().copied().collect();
    let mut some: Vec<i64> = ids
        .iter()
        .copied()
        .step_by(ids.len() / 20 + 1)
        .chain(ids.last().copied())
        .collect();
    some.dedup();
    for id in &some {
        assert_eq!(
            rows(&mut connection, &format!("SELECT k FROM t WHERE rowid = {id}")),
            [[expected[id].clone()]],
            "{what}: row {id}"
        );
    }
    // an id that no row has
    let last = *ids.last().unwrap();
    if let Some(gone) = (0..last).find(|id| !expected.contains_key(id)) {
        assert!(
            rows(&mut connection, &format!("SELECT k FROM t WHERE rowid = {gone}")).is_empty(),
            "{what}"
        );
    }
    // changed and deleted by their ids, and new rows after them
    for (index, id) in some.iter().enumerate() {
        let k = &expected[id];
        if index % 2 == 0 {
            rows(
                &mut connection,
                &format!("UPDATE t SET note = 'changed ' || k WHERE rowid = {id}"),
            );
            assert_eq!(
                rows(&mut connection, &format!("SELECT note FROM t WHERE k = {k}")),
                [[format!("changed {k}")]],
                "{what}: row {id}"
            );
        } else {
            rows(&mut connection, &format!("DELETE FROM t WHERE rowid = {id}"));
            expected.remove(id);
        }
    }
    assert!(all(&mut connection) == expected, "{what}: after changes");
    rows(&mut connection, "INSERT INTO t VALUES (-1, 'new')");
    let now = all(&mut connection);
    let new = now.iter().find(|(_, k)| *k == "-1").unwrap().0;
    assert!(
        *new > last,
        "{what}: the new row has the id {new}, not one after {last}"
    );
    drop(connection);
    let mut connection = open(path);
    assert!(all(&mut connection) == now, "{what}: opened again");
    assert_eq!(
        rows(&mut connection, "SELECT count(*) FROM t WHERE note = 'changed ' || k"),
        [[some.len().div_ceil(2).to_string()]],
        "{what}"
    );
}

#[test]
fn rows_keep_their_ids_when_a_file_is_opened() {
    let directory = std::env::temp_dir().join(format!("pintail_opened_ids_{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("ids.db").display().to_string();
    for inserts in [1, 7] {
        for (what, delete) in [
            ("no row", "false"),
            ("one row", "k = 3000"),
            ("the first row of a group", "k = 2048"),
            ("the last row of a group", "k = 4095"),
            ("the first and last of each", "k % 2048 IN (0, 2047)"),
            ("a whole group", "k BETWEEN 2048 AND 4095"),
            ("the first group and part of the next", "k < 2100"),
            ("the end", "k > 8500"),
            ("all but one", "k != 5000"),
            ("every other row", "k % 2 = 0"),
            ("some of all", "hash(k) % 10 = 0"),
            ("most of all", "hash(k) % 10 != 0"),
        ] {
            check(&format!("{what}, {inserts} inserts"), &path, inserts, delete);
        }
    }
    let _ = std::fs::remove_dir_all(&directory);
}
