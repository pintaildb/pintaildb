//! The buffers of the CSV and Parquet readers count against the memory limit, as C++'s do: a CSV scan holds its
//! buffers (tag `CSV_READER`), a Parquet scan a page of each column it reads (tag `ALLOCATOR`). Without room for them
//! the scan fails with C++'s out-of-memory error; with room it reads what it reads without a limit, on one thread and
//! on several, and gives the memory back when it is done.

use pintaildb::{Connection, Database};

fn one(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.column_count())
        .map(|column| result.value(column, 0).try_to_string().unwrap())
        .collect()
}

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn error(connection: &mut Connection, sql: &str) -> String {
    match connection.query(sql) {
        Ok(_) => panic!("{sql}: no error"),
        Err(error) => error.to_string(),
    }
}

/// The scan of `query` fails with `expected` at `small`, and at `large` reads what it does without a limit, with
/// nothing of `tag` held once it is done.
fn check(c: &mut Connection, query: &str, small: &str, large: &str, expected: &str, tag: &str) {
    for threads in [1, 4] {
        run(c, &format!("SET threads = {threads}"));
        run(c, "RESET memory_limit");
        let unlimited = one(c, query);
        run(c, &format!("SET memory_limit = '{small}'"));
        let message = error(c, query);
        assert!(
            message.starts_with("Out of Memory Error: ") && message.contains(expected),
            "{query} on {threads} threads: {message}"
        );
        run(c, &format!("SET memory_limit = '{large}'"));
        assert_eq!(one(c, query), unlimited, "{query} on {threads} threads");
        let held = one(
            c,
            &format!("SELECT memory_usage_bytes FROM pintaildb_memory() WHERE tag = '{tag}'"),
        );
        assert_eq!(held, ["0"], "{query} on {threads} threads");
    }
    run(c, "RESET memory_limit");
}

#[test]
fn reader_buffers_count_against_the_memory_limit() {
    let directory = std::env::temp_dir().join(format!("pintail-reader-memory-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    let csv = directory.join("rows.csv");
    let parquet = directory.join("rows.parquet");
    run(
        &mut c,
        "CREATE TABLE t AS SELECT i AS k, i * 0.5 AS v, 'a comment that is not short, number ' || i AS s \
         FROM range(400000) r(i)",
    );
    run(&mut c, &format!("COPY t TO '{}' (HEADER)", csv.display()));
    run(
        &mut c,
        &format!(
            "COPY t TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 400000)",
            parquet.display()
        ),
    );
    // a scan reads the file a buffer of 4 MB at a time, and holds two at once, as C++ does
    check(
        &mut c,
        &format!(
            "SELECT count(*), sum(v), max(s) FROM read_csv('{}', buffer_size = 4000000, max_line_size = 1000000)",
            csv.display()
        ),
        "6MB",
        "50MB",
        "could not allocate block of size 3.8 MiB",
        "CSV_READER",
    );
    check(
        &mut c,
        &format!("SELECT count(*), sum(v), max(s) FROM '{}'", parquet.display()),
        "4MB",
        "100MB",
        "failed to allocate data of size",
        "ALLOCATOR",
    );
    std::fs::remove_dir_all(&directory).unwrap();
}

/// A CSV file is read a buffer at a time, as C++ reads it, also with buffers smaller than what the sniffer samples
/// and with lines nearly as long as a buffer: within a limit far below the file's size, the scan reads what it reads
/// without a limit.
#[test]
fn small_csv_buffers_stream_within_the_memory_limit() {
    let directory = std::env::temp_dir().join(format!("pintail-csv-streaming-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    let csv = directory.join("rows.csv");
    // 24 MB
    run(
        &mut c,
        &format!(
            "COPY (SELECT i AS k, i * 0.5 AS v, 'a comment that is not short, number ' || i AS s \
             FROM range(400000) r(i)) TO '{}' (HEADER)",
            csv.display()
        ),
    );
    for (options, limit) in [
        // the sniffer's 20,480 rows don't fit in a buffer
        ("buffer_size = 1000000", "5MB"),
        // twice the longest line is more than a buffer
        ("buffer_size = 4000000, max_line_size = 3000000", "12MB"),
    ] {
        let query = format!(
            "SELECT count(*), sum(v), max(s) FROM read_csv('{}', {options})",
            csv.display()
        );
        for threads in [1, 4] {
            run(&mut c, &format!("SET threads = {threads}"));
            run(&mut c, "RESET memory_limit");
            let unlimited = one(&mut c, &query);
            assert_eq!(unlimited[0], "400000", "{options}");
            run(&mut c, &format!("SET memory_limit = '{limit}'"));
            assert_eq!(one(&mut c, &query), unlimited, "{options} on {threads} threads");
        }
    }
    run(&mut c, "RESET memory_limit");
    std::fs::remove_dir_all(&directory).unwrap();
}
