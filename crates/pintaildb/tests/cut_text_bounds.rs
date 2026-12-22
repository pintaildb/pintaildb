//! The statistics of a table in its file keep 12 bytes of the bounds of texts, or 8 in the files of storage versions
//! before 2.0, which don't say either whether a bound was cut. A query that is answered from them, or
//! that leaves out row groups by them, must not take a cut bound as a text of the table: each query gives here what
//! it gives without the optimizer, on texts that share their first 12 bytes.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| {
                    let value = result.value(column, row);
                    if value.is_null() {
                        "NULL".to_string()
                    } else {
                        value.try_to_string().unwrap()
                    }
                })
                .collect()
        })
        .collect()
}

/// Texts as an expression of the row `i`, and constants about their first 12 bytes.
const COLUMNS: [(&str, &str, &[&str]); 9] = [
    // bounds of fewer bytes than are kept, and of one more than the 8 of older files
    (
        "day",
        "['Friday', 'Monday', 'Saturday', 'Wednesday'][1 + i % 4]",
        &["Friday", "Saturday", "Wednesda", "Wednesday"],
    ),
    (
        "brief",
        "CASE WHEN i % 5 = 0 THEN '' ELSE 'ab' || (i % 5) END",
        &["", "ab1", "ab4"],
    ),
    (
        "shared",
        "'Clerk#000000' || lpad((i % 1000)::VARCHAR, 6, '0')",
        &[
            "Clerk#000000",
            "Clerk#000001",
            "Clerk#000000000500",
            "Clerk#000000000999",
        ],
    ),
    // bounds that fit are exact
    (
        "fitting",
        "'Clerk#' || lpad((i % 1000)::VARCHAR, 6, '0')",
        &["Clerk#000000", "Clerk#000999", "Clerk#001000"],
    ),
    // one text longer than the others, which are its first 12 bytes
    (
        "one_long",
        "CASE WHEN i = 5 THEN 'abcdefghijklmnop' ELSE 'abcdefghijkl' END",
        &["abcdefghijkl", "abcdefghijkm", "abcdefghijklmnop"],
    ),
    (
        "same",
        "'the same long text in each row'",
        &["the same lon", "the same loo", "the same long text in each row"],
    ),
    // a character that the cut splits
    (
        "unicode",
        "'abcdefghijk😀' || (i % 10)",
        &["abcdefghijk", "abcdefghijl", "abcdefghijk😀5"],
    ),
    (
        "maybe",
        "CASE WHEN i % 3 = 0 THEN NULL ELSE 'a longer text ' || (i // 100) END",
        &["a longer tex", "a longer tey", "a longer text 5"],
    ),
    (
        "mixed",
        "CASE WHEN i % 2 = 0 THEN 'short' ELSE 'shorter but longer ' || (i // 50) END",
        &["short", "shorter but ", "shorter but longer 7"],
    ),
];

fn queries(table: &str) -> Vec<String> {
    let mut queries = Vec::new();
    for (c, _, constants) in COLUMNS {
        for sql in [
            format!("SELECT min({c}), max({c}) FROM {table}"),
            format!("SELECT count(*), max({c}) FROM {table} WHERE i >= 0"),
            format!("SELECT min(x), max(x) FROM (SELECT {c} AS x FROM {table} WHERE {c} IS NOT NULL)"),
            format!("SELECT i // 2000 AS part, min({c}), max({c}) FROM {table} GROUP BY part ORDER BY part"),
            format!("SELECT {c} FROM {table} ORDER BY {c} LIMIT 3"),
            format!("SELECT {c}, i FROM {table} ORDER BY {c} DESC NULLS LAST, i LIMIT 3"),
            format!("SELECT count(*) FROM {table} WHERE {c} = (SELECT max({c}) FROM {table})"),
            format!("SELECT max(struct_pack(a := {c})), min([{c}]), max(encode({c})) FROM {table}"),
        ] {
            queries.push(sql);
        }
        for constant in constants {
            for op in ["=", "<>", "<", "<=", ">", ">=", "IS DISTINCT FROM"] {
                queries.push(format!(
                    "SELECT count(*), min({c}), max({c}) FROM {table} WHERE {c} {op} '{constant}'"
                ));
            }
            queries.push(format!("SELECT count(*) FROM {table} WHERE {c} LIKE '{constant}%'"));
            queries.push(format!(
                "SELECT count(*) FROM {table} WHERE {c} IN ('{constant}', 'zz')"
            ));
        }
    }
    queries
}

#[test]
fn cut_bounds_of_texts_are_not_taken_as_texts() {
    check("v2.0.0");
}

#[test]
fn cut_bounds_of_older_files_are_not_taken_as_texts() {
    check("v1.0.0");
    check("v1.5.0");
}

fn check(version: &str) {
    let directory = std::env::temp_dir().join(format!("pintail-cut-text-bounds-{version}-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("texts.db");
    let _ = std::fs::remove_file(&path);
    let columns: Vec<String> = COLUMNS
        .iter()
        .map(|(name, text, _)| format!("{text} AS {name}"))
        .collect();
    let columns = columns.join(", ");
    let attach = format!(
        "ATTACH '{}' AS file (ROW_GROUP_SIZE 2048, STORAGE_VERSION '{version}')",
        path.display()
    );
    let changes: [&[&str]; 4] = [
        &[
            "CREATE TABLE file.small AS SELECT i, {columns} FROM range(10) r(i)",
            "CREATE TABLE file.many AS SELECT i, {columns} FROM range(5000) r(i)",
        ],
        // texts beyond the bounds, with the same first 12 bytes
        &[
            "UPDATE {table} SET shared = 'Clerk#000000999999 new', maybe = 'a longer text zzz' WHERE i = 7",
            "UPDATE {table} SET shared = 'Clerk#000000', same = 'the same long text in each rox' WHERE i = 8",
        ],
        &["DELETE FROM {table} WHERE shared LIKE '%999' OR i = 5 OR i % 100 = 98"],
        &["INSERT INTO {table} SELECT * REPLACE (i + 1000000 AS i, shared || 'x' AS shared) FROM {table} WHERE i < 4"],
    ];
    for (step, change) in changes.iter().enumerate() {
        for checkpoint in [false, true] {
            {
                let db = Database::open_in_memory().unwrap();
                let mut connection = db.connect().unwrap();
                connection.query(&attach).unwrap();
                if checkpoint {
                    connection.query("CHECKPOINT file").unwrap();
                } else {
                    for sql in *change {
                        for table in ["file.small", "file.many"] {
                            // a CREATE names its own table
                            if sql.contains("{table}") || sql.contains(table) {
                                let sql = sql.replace("{table}", table).replace("{columns}", &columns);
                                connection.query(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
                            }
                        }
                    }
                }
            }
            // reopened: the statistics are those in the file
            let db = Database::open_in_memory().unwrap();
            let mut connection = db.connect().unwrap();
            connection.query(&attach).unwrap();
            if step == 0 {
                assert_eq!(
                    rows(&mut connection, "SELECT min(shared), max(shared) FROM file.small"),
                    [["Clerk#000000000000", "Clerk#000000000009"]]
                );
                assert_eq!(
                    rows(
                        &mut connection,
                        "SELECT count(*), (SELECT max(day) FROM file.small) FROM file.small WHERE day = 'Friday'"
                    ),
                    [["3", "Wednesday"]]
                );
            }
            let queries: Vec<String> = ["file.small", "file.many"].into_iter().flat_map(queries).collect();
            let found: Vec<_> = queries.iter().map(|sql| rows(&mut connection, sql)).collect();
            connection.query("PRAGMA disable_optimizer").unwrap();
            for (sql, found) in queries.iter().zip(found) {
                assert_eq!(
                    found,
                    rows(&mut connection, sql),
                    "{version}, step {step}, checkpoint {checkpoint}: {sql}"
                );
            }
        }
    }
    let _ = std::fs::remove_dir_all(&directory);
}

/// A table that was empty when it was made has its statistics read back from what a checkpoint wrote, in the session
/// that filled it.
#[test]
fn cut_bounds_are_not_taken_as_texts_after_a_checkpoint() {
    for version in ["v1.0.0", "v1.5.0", "v2.0.0"] {
        let name = format!("pintail-cut-text-bounds-same-{version}-{}.db", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::remove_file(&path);
        let db = Database::open_in_memory().unwrap();
        let mut connection = db.connect().unwrap();
        for sql in [
            format!("ATTACH '{}' AS file (STORAGE_VERSION '{version}')", path.display()),
            "CREATE TABLE file.days (day VARCHAR)".to_string(),
            "INSERT INTO file.days SELECT ['Friday', 'Monday', 'Wednesday'][1 + i % 3] FROM range(9) r(i)".to_string(),
            "CHECKPOINT file".to_string(),
        ] {
            connection.query(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        for (sql, expected) in [
            ("SELECT count(*) FROM file.days WHERE day = 'Friday'", "3"),
            ("SELECT count(*) FROM file.days WHERE day <= 'Friday'", "3"),
            ("SELECT count(CASE WHEN day = 'Friday' THEN 1 END) FROM file.days", "3"),
            (
                "SELECT count(*) FROM file.days JOIN (SELECT 'Friday' AS day) d USING (day)",
                "3",
            ),
            ("SELECT max(day) FROM file.days", "Wednesday"),
        ] {
            assert_eq!(rows(&mut connection, sql), [[expected]], "{version}: {sql}");
        }
        drop(connection);
        drop(db);
        let _ = std::fs::remove_file(&path);
    }
}

/// The row groups of a file that goes to a newer storage version keep their statistics, with 8 bytes of a bound, and
/// those of the table come from them: they must not be written as if they were whole texts.
#[test]
fn bounds_of_an_older_file_stay_cut_in_a_newer_one() {
    let path = std::env::temp_dir().join(format!("pintail-cut-text-bounds-raised-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    for (version, sql) in [
        (
            "v1.5.0",
            "CREATE TABLE file.days AS SELECT ['Friday', 'Monday', 'Wednesday'][1 + i % 3] AS day FROM range(6144) r(i)",
        ),
        ("v2.0.0", "INSERT INTO file.days SELECT 'Monday' FROM range(10)"),
        ("v2.0.0", "SELECT 1"),
    ] {
        let db = Database::open_in_memory().unwrap();
        let mut connection = db.connect().unwrap();
        for sql in [
            format!(
                "ATTACH '{}' AS file (ROW_GROUP_SIZE 2048, STORAGE_VERSION '{version}')",
                path.display()
            ),
            sql.to_string(),
            "CHECKPOINT file".to_string(),
        ] {
            connection.query(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        for (sql, expected) in [
            ("SELECT count(*) FROM file.days WHERE day = 'Friday'", "2048"),
            ("SELECT count(*) FROM file.days WHERE day <= 'Friday'", "2048"),
            ("SELECT max(day) FROM file.days", "Wednesday"),
            // what other programs read the bounds from
            (
                "SELECT count(*) FROM file.days WHERE contains(stats(day)::VARCHAR, 'x00') OR contains(stats(day)::VARCHAR, 'xFF')",
                "0",
            ),
        ] {
            assert_eq!(rows(&mut connection, sql), [[expected]], "{version}: {sql}");
        }
    }
    let _ = std::fs::remove_file(&path);
}

/// `damaged_text_bounds.db` was written by release 0.1.3, which raised a file of v1.5.0 to v2.0.0 and added rows to it:
/// the statistics of its table say that 'Friday\0' is the smallest text. It is read right, a checkpoint writes the
/// statistics again, once, and reading alone leaves the file as it is.
#[test]
fn wrong_bounds_of_older_releases_are_repaired_by_a_checkpoint() {
    let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/damaged_text_bounds.db");
    let path = std::env::temp_dir().join(format!("pintail-damaged-text-bounds-{}.db", std::process::id()));
    std::fs::copy(fixture, &path).unwrap();
    for (checkpoint, writes) in [(false, false), (true, true), (true, false)] {
        let before = std::fs::read(&path).unwrap();
        {
            let db = Database::open_in_memory().unwrap();
            let mut connection = db.connect().unwrap();
            connection
                .query(&format!("ATTACH '{}' AS file", path.display()))
                .unwrap();
            for _ in 0..2 {
                assert_eq!(
                    rows(
                        &mut connection,
                        "SELECT count(*), (SELECT max(day) FROM file.days), (SELECT min(day) FROM file.days)
                         FROM file.days WHERE day = 'Friday'"
                    ),
                    [["2048", "Wednesday", "Friday"]]
                );
                if checkpoint {
                    connection.query("CHECKPOINT file").unwrap();
                }
            }
        }
        assert_eq!(
            std::fs::read(&path).unwrap() != before,
            writes,
            "checkpoint {checkpoint}"
        );
    }
    let _ = std::fs::remove_file(&path);
}
