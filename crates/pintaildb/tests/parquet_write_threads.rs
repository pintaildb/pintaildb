//! A Parquet file written by several threads has the bytes one thread writes, and reads as the rows it was made of.

use std::collections::BTreeMap;
use std::path::Path;

use pintaildb::{Connection, Database};

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn number(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.value(0, 0).try_to_string().unwrap()
}

/// The files at `path`, or below it, by their path from there.
fn files(path: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut waiting = vec![path.to_path_buf()];
    while let Some(next) = waiting.pop() {
        if next.is_dir() {
            waiting.extend(std::fs::read_dir(&next).unwrap().map(|entry| entry.unwrap().path()));
        } else {
            let name = next.strip_prefix(path).unwrap().display().to_string();
            found.insert(name, std::fs::read(&next).unwrap());
        }
    }
    found
}

const ROWS: usize = 130_000;

/// Numbers, texts with few and with many values, NULLs and nested values.
fn source(connection: &mut Connection) {
    run(
        connection,
        &format!(
            "CREATE TABLE t AS SELECT i, i % 7 AS few, hash(i) AS many, \
             CASE WHEN i % 5 = 0 THEN NULL ELSE 'text ' || (i % 1000) END AS s, \
             'a longer text, ' || hash(i) AS unique_text, (i / 3)::DOUBLE AS d, i % 3 = 0 AS b, \
             CASE WHEN i % 11 = 0 THEN NULL ELSE (i % 100)::DECIMAL(30, 2) END AS big, \
             CASE WHEN i % 13 = 0 THEN NULL ELSE {{'x': i, 'y': [i, NULL, i % 4]}} END AS nested, \
             DATE '2020-01-01' + (i % 900)::INTEGER AS day, 'p' || (i % 4) AS part \
             FROM range({ROWS}) r(i)"
        ),
    );
}

/// Writes `query` with `options` on 1 and on several threads, and reads it back.
fn check(name: &str, query: &str, options: &str) {
    let directory = std::env::temp_dir().join(format!("pintail-parquet-threads-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    source(&mut connection);
    run(&mut connection, "SET partitioned_write_flush_threshold = 12000");
    let mut expected = None;
    for threads in [1, 3, 8] {
        run(&mut connection, &format!("SET threads = {threads}"));
        let path = directory.join(format!("out{threads}"));
        run(
            &mut connection,
            &format!("COPY ({query}) TO '{}' (FORMAT parquet{options})", path.display()),
        );
        let written = files(&path);
        assert!(!written.is_empty());
        let read = if path.is_dir() {
            format!("read_parquet('{}/**/*.parquet')", path.display())
        } else {
            format!("read_parquet('{}')", path.display())
        };
        // (the columns by name: a partition's is read last)
        let columns = "i, few, many, s, unique_text, d, b, big, nested, day, part";
        let query = format!("({query})");
        for (from, without) in [(&read, &query), (&query, &read)] {
            let sql = format!(
                "SELECT count(*) FROM (SELECT {columns} FROM {from} EXCEPT ALL SELECT {columns} FROM {without})"
            );
            assert_eq!(number(&mut connection, &sql), "0", "{options}, {threads} threads");
        }
        match &expected {
            None => expected = Some(written),
            Some(expected) => {
                assert!(
                    expected.keys().eq(written.keys()),
                    "{options}, {threads} threads: other files"
                );
                for (name, bytes) in expected {
                    assert!(*bytes == written[name], "{options}, {threads} threads: {name} differs");
                }
            }
        }
    }
    std::fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn one_file() {
    check("1", "FROM t", "");
    check("2", "FROM t", ", ROW_GROUP_SIZE 10000, CODEC zstd, PARQUET_VERSION v2");
}

/// Morsels of a few rows each, and of none.
#[test]
fn filtered_rows() {
    check(
        "filtered",
        "FROM t WHERE many % 50 = 0 OR i BETWEEN 50000 AND 60000",
        ", ROW_GROUP_SIZE 3000",
    );
}

#[test]
fn row_groups_by_bytes() {
    check("3", "FROM t", ", ROW_GROUP_SIZE_BYTES 3000000");
}

#[test]
fn several_files() {
    check("4", "FROM t", ", ROW_GROUP_SIZE 20000, ROW_GROUPS_PER_FILE 3");
}

/// Row groups that don't end where a vector does, of partitions flushed before all the rows came.
#[test]
fn partitions() {
    check("partitions", "FROM t", ", PARTITION_BY (part), ROW_GROUP_SIZE 5000");
}
