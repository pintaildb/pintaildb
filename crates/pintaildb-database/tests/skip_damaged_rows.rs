//! Tables that a CHECKPOINT of 0.1.0 to 0.1.3 damaged (`storage/damaged.rs`): `pintaildb_damaged_rows` says which rows
//! can't be read, and `ATTACH ... (READ_ONLY, SKIP_DAMAGED_ROWS)` leaves them out.
//!
//! `lost_blocks.db` was written with the safeguards of phase 872 taken out: row groups of 2048 rows, blocks of 16 KiB,
//! a table `other` of 1000 rows and a table `t` of 16000, of which the INSERT of those from 3000 on had a CHECKPOINT
//! before its entry in the log. `lost_blocks.wal` is a log for beside it, which changes `t` afterwards.

use pintaildb_database::{ClientContext, DatabaseInstance};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// What `t` had, whose column `i` is the row id.
const ROWS: &str = "(SELECT i, 'text ' || (i * 7919 % 10007) AS s, CASE WHEN i % 3 = 0 THEN NULL ELSE i % 1000 END AS n, \
                    5 AS c, i / 4.0 AS d FROM range(16000) r(i))";
const SUMS: &str = "SELECT count(*), sum(i), min(i), max(i), min(s), max(s), count(n), sum(n), sum(c), sum(d) FROM";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../pintaildb/tests/fixtures")
        .join(name)
}

/// A copy of `lost_blocks.db` for one test, `with_log` beside it or without.
fn copy_of_damaged(test: &str, with_log: bool) -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("skip_damaged_{test}.db"));
    let log = path.with_extension("db.wal");
    let _ = std::fs::remove_file(&log);
    std::fs::copy(fixture("lost_blocks.db"), &path).unwrap();
    if with_log {
        std::fs::copy(fixture("lost_blocks.wal"), &log).unwrap();
    }
    path
}

fn run(connection: &mut ClientContext, sql: &str) -> Result<Vec<String>, String> {
    let result = connection.query(sql).map_err(|error| error.to_string())?;
    let text = |column, row| {
        let value = result.value(column, row);
        if value.is_null() {
            "NULL".to_string()
        } else {
            value.try_to_string().unwrap()
        }
    };
    Ok((0..result.row_count())
        .map(|row| {
            let values: Vec<String> = (0..result.types.len()).map(|column| text(column, row)).collect();
            values.join("|")
        })
        .collect())
}

fn rows(connection: &mut ClientContext, sql: &str) -> Vec<String> {
    run(connection, sql).unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn attached(path: &Path, options: &str) -> (Arc<DatabaseInstance>, ClientContext) {
    let db = DatabaseInstance::new();
    let mut connection = ClientContext::new(db.clone());
    rows(
        &mut connection,
        &format!("ATTACH '{}' AS old ({options})", path.display()),
    );
    (db, connection)
}

/// The damaged rows of `old`, as a condition on the row ids of `t`.
fn damaged_ids(connection: &mut ClientContext) -> String {
    let sql = "SELECT string_agg('i BETWEEN ' || first_row_id || ' AND ' || last_row_id, ' OR ') \
               FROM pintaildb_damaged_rows('old')";
    rows(connection, sql).remove(0)
}

#[test]
fn without_the_option_reading_the_table_is_an_error() {
    let (_db, mut connection) = attached(&fixture("lost_blocks.db"), "READ_ONLY");
    let error = run(&mut connection, &format!("{SUMS} old.t")).unwrap_err();
    assert!(error.contains("is past the end of the file"), "{error}");
    let listed = rows(
        &mut connection,
        "SELECT database_name, schema_name, table_name, row_group_id, first_row_id, last_row_id, row_count, \
         damaged_columns, skipped, log_changes_left_out FROM pintaildb_damaged_rows()",
    );
    let expected = [
        "old|main|t|3|5048|7095|2048|[n]|false|NULL",
        "old|main|t|4|7096|9143|2048|[n]|false|NULL",
        "old|main|t|5|9144|11191|2048|[n]|false|NULL",
        "old|main|t|6|11192|13239|2048|[n]|false|NULL",
    ];
    assert_eq!(listed, expected);
    // the other columns of those rows are there
    let columns = "SELECT count(*), sum(i), min(s), max(s), sum(c), sum(d) FROM";
    assert_eq!(
        rows(&mut connection, &format!("{columns} old.t")),
        rows(&mut connection, &format!("{columns} {ROWS}"))
    );
}

#[test]
fn with_the_option_those_rows_are_left_out() {
    let path = copy_of_damaged("left_out", false);
    let before = std::fs::read(&path).unwrap();
    let (db, mut connection) = attached(&path, "READ_ONLY, SKIP_DAMAGED_ROWS");
    let ids = damaged_ids(&mut connection);
    let left = format!("(SELECT * FROM {ROWS} WHERE NOT ({ids}))");
    let expected = rows(&mut connection, &format!("{SUMS} {left}"));
    assert!(expected[0].starts_with("7808|"), "{expected:?}");
    assert_eq!(rows(&mut connection, &format!("{SUMS} old.t")), expected);
    // the rows that are left keep their ids, and each is the row it was
    for sql in [
        "SELECT count(*) FROM old.t WHERE rowid <> i".to_string(),
        format!("SELECT count(*) FROM (SELECT * FROM old.t EXCEPT ALL SELECT * FROM {left})"),
        format!("SELECT count(*) FROM (SELECT * FROM {left} EXCEPT ALL SELECT * FROM old.t)"),
        "SELECT count(*) FROM old.t WHERE i BETWEEN 5048 AND 13239".to_string(),
        "SELECT count(*) FROM old.t WHERE rowid = 6000".to_string(),
    ] {
        assert_eq!(rows(&mut connection, &sql), ["0"], "{sql}");
    }
    // each of these on its own, as the statistics of the file could answer them
    for aggregate in [
        "count(*)",
        "max(i)",
        "count(n)",
        "max(n)",
        "min(d)",
        "approx_count_distinct(c)",
    ] {
        assert_eq!(
            rows(&mut connection, &format!("SELECT {aggregate} FROM old.t")),
            rows(&mut connection, &format!("SELECT {aggregate} FROM {left}")),
            "{aggregate}"
        );
    }
    assert_eq!(rows(&mut connection, "SELECT i FROM old.t WHERE i = 13240"), ["13240"]);
    assert_eq!(rows(&mut connection, "SELECT n FROM old.v"), ["7808"]);
    assert_eq!(
        rows(&mut connection, "SELECT count(*), sum(i) FROM old.other"),
        ["1000|499500"]
    );
    let listed = "SELECT count(*), sum(row_count), bool_and(skipped) FROM pintaildb_damaged_rows('old')";
    assert_eq!(rows(&mut connection, listed), ["4|8192|true"]);
    // in a transaction, whose catalog is a copy
    rows(&mut connection, "BEGIN");
    assert_eq!(rows(&mut connection, listed), ["4|8192|true"]);
    assert_eq!(rows(&mut connection, &format!("{SUMS} old.t")), expected);
    rows(&mut connection, "COMMIT");

    // the rows go to a new file, with those columns of the others that can be read
    let new = Path::new(env!("CARGO_TARGET_TMPDIR")).join("skip_damaged_new.db");
    let _ = std::fs::remove_file(&new);
    rows(&mut connection, &format!("ATTACH '{}' AS new", new.display()));
    rows(&mut connection, "COPY FROM DATABASE old TO new");
    assert_eq!(rows(&mut connection, &format!("{SUMS} new.t")), expected);
    assert_eq!(
        rows(&mut connection, "SELECT count(*) FROM pintaildb_damaged_rows('new')"),
        ["0"]
    );
    rows(
        &mut connection,
        &format!("ATTACH '{}' AS damaged (READ_ONLY)", path.display()),
    );
    rows(
        &mut connection,
        "INSERT INTO new.t (i, s, c, d) SELECT i, s, c, d FROM damaged.t WHERE rowid BETWEEN 5048 AND 13239",
    );
    let columns = "SELECT count(*), sum(i), min(s), max(s), sum(c), sum(d) FROM";
    assert_eq!(
        rows(&mut connection, &format!("{columns} new.t")),
        rows(&mut connection, &format!("{columns} {ROWS}"))
    );
    drop((connection, db));
    assert_eq!(std::fs::read(&path).unwrap(), before, "the damaged file stays as it is");
}

#[test]
fn it_says_which_rows_are_left_out() {
    let db = DatabaseInstance::new();
    let mut connection = ClientContext::new(db);
    rows(
        &mut connection,
        "SET enable_logging = true; SET logging_level = 'warning'",
    );
    let path = fixture("lost_blocks.db");
    // as what ATTACH gives, also when it finds the database attached, and in the log
    let attach = |if_not_exists: &str| {
        format!(
            "ATTACH {if_not_exists} '{}' AS \"o'ld\" (READ_ONLY, SKIP_DAMAGED_ROWS)",
            path.display()
        )
    };
    let expected = [
        "o'ld|main|t|3|5048|7095|2048|[n]|true|0",
        "o'ld|main|t|4|7096|9143|2048|[n]|true|0",
        "o'ld|main|t|5|9144|11191|2048|[n]|true|0",
        "o'ld|main|t|6|11192|13239|2048|[n]|true|0",
    ];
    assert_eq!(rows(&mut connection, &attach("")), expected);
    assert_eq!(rows(&mut connection, &attach("IF NOT EXISTS")), expected);
    assert_eq!(rows(&mut connection, "FROM pintaildb_damaged_rows('o''ld')"), expected);
    let logged = rows(
        &mut connection,
        "SELECT message FROM pintaildb_logs WHERE log_level = 'WARNING'",
    );
    assert_eq!(
        logged,
        [
            "8192 rows of table \"main.t\" in database \"o'ld\" can't be read and are left out: those with row ids 5048 \
          to 13239. See pintaildb_damaged_rows('o''ld')."
        ]
    );
}

#[test]
fn a_log_that_changes_the_rows_left_out() {
    let path = copy_of_damaged("log", true);
    // the log has an UPDATE, for which the table is read: without the option the file can't be opened at all
    let mut plain = ClientContext::new(DatabaseInstance::new());
    let error = run(&mut plain, &format!("ATTACH '{}' AS old (READ_ONLY)", path.display())).unwrap_err();
    assert!(error.contains("is past the end of the file"), "{error}");
    let (_db, mut connection) = attached(&path, "READ_ONLY, SKIP_DAMAGED_ROWS");
    let ids = damaged_ids(&mut connection);
    let left = format!(
        "(SELECT i, s, n, CASE WHEN i = 200 THEN 6 ELSE c END AS c, d FROM {ROWS} WHERE i <> 100 AND NOT ({ids}) \
         UNION ALL SELECT 90000, 'later', 1, 5, 1.5)"
    );
    let expected = rows(&mut connection, &format!("{SUMS} {left}"));
    assert!(expected[0].starts_with("7808|"), "{expected:?}");
    assert_eq!(rows(&mut connection, &format!("{SUMS} old.t")), expected);
    assert_eq!(rows(&mut connection, "SELECT c FROM old.t WHERE i = 200"), ["6"]);
    assert_eq!(
        rows(&mut connection, "SELECT count(*), sum(i) FROM old.other"),
        ["1001|500500"]
    );
    // the log deletes the row 6000 and updates the row 7000, which are both in the first of the row groups left out
    assert_eq!(
        rows(
            &mut connection,
            "SELECT first_row_id, last_row_id, log_changes_left_out FROM pintaildb_damaged_rows('old')"
        ),
        ["5048|7095|2", "7096|9143|0", "9144|11191|0", "11192|13239|0"]
    );
}

#[test]
fn it_needs_a_file_that_is_only_read() {
    let path = copy_of_damaged("writable", false);
    let mut connection = ClientContext::new(DatabaseInstance::new());
    for options in ["SKIP_DAMAGED_ROWS", "READ_WRITE, SKIP_DAMAGED_ROWS true"] {
        let error = run(
            &mut connection,
            &format!("ATTACH '{}' AS old ({options})", path.display()),
        )
        .unwrap_err();
        assert!(
            error.contains("SKIP_DAMAGED_ROWS") && error.contains("READ_ONLY"),
            "{error}"
        );
    }
    // off again, or not given, is as it was
    let attach = |how: &str, options: &str| format!("{how} '{}' AS old ({options})", path.display());
    rows(&mut connection, &attach("ATTACH", "SKIP_DAMAGED_ROWS false, READ_ONLY"));
    assert!(run(&mut connection, "SELECT sum(n) FROM old.t").is_err());
    // an attachment that is there already is never taken for one of the other kind
    for how in ["ATTACH IF NOT EXISTS", "ATTACH OR REPLACE"] {
        let error = run(&mut connection, &attach(how, "READ_ONLY, SKIP_DAMAGED_ROWS")).unwrap_err();
        assert!(error.contains("without SKIP_DAMAGED_ROWS"), "{error}");
    }
    rows(&mut connection, "DETACH old");
    rows(&mut connection, &attach("ATTACH", "READ_ONLY, SKIP_DAMAGED_ROWS"));
    let error = run(&mut connection, &attach("ATTACH IF NOT EXISTS", "READ_ONLY")).unwrap_err();
    assert!(error.contains("with SKIP_DAMAGED_ROWS"), "{error}");
    let error = run(&mut connection, "DELETE FROM old.t").unwrap_err();
    assert!(error.contains("read-only"), "{error}");
}

#[test]
fn a_healthy_file_reads_the_same_with_it() {
    for name in [
        "modern.db",
        "deletes.db",
        "nested.db",
        "parsed_v100.db",
        "parsed_v200.db",
    ] {
        let (_plain, mut plain) = attached(&fixture(name), "READ_ONLY");
        let (_skipping, mut skipping) = attached(&fixture(name), "READ_ONLY, SKIP_DAMAGED_ROWS");
        for connection in [&mut plain, &mut skipping] {
            let damaged = rows(connection, "SELECT count(*) FROM pintaildb_damaged_rows('old')");
            assert_eq!(damaged, ["0"], "{name}");
        }
        let tables = "SELECT '\"' || schema_name || '\".\"' || table_name || '\"' FROM pintaildb_tables() \
                      WHERE database_name = 'old' ORDER BY ALL";
        let tables = rows(&mut plain, tables);
        assert!(!tables.is_empty(), "{name}");
        for table in tables {
            let sql = format!("SELECT rowid, * FROM old.{table}");
            assert_eq!(run(&mut plain, &sql), run(&mut skipping, &sql), "{name}, {table}");
        }
    }
}
