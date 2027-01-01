//! Every query finds the rows that a MERGE added, also where it changed no row that was there: filters, `min` and `max`,
//! and the UPDATEs and DELETEs after it, in memory and in a file.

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

fn memory() -> Connection {
    Database::open_in_memory().unwrap().connect().unwrap()
}

/// With `path`, a file whose row groups have 2048 rows is the database in use.
fn open(path: Option<&str>) -> Connection {
    let mut connection = memory();
    if let Some(path) = path {
        rows(&mut connection, &format!("ATTACH '{path}' AS f (ROW_GROUP_SIZE 2048)"));
        rows(&mut connection, "USE f");
    }
    connection
}

#[test]
fn a_row_alone_is_found() {
    for key in ["", "PRIMARY KEY"] {
        for filtered_before in [false, true] {
            let mut connection = memory();
            rows(&mut connection, &format!("CREATE TABLE t (k BIGINT {key})"));
            rows(&mut connection, "INSERT INTO t FROM range(10)");
            if filtered_before {
                assert_eq!(rows(&mut connection, "SELECT max(k) FROM t WHERE k > 3"), ["9"]);
            }
            let merge = "MERGE INTO t USING (SELECT 50 AS i) ON k = i WHEN NOT MATCHED THEN INSERT VALUES (i)";
            assert_eq!(rows(&mut connection, merge), ["1"]);
            assert_eq!(
                rows(&mut connection, "SELECT min(k), max(k), count(*) FROM t"),
                ["0|50|11"]
            );
            assert_eq!(rows(&mut connection, "SELECT k FROM t WHERE k = 50"), ["50"]);
            assert_eq!(rows(&mut connection, "SELECT k FROM t WHERE k > 9"), ["50"]);
            assert_eq!(rows(&mut connection, "UPDATE t SET k = 60 WHERE k > 9"), ["1"]);
            assert_eq!(rows(&mut connection, "DELETE FROM t WHERE k = 60"), ["1"]);
            assert_eq!(rows(&mut connection, "SELECT max(k), count(*) FROM t"), ["9|10"]);
        }
    }
}

/// What the MERGE does besides adding rows, and the statements that do the same.
const BESIDES: &[(&str, &str)] = &[
    ("", ""),
    ("WHEN MATCHED THEN DO NOTHING", ""),
    ("WHEN MATCHED THEN DELETE", "DELETE FROM apart WHERE k < 3"),
    (
        "WHEN MATCHED THEN UPDATE SET v = s.v",
        "UPDATE apart SET v = k + 1000000 WHERE k < 3",
    ),
];

/// The table that a MERGE wrote has the same rows for each of these as the one that plain statements wrote.
fn compare(connection: &mut Connection, what: &str) {
    for query in [
        "SELECT * FROM {} ORDER BY k",
        "SELECT min(k), max(k), min(v), max(v), min(s), max(s), count(*) FROM {}",
        "SELECT count(*), sum(k) FROM {} WHERE k >= 100000",
        "SELECT count(*), sum(k) FROM {} WHERE k BETWEEN 100001 AND 100002",
        "SELECT count(*) FROM {} WHERE k < 0",
        "SELECT * FROM {} WHERE k = 100001",
        "SELECT count(*) FROM {} WHERE v = 1100001",
        "SELECT count(*) FROM {} WHERE v IS NULL",
        "SELECT count(*) FROM {} WHERE s = 'new 100001'",
        "SELECT max(k) FROM {} WHERE k + 1 > 100000",
    ] {
        let of = |connection: &mut Connection, table| rows(connection, &query.replace("{}", table));
        let (merged, apart) = (of(connection, "merged"), of(connection, "apart"));
        assert!(merged == apart, "{what}: {query}");
    }
}

/// `old` rows, then a MERGE that adds `new` rows with larger keys and one with a smaller key.
fn check(path: Option<&str>, (old, new): (i64, i64), key: bool, transaction: bool, besides: (&str, &str)) {
    let what = format!("{old} rows and {new} new, key {key}, transaction {transaction}, {path:?}, {besides:?}");
    let filtered_before = (old + new) % 2 == 0;
    let mut connection = open(path);
    let primary_key = if key { "PRIMARY KEY" } else { "" };
    for table in ["merged", "apart"] {
        rows(
            &mut connection,
            &format!("CREATE TABLE {table} (k BIGINT {primary_key}, v BIGINT, s VARCHAR)"),
        );
        rows(
            &mut connection,
            &format!("INSERT INTO {table} SELECT i, i, 'text ' || i FROM range({old}) r(i)"),
        );
    }
    if path.is_some() {
        // and read from the file again
        rows(&mut connection, "CHECKPOINT");
        drop(connection);
        connection = open(path);
    }
    if filtered_before {
        compare(&mut connection, &what);
    }
    if transaction {
        rows(&mut connection, "BEGIN");
    }
    let (matched, apart) = besides;
    let source = format!(
        "SELECT i AS k, CASE WHEN i % 5 = 0 THEN NULL ELSE i + 1000000 END AS v, 'new ' || i AS s \
         FROM range(100000, {}) r(i) UNION ALL SELECT -1, 5, 'a' ",
        100_000 + new
    );
    rows(
        &mut connection,
        &format!(
            "MERGE INTO merged USING ({source} UNION ALL SELECT i, i + 1000000, 'x' FROM range(3) r(i)) s \
             ON merged.k = s.k {matched} WHEN NOT MATCHED THEN INSERT VALUES (s.k, s.v, s.s)"
        ),
    );
    if !apart.is_empty() {
        rows(&mut connection, apart);
    }
    rows(&mut connection, &format!("INSERT INTO apart {source}"));
    compare(&mut connection, &what);
    if transaction {
        rows(&mut connection, "COMMIT");
        compare(&mut connection, &format!("{what}, committed"));
    }
    for change in [
        "UPDATE {} SET v = 7, s = 'changed' WHERE k BETWEEN 100001 AND 100002",
        "DELETE FROM {} WHERE k = 100000",
        "DELETE FROM {} WHERE k < 0",
    ] {
        let of = |connection: &mut Connection, table| rows(connection, &change.replace("{}", table));
        let (merged, apart) = (of(&mut connection, "merged"), of(&mut connection, "apart"));
        assert_eq!(merged, apart, "{what}: {change}");
        assert_ne!(merged, ["0"], "{what}: {change}");
        compare(&mut connection, &format!("{what}, after {change}"));
    }
    if path.is_some() {
        drop(connection);
        compare(&mut open(path), &format!("{what}, opened again"));
    }
}

/// Row groups and vectors that are full, and ones that are not.
const SIZES: &[(i64, i64)] = &[(10, 3), (2048, 3), (2049, 3), (4096, 2500), (4500, 3), (4500, 2048)];

fn check_all(name: &str, key: bool) {
    let directory = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));
    for &sizes in SIZES {
        for (index, &besides) in BESIDES.iter().enumerate() {
            for transaction in [false, true] {
                check(None, sizes, key, transaction, besides);
                let (old, new) = sizes;
                let path = directory.join(format!("merge_new_{name}_{old}_{new}_{index}_{transaction}.db"));
                let _ = std::fs::remove_file(&path);
                let _ = std::fs::remove_file(path.with_extension("db.wal"));
                check(path.to_str(), sizes, key, transaction, besides);
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

#[test]
fn new_rows_are_found_without_a_key() {
    check_all("plain", false);
}

#[test]
fn new_rows_are_found_with_a_key() {
    check_all("key", true);
}

/// Another connection finds them too, and the MERGE after it updates them instead of adding them again.
#[test]
fn others_and_the_next_merge_find_them() {
    let database = Database::open_in_memory().unwrap();
    let (mut writer, mut reader) = (database.connect().unwrap(), database.connect().unwrap());
    rows(
        &mut writer,
        "CREATE TABLE t AS SELECT i AS k, 0 AS v FROM range(3000) r(i)",
    );
    assert_eq!(rows(&mut reader, "SELECT count(*) FROM t WHERE k >= 3000"), ["0"]);
    let merge = "MERGE INTO t USING (SELECT i FROM range(5000, 5010) r(i)) ON k = i \
                 WHEN MATCHED THEN UPDATE SET v = v + 1 WHEN NOT MATCHED THEN INSERT VALUES (i, 0)";
    for round in 0..3 {
        rows(&mut writer, merge);
        for connection in [&mut reader, &mut writer] {
            assert_eq!(
                rows(connection, "SELECT count(*), min(v), max(v) FROM t WHERE k >= 3000"),
                [format!("10|{round}|{round}")]
            );
        }
    }
}

/// Where a condition limits the keys that are looked at, the rows of the MERGE before have to be among them: it would add
/// them again.
#[test]
fn the_same_merge_again_adds_nothing() {
    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("merge_new_again.db");
    for (source, condition) in [
        ("SELECT i FROM range(50, 53) r(i)", "k = i AND k >= 20"),
        ("SELECT i FROM range(50, 53) r(i) WHERE i >= 50", "k = i"),
        ("SELECT 50 AS i", "k = 50"),
        ("SELECT i FROM range(50, 53) r(i)", "k = i"),
    ] {
        for path in [None, path.to_str()] {
            if let Some(path) = path {
                let _ = std::fs::remove_file(path);
                let _ = std::fs::remove_file(format!("{path}.wal"));
            }
            let mut connection = open(path);
            rows(&mut connection, "CREATE TABLE t AS SELECT i AS k FROM range(10) r(i)");
            let merge = format!("MERGE INTO t USING ({source}) ON {condition} WHEN NOT MATCHED THEN INSERT VALUES (i)");
            assert_ne!(rows(&mut connection, &merge), ["0"], "{merge}");
            assert_eq!(rows(&mut connection, &merge), ["0"], "{merge}");
            if path.is_some() {
                drop(connection);
                connection = open(path);
            }
            let twice = "SELECT k FROM t GROUP BY k HAVING count(*) > 1";
            assert!(rows(&mut connection, twice).is_empty(), "{merge}");
        }
    }
}
