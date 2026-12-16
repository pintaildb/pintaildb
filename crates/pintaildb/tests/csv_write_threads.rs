//! A CSV or JSON file written by several threads has the bytes one thread writes, and reads as the rows it was made of.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use pintaildb::{Connection, Database};

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn text(connection: &mut Connection, sql: &str) -> String {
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

fn directory(name: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!("pintail-csv-threads-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

/// Writes `query` with `options` on 1 and on several threads: the files, the same each time.
fn written(connection: &mut Connection, directory: &Path, query: &str, options: &str) -> BTreeMap<String, Vec<u8>> {
    let mut expected: Option<BTreeMap<String, Vec<u8>>> = None;
    for threads in [1, 3, 8] {
        run(connection, &format!("SET threads = {threads}"));
        let path = directory.join(format!("out{threads}"));
        run(
            connection,
            &format!("COPY ({query}) TO '{}' (FORMAT {options})", path.display()),
        );
        let written = files(&path);
        match &expected {
            None => expected = Some(written),
            Some(expected) => assert!(*expected == written, "{query}, {options}: {threads} threads"),
        }
        if path.is_dir() {
            std::fs::remove_dir_all(&path).unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
        }
    }
    expected.unwrap()
}

#[test]
fn files_are_the_same_on_any_number_of_threads() {
    let directory = directory("same");
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // rows of several morsels
    run(
        &mut connection,
        "CREATE TABLE t AS SELECT i, i / 8 AS d, (i / 100)::DECIMAL(12, 2) AS p, i % 3 = 0 AS b, \
         CASE WHEN i % 5 = 0 THEN NULL WHEN i % 7 = 0 THEN 'a, \"b\"' ELSE 'text ' || i END AS s, \
         DATE '2020-01-01' + (i % 900)::INTEGER AS day, 'p' || (i % 4) AS part FROM range(260000) r(i)",
    );
    run(&mut connection, "SET partitioned_write_flush_threshold = 20000");
    for (query, options) in [
        ("FROM t", "csv"),
        ("FROM t", "csv, COMPRESSION gzip"),
        ("FROM t WHERE hash(i) % 100 = 0 OR i > 250000", "csv"),
        // a source of one thread
        ("FROM t ORDER BY hash(i)", "csv"),
        ("FROM t LIMIT 100000", "csv"),
        ("FROM t", "csv, FILE_SIZE_BYTES 1000000"),
        ("FROM t", "csv, PARTITION_BY (part)"),
        ("FROM t", "csv, PARTITION_BY (part), FILE_SIZE_BYTES 500000"),
        ("FROM t", "csv, PARTITION_BY (part), ORDER_BY (s, i)"),
        ("FROM t WHERE i % 10 = 0", "json"),
        ("FROM t WHERE i % 10 = 0", "json, ARRAY true"),
        ("FROM t WHERE i % 10 = 0", "json, ARRAY true, PARTITION_BY (part)"),
    ] {
        let files = written(&mut connection, &directory, query, options);
        assert_eq!(
            files.len() > 1,
            options.contains("PARTITION") || options.contains("FILE_SIZE"),
            "{options}"
        );
    }
    // and they hold the rows, in order
    let path = directory.join("t.csv");
    run(&mut connection, &format!("COPY t TO '{}'", path.display()));
    let read = format!(
        "read_csv('{}', types = {{'p': 'DECIMAL(12, 2)'}}, nullstr = '')",
        path.display()
    );
    for (from, without) in [("t", read.as_str()), (read.as_str(), "t")] {
        let sql = format!("SELECT count(*) FROM (FROM {from} EXCEPT ALL FROM {without})");
        assert_eq!(text(&mut connection, &sql), "0");
    }
    let lines = std::fs::read_to_string(&path).unwrap();
    for (i, line) in lines.lines().skip(1).enumerate() {
        assert_eq!(line.split(',').next(), Some(i.to_string().as_str()));
    }
    std::fs::remove_dir_all(&directory).unwrap();
}

/// Numbers are quoted where their text has what separates values, or is that of a NULL.
#[test]
fn numbers_are_quoted_where_needed() {
    let directory = directory("quotes");
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let query = "SELECT -1 AS a, 2.5::DOUBLE AS b, DATE '2020-01-02' AS c, NULL::INTEGER AS d, true AS e";
    for (options, expected) in [
        ("csv, HEADER false", "-1,2.5,2020-01-02,,true\n"),
        ("csv, HEADER false, DELIMITER '-'", "\"-1\"-2.5-\"2020-01-02\"--true\n"),
        ("csv, HEADER false, NULLSTR 'true'", "-1,2.5,2020-01-02,true,\"true\"\n"),
        ("csv, HEADER false, FORCE_QUOTE (a, d)", "\"-1\",2.5,2020-01-02,,true\n"),
    ] {
        let files = written(&mut connection, &directory, query, options);
        let text = String::from_utf8(files[""].clone()).unwrap();
        assert_eq!(text, expected, "{options}");
    }
    std::fs::remove_dir_all(&directory).unwrap();
}

/// An error in the rows, or of the file, ends the copy on any number of threads.
#[test]
fn errors_end_the_copy() {
    let directory = directory("errors");
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    run(
        &mut connection,
        "CREATE TABLE t AS SELECT i, 'x' || i AS s FROM range(500000) r(i)",
    );
    for threads in [1, 8] {
        run(&mut connection, &format!("SET threads = {threads}"));
        let path = directory.join("out.csv");
        let sql = format!(
            "COPY (SELECT i, CASE WHEN i = 400000 THEN error('bad row') ELSE s END FROM t) TO '{}'",
            path.display()
        );
        let error = connection.query(&sql).expect_err("a bad row").to_string();
        assert!(error.contains("bad row"), "{error}");
        let sql = format!("COPY t TO '{}/none/out.csv'", directory.display());
        let error = connection.query(&sql).expect_err("no such directory").to_string();
        assert!(error.contains("Cannot open file"), "{error}");
    }
    std::fs::remove_dir_all(&directory).unwrap();
}
