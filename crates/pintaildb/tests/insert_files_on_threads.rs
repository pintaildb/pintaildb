//! `INSERT` and `COPY` of files into a table of a database file on threads: the rows are those of one thread, in their
//! order, and of a statement that fails none stay.

use pintaildb::{Connection, Database};
use std::path::PathBuf;

/// Rows for five row groups and more, the point from which they are written to blocks while the statement runs.
const ROWS: usize = 700_000;

fn directory(name: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!("pintaildb-insert-on-threads-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// The only value of the result.
fn value(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.value(0, 0).try_to_string().unwrap()
}

/// The number of rows, a sum of their hashes, and one that depends on their order too.
fn count_and_order(connection: &mut Connection, table: &str) -> String {
    let sql = format!(
        "SELECT count(*)::VARCHAR || ' ' || sum(hash(t))::VARCHAR || ' ' || sum(hash(t, rowid))::VARCHAR FROM {table} t"
    );
    value(connection, &sql)
}

/// The tables rows go into: an empty one, one with rows that end within a vector, and one with a key and such rows.
const TABLES: &str = "
    CREATE TABLE empty_t (i BIGINT, s VARCHAR, few VARCHAR);
    CREATE TABLE rows_t (i BIGINT, s VARCHAR, few VARCHAR);
    INSERT INTO rows_t SELECT -1 - r, 'before', NULL FROM range(1000) t(r);
    CREATE TABLE key_t (i BIGINT PRIMARY KEY, s VARCHAR NOT NULL, few VARCHAR);
    INSERT INTO key_t SELECT -1 - r, 'before', NULL FROM range(1000) t(r);";

/// `statement`, with `{t}` for the table and `{file}` for a file written with `options`, on one thread and on eight.
fn same_rows_as_one_thread(name: &str, options: &str, statement: &str) {
    let directory = directory(name);
    let file = directory.join("source").display().to_string();
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    run(
        &mut connection,
        &format!(
            "COPY (SELECT i, 'text number ' || i AS s, CASE WHEN i % 5 <> 0 THEN 'few ' || (i % 7) END AS few \
             FROM range({ROWS}) r(i)) TO '{file}' ({options})"
        ),
    );
    let tables = ["empty_t", "rows_t", "key_t"];
    let found = [1, 8].map(|threads| {
        let path = directory.join(format!("{threads}.db"));
        let mut connection = Database::open(&path, false).unwrap().connect().unwrap();
        run(&mut connection, &format!("SET threads = {threads}"));
        run(&mut connection, TABLES);
        for table in tables {
            let sql = statement.replace("{t}", table).replace("{file}", &file);
            run(&mut connection, &sql);
        }
        drop(connection);
        let mut connection = Database::open(&path, false).unwrap().connect().unwrap();
        // the index finds the rows
        let sql = "SELECT count(*) || ' ' || min(s) FROM key_t WHERE i = 654321";
        assert_eq!(value(&mut connection, sql), "1 text number 654321");
        tables.map(|table| count_and_order(&mut connection, table))
    });
    assert_eq!(found[0], found[1]);
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn rows_of_full_row_groups() {
    let sql = "INSERT INTO {t} SELECT * FROM read_parquet('{file}')";
    same_rows_as_one_thread("large", "FORMAT parquet", sql);
}

#[test]
fn rows_of_small_row_groups() {
    let sql = "COPY {t} FROM '{file}' (FORMAT parquet)";
    same_rows_as_one_thread("small", "FORMAT parquet, ROW_GROUP_SIZE 30000", sql);
}

#[test]
fn rows_of_a_csv_file() {
    let sql = "COPY {t} FROM '{file}' (FORMAT csv, HEADER)";
    same_rows_as_one_thread("csv", "FORMAT csv, HEADER", sql);
}

#[test]
fn rows_of_a_filter() {
    let sql = "INSERT INTO {t} SELECT * FROM read_parquet('{file}') WHERE i % 11 <> 3";
    same_rows_as_one_thread("filtered", "FORMAT parquet, ROW_GROUP_SIZE 30000", sql);
}

#[test]
fn rows_in_an_order() {
    let sql = "INSERT INTO {t} SELECT * FROM read_parquet('{file}') ORDER BY few, i DESC";
    same_rows_as_one_thread("ordered", "FORMAT parquet, ROW_GROUP_SIZE 30000", sql);
}

/// A row in the middle that cannot be inserted, and interrupts: the table keeps the rows it had, and the file no blocks.
#[test]
fn a_failed_insert_leaves_the_rows_from_before_it() {
    let directory = directory("failed");
    let parquet = directory.join("source.parquet");
    let parquet = parquet.display();
    let last = 2 * ROWS - 5;
    let path = directory.join("failed.db");
    let mut connection = Database::open(&path, false).unwrap().connect().unwrap();
    run(&mut connection, "SET threads = 8");
    run(
        &mut connection,
        &format!(
            "COPY (SELECT i, 'text number ' || i AS s, CASE WHEN i = {last} THEN 'x' ELSE i::VARCHAR END AS number, \
             CASE WHEN i <> {last} THEN 'y' END AS missing, CASE WHEN i = {last} THEN 77 ELSE i END AS twice \
             FROM range({}) r(i)) TO '{parquet}'",
            2 * ROWS
        ),
    );
    run(&mut connection, TABLES);
    let used = |connection: &mut Connection| -> i64 {
        run(connection, "CHECKPOINT");
        let used = value(connection, "SELECT used_blocks FROM pragma_database_size()");
        used.parse().unwrap()
    };
    // the rows of a statement that failed would take 20 blocks and more; those for the lists of the file itself, of free
    // blocks for one, come and go
    let same = |used: i64, at_first: i64| (at_first - 3..=at_first + 3).contains(&used);
    let at_first = used(&mut connection);
    let failing = [
        ("empty_t", "number::BIGINT, s, NULL", "Conversion"),
        ("rows_t", "number::BIGINT, s, NULL", "Conversion"),
        ("key_t", "i, CASE WHEN missing IS NOT NULL THEN s END, NULL", "NOT NULL"),
        ("key_t", "twice, s, NULL", "uplicate key"),
    ];
    for (table, columns, expected) in failing {
        let sql = format!("INSERT INTO {table} SELECT {columns} FROM '{parquet}'");
        let error = connection.query(&sql).expect_err(&sql).to_string();
        assert!(error.contains(expected), "{sql}: {error}");
        let used = used(&mut connection);
        assert!(same(used, at_first), "{used} blocks after {at_first}: {sql}");
    }
    let insert = format!("INSERT INTO rows_t SELECT i, s, missing FROM '{parquet}'");
    for milliseconds in [1, 20, 60, 150] {
        let handle = connection.interrupt_handle();
        let (send, done) = std::sync::mpsc::channel();
        let sql = format!("BEGIN; {insert};");
        let worker = std::thread::spawn(move || {
            let result = connection.query(&sql).map(drop);
            send.send(()).unwrap();
            (connection, result)
        });
        let mut wait = std::time::Duration::from_millis(milliseconds);
        while done.recv_timeout(wait).is_err() {
            handle.interrupt();
            wait = std::time::Duration::from_millis(5);
        }
        let result;
        (connection, result) = worker.join().unwrap();
        if let Err(error) = result {
            assert_eq!(error.kind, pintaildb::ErrorKind::Interrupt, "{error}");
        }
        run(&mut connection, "ROLLBACK");
    }
    for (table, rows) in [("empty_t", "0"), ("rows_t", "1000"), ("key_t", "1000")] {
        assert_eq!(value(&mut connection, &format!("SELECT count(*) FROM {table}")), rows);
    }
    let used = used(&mut connection);
    assert!(same(used, at_first), "{used} blocks after {at_first}: interrupts");
    run(&mut connection, &insert);
    let sql = "SELECT count(*) || ' ' || max(i) FROM rows_t";
    let all = format!("{} {}", 2 * ROWS + 1000, 2 * ROWS - 1);
    assert_eq!(value(&mut connection, sql), all);
    let _ = std::fs::remove_dir_all(&directory);
}

/// Another transaction sees the rows from before the statement until it is committed, and the statement needs little
/// memory.
#[test]
fn a_reader_beside_an_insert_sees_none_of_its_rows() {
    let directory = directory("reader");
    let parquet = directory.join("source.parquet");
    let parquet = parquet.display();
    let database = Database::open(directory.join("reader.db"), false).unwrap();
    let mut connection = database.connect().unwrap();
    let mut reader = database.connect().unwrap();
    run(&mut connection, "SET threads = 8");
    run(
        &mut connection,
        &format!(
            "COPY (SELECT i, md5(i::VARCHAR) AS s, 'few ' || (i % 7) AS few FROM range({}) r(i)) TO '{parquet}'",
            4 * ROWS
        ),
    );
    run(&mut connection, TABLES);
    run(&mut connection, "SET memory_limit = '200MB'");
    let sql = format!("INSERT INTO rows_t SELECT * FROM '{parquet}'");
    let worker = std::thread::spawn(move || run(&mut connection, &sql));
    let all = (4 * ROWS + 1000).to_string();
    let mut reads = 0;
    loop {
        let finished = worker.is_finished();
        let found = value(&mut reader, "SELECT count(*) FROM rows_t WHERE s IS NOT NULL");
        assert!(found == "1000" || found == all, "{found} rows");
        reads += 1;
        if finished {
            assert_eq!(found, all);
            break;
        }
    }
    worker.join().unwrap();
    assert!(reads > 1);
    let _ = std::fs::remove_dir_all(&directory);
}
