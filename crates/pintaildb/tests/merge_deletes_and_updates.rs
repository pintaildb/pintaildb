//! A MERGE that deletes rows and updates others leaves what a DELETE, an UPDATE and an INSERT of the same rows leave:
//! a filter finds the new values, a checkpoint writes them, and they are there when the file is opened again, whether a
//! checkpoint or only the log has them.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap_or("NULL".into()))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

fn open(path: &str) -> Connection {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    rows(&mut connection, &format!("ATTACH '{path}' AS f (ROW_GROUP_SIZE 2048)"));
    rows(&mut connection, "USE f");
    connection
}

const ROWS: i64 = 4500;

/// What the rows deleted, updated and inserted are, as conditions on `k`.
const CASES: &[(&str, &str, &str)] = &[
    ("deleted before", "k = 0", "k = 3"),
    ("deleted after", "k = 5", "k = 3"),
    ("the last row updated", "k < 100", "k = 4499"),
    ("the last row deleted", "k = 4499", "k = 0"),
    ("across vectors and row groups", "k % 7 = 0", "k % 5 = 0"),
    ("only updates", "false", "k % 1000 = 1"),
    ("only deletes", "k % 1000 = 1", "false"),
    ("all rows", "k % 2 = 0", "k % 2 = 1"),
];

fn create(connection: &mut Connection, key: bool) {
    let key = if key { "PRIMARY KEY" } else { "" };
    for table in ["merged", "apart"] {
        rows(
            connection,
            &format!("CREATE TABLE {table} (k BIGINT {key}, v BIGINT, s VARCHAR)"),
        );
        rows(
            connection,
            &format!("INSERT INTO {table} SELECT i, i, 'text ' || i FROM range({ROWS}) r(i)"),
        );
    }
}

fn compare(connection: &mut Connection, what: &str) {
    for query in [
        "SELECT * FROM {} ORDER BY k",
        "SELECT count(*), sum(k) FROM {} WHERE v >= 1000000",
        "SELECT count(*), sum(k) FROM {} WHERE s LIKE 'new%'",
        "SELECT count(*) FROM {} WHERE v = 1004499",
        "SELECT min(v), max(v), min(s), max(s), count(*) FROM {}",
    ] {
        let of = |connection: &mut Connection, table| rows(connection, &query.replace("{}", table));
        let (merged, apart) = (of(connection, "merged"), of(connection, "apart"));
        assert!(merged == apart, "{what}: {query}");
    }
    let ids = rows(connection, "SELECT count(*) - count(DISTINCT rowid) FROM merged");
    assert_eq!(ids, ["0"], "{what}: ids that two rows have");
}

fn check(path: &str, case: &(&str, &str, &str), stored: bool, key: bool, transaction: bool, checkpoint: bool) {
    let (name, delete, update) = case;
    let what = format!("{name}, stored {stored}, key {key}, transaction {transaction}, checkpoint {checkpoint}");
    let _ = std::fs::remove_file(path);
    let mut connection = open(path);
    let connection = &mut connection;
    rows(connection, "PRAGMA disable_checkpoint_on_shutdown");
    create(connection, key);
    if stored {
        rows(connection, "CHECKPOINT");
    }
    // what is known of the columns is there already
    compare(connection, &what);
    if transaction {
        rows(connection, "BEGIN");
    }
    rows(
        connection,
        &format!(
            "MERGE INTO merged USING (SELECT i AS k FROM range({}) r(i)) u ON merged.k = u.k \
             WHEN MATCHED AND ({}) THEN DELETE \
             WHEN MATCHED AND ({}) THEN UPDATE SET v = v + 1000000, s = 'new ' || v \
             WHEN NOT MATCHED THEN INSERT VALUES (u.k, u.k, 'added')",
            ROWS + 3,
            delete.replace('k', "merged.k"),
            update.replace('k', "merged.k"),
        ),
    );
    rows(connection, &format!("DELETE FROM apart WHERE {delete}"));
    rows(
        connection,
        &format!("UPDATE apart SET v = v + 1000000, s = 'new ' || v WHERE {update}"),
    );
    rows(
        connection,
        &format!("INSERT INTO apart SELECT i, i, 'added' FROM range({ROWS}, {ROWS} + 3) r(i)"),
    );
    if transaction {
        compare(connection, &format!("{what}, inside"));
        rows(connection, "COMMIT");
    }
    compare(connection, &what);
    if checkpoint {
        rows(connection, "CHECKPOINT");
        compare(connection, &format!("{what}, after it"));
    }
    // and rows are still found by their ids
    for table in ["merged", "apart"] {
        rows(connection, &format!("UPDATE {table} SET v = -k WHERE k % 100 = 11"));
        rows(connection, &format!("DELETE FROM {table} WHERE k % 100 = 12"));
    }
    compare(connection, &format!("{what}, changed again"));
    rows(connection, "USE memory");
    rows(connection, "DETACH f");
    compare(&mut open(path), &format!("{what}, opened again"));
}

#[test]
fn what_a_merge_updates_beside_deletes_is_kept() {
    let path = std::env::temp_dir().join(format!("pintaildb_merge_both_{}.db", std::process::id()));
    let path = path.to_str().unwrap();
    for case in CASES {
        // stored, with a key, in a transaction, with a checkpoint after it
        for (stored, key, transaction, checkpoint) in [
            (true, false, false, true),
            (true, false, false, false),
            (false, false, false, false),
            (true, false, true, false),
            (true, true, false, true),
        ] {
            check(path, case, stored, key, transaction, checkpoint);
        }
    }
    let _ = std::fs::remove_file(path);
}

/// Rows that come after a MERGE that only deletes, and what is done to them, are there when the file is opened again.
#[test]
fn rows_added_after_a_merge_that_deletes_are_kept() {
    let path = std::env::temp_dir().join(format!("pintaildb_merge_deletes_{}.db", std::process::id()));
    let path = path.to_str().unwrap();
    let merges = [
        "USING (SELECT i AS k FROM range(4500) r(i) WHERE i % 5 = 0) u ON t.k = u.k WHEN MATCHED THEN DELETE",
        "USING (VALUES (4499)) u(k) ON t.k = u.k WHEN MATCHED THEN DELETE",
        "USING (SELECT i AS k FROM range(4000) r(i)) u ON t.k = u.k WHEN NOT MATCHED BY SOURCE THEN DELETE",
        // fewer rows inserted than deleted
        "USING (SELECT i AS k FROM range(4000, 4510) r(i)) u ON t.k = u.k WHEN MATCHED THEN DELETE \
         WHEN NOT MATCHED THEN INSERT VALUES (u.k, u.k)",
    ];
    let insert = "INSERT INTO t SELECT i, i FROM range(20000, 21000) r(i)";
    let later: [&[&str]; 4] = [
        &[],
        &[insert],
        &["UPDATE t SET v = -1 WHERE k % 5 = 3"],
        &[
            insert,
            "UPDATE t SET v = -1 WHERE k >= 20500",
            "DELETE FROM t WHERE k BETWEEN 20100 AND 20199",
        ],
    ];
    let all = "SELECT * FROM t ORDER BY k";
    for merge in merges {
        for changes in later {
            for (check, checkpoint) in [("", false), ("CHECK (k >= 0)", false), ("", true)] {
                let what = format!("{merge}, then {changes:?}, {check}, checkpoint {checkpoint}");
                let _ = std::fs::remove_file(path);
                let mut connection = open(path);
                let connection = &mut connection;
                rows(connection, "PRAGMA disable_checkpoint_on_shutdown");
                rows(connection, &format!("CREATE TABLE t (k BIGINT {check}, v BIGINT)"));
                rows(
                    connection,
                    &format!("INSERT INTO t SELECT i, i FROM range({ROWS}) r(i)"),
                );
                rows(connection, "CHECKPOINT");
                rows(connection, &format!("MERGE INTO t {merge}"));
                if checkpoint {
                    rows(connection, "CHECKPOINT");
                }
                changes.iter().for_each(|sql| drop(rows(connection, sql)));
                let expected = rows(connection, all);
                rows(connection, "USE memory");
                rows(connection, "DETACH f");
                assert!(rows(&mut open(path), all) == expected, "{what}");
            }
        }
    }
    let _ = std::fs::remove_file(path);
}
