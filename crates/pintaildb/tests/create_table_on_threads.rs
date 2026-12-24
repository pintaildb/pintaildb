//! `CREATE TABLE AS` into a database file on threads: the rows are those of one thread, in their order, whatever they
//! come from, also after the file is opened again.

use pintaildb::{Connection, Database};
use std::path::{Path, PathBuf};

/// Rows for five row groups and more, the point from which they are written to blocks while the query runs.
const ROWS: usize = 700_000;

fn directory(name: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!("pintaildb-create-on-threads-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

fn open(path: &Path) -> Connection {
    Database::open(path, false).unwrap().connect().unwrap()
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
        "SELECT count(*)::VARCHAR || ' ' || coalesce(sum(hash(t))::VARCHAR, '') || ' ' || \
         coalesce(sum(hash(t, rowid))::VARCHAR, '') FROM {table} t"
    );
    value(connection, &sql)
}

#[test]
fn rows_are_those_of_one_thread() {
    let directory = directory("rows");
    let path = |threads: usize| directory.join(format!("{threads}.db"));
    let parquet = directory.join("source.parquet");
    let parquet = parquet.display();
    let queries = [
        (
            "range",
            format!("SELECT i, i / 10 AS d, 'text ' || (i % 5000) AS s FROM range({ROWS}) r(i)"),
        ),
        ("scan", "SELECT * FROM range_t".to_string()),
        ("parquet", format!("SELECT * FROM '{parquet}'")),
        ("filtered", format!("SELECT * FROM '{parquet}' WHERE i % 7 <> 3")),
        ("few", format!("SELECT * FROM '{parquet}' WHERE i % 70000 = 3")),
        ("none", format!("SELECT * FROM '{parquet}' WHERE i < 0")),
        (
            "nulls",
            format!("SELECT i, NULL AS n, CASE WHEN i % 3 = 0 THEN s END AS s, [i, NULL] AS l FROM '{parquet}'"),
        ),
        ("sorted", format!("SELECT * FROM '{parquet}' ORDER BY s, i DESC")),
        (
            "unioned",
            format!("SELECT i FROM '{parquet}' UNION ALL SELECT -i FROM '{parquet}' UNION ALL SELECT 7"),
        ),
        (
            "cte",
            format!("WITH c AS MATERIALIZED (SELECT i + 1 AS i FROM '{parquet}') SELECT i, i * 2 AS j FROM c"),
        ),
        (
            "cte_unioned",
            format!(
                "WITH c AS MATERIALIZED (SELECT i FROM '{parquet}' UNION ALL SELECT i FROM range({ROWS}) r(i)) \
                 SELECT i FROM c"
            ),
        ),
        (
            "file_and_cte",
            format!(
                "WITH c AS MATERIALIZED (SELECT i + 1 AS i FROM '{parquet}') \
                 SELECT i FROM '{parquet}' UNION ALL SELECT i FROM c"
            ),
        ),
        ("limited", format!("SELECT * FROM '{parquet}' LIMIT 650000 OFFSET 1234")),
        (
            "numbered",
            format!("SELECT row_number() OVER () AS n, i FROM '{parquet}'"),
        ),
        (
            "sequence",
            format!("SELECT nextval('numbers') AS n, i FROM '{parquet}'"),
        ),
        (
            "first_limited",
            format!("SELECT * FROM '{parquet}' ORDER BY d DESC LIMIT 640000"),
        ),
    ];
    for threads in [1, 8] {
        let mut connection = open(&path(threads));
        run(&mut connection, &format!("SET threads = {threads}"));
        run(&mut connection, "CREATE SEQUENCE numbers");
        for (name, query) in &queries {
            run(&mut connection, &format!("CREATE TABLE {name}_t AS {query}"));
            if *name == "range" {
                run(
                    &mut connection,
                    &format!("COPY range_t TO '{parquet}' (FORMAT parquet)"),
                );
            }
        }
        // the order of the source is free with this setting off, and kept all the same; `random` after a seed runs on
        // one thread
        run(&mut connection, "SET preserve_insertion_order = false");
        run(&mut connection, "CREATE TABLE unordered_t AS SELECT * FROM range_t");
        run(&mut connection, "SELECT setseed(0.25)");
        run(
            &mut connection,
            "CREATE TABLE random_t AS SELECT random() AS x, i FROM range_t",
        );
        run(&mut connection, "SET preserve_insertion_order = true");
        // a table made of itself
        run(
            &mut connection,
            "CREATE OR REPLACE TABLE filtered_t AS SELECT i + 1 AS i, d, s FROM filtered_t",
        );
    }
    let mut one = open(&path(1));
    let mut many = open(&path(8));
    for name in queries.iter().map(|(name, _)| *name).chain(["unordered", "random"]) {
        let table = format!("{name}_t");
        assert_eq!(
            count_and_order(&mut one, &table),
            count_and_order(&mut many, &table),
            "{name}"
        );
    }
    assert_eq!(
        value(
            &mut many,
            "SELECT bool_and(n = i + 1 AND n = rowid + 1) FROM sequence_t"
        ),
        "true"
    );
    assert!(count_and_order(&mut many, "range_t").starts_with(&ROWS.to_string()));
    assert!(count_and_order(&mut many, "unioned_t").starts_with(&(2 * ROWS + 1).to_string()));
    let _ = std::fs::remove_dir_all(&directory);
}

/// The rows of a RIGHT or FULL join that nothing matched come from a pipeline of their own, after the others.
#[test]
fn rows_of_joins_without_a_match_are_there() {
    let directory = directory("joins");
    let mut connection = open(&directory.join("joins.db"));
    run(&mut connection, "SET threads = 8");
    run(
        &mut connection,
        &format!(
            "CREATE TABLE a AS SELECT i FROM range({ROWS}) r(i);
             CREATE TABLE b AS SELECT i + {ROWS} // 2 AS j FROM range({ROWS}) r(i);
             CREATE TABLE f AS SELECT * FROM a FULL JOIN b ON i = j;
             CREATE TABLE r AS SELECT * FROM a RIGHT JOIN b ON i = j;
             CHECKPOINT;"
        ),
    );
    let half = ROWS / 2;
    assert_eq!(
        value(
            &mut connection,
            "SELECT count(*) || ' ' || count(i) || ' ' || count(j) || ' ' || sum(coalesce(i, j)) FROM f"
        ),
        format!(
            "{} {ROWS} {ROWS} {}",
            ROWS + half,
            (ROWS + half) * (ROWS + half - 1) / 2
        )
    );
    assert_eq!(
        value(
            &mut connection,
            "SELECT count(*) || ' ' || count(i) || ' ' || count(DISTINCT j) FROM r"
        ),
        format!("{ROWS} {half} {ROWS}")
    );
    let _ = std::fs::remove_dir_all(&directory);
}

/// Of a statement that failed, was interrupted or was rolled back, neither the table stays nor the blocks that were
/// written for it.
#[test]
fn nothing_stays_of_a_table_that_was_not_made() {
    let directory = directory("failed");
    let path = directory.join("failed.db");
    let parquet = directory.join("source.parquet");
    let parquet = parquet.display();
    let mut connection = open(&path);
    run(&mut connection, "SET threads = 8");
    run(
        &mut connection,
        &format!(
            "COPY (SELECT i, md5(i::VARCHAR) AS s FROM range({}) r(i)) TO '{parquet}'",
            3 * ROWS
        ),
    );
    run(&mut connection, "CREATE TABLE before AS SELECT 1 AS one");
    run(&mut connection, "CHECKPOINT");
    let used = |connection: &mut Connection| -> i64 {
        run(connection, "CHECKPOINT");
        let used = value(connection, "SELECT used_blocks FROM pragma_database_size()");
        used.parse().unwrap()
    };
    let at_first = used(&mut connection);
    let make = format!("CREATE TABLE t AS SELECT i, s, md5(s) AS s2 FROM '{parquet}'");

    // an error in the middle of the source
    let last = 3 * ROWS - 5;
    let error = connection
        .query(&format!(
            "CREATE TABLE t AS SELECT s, CASE WHEN i = {last} THEN error('stop here') ELSE i END AS i FROM '{parquet}'"
        ))
        .expect_err("the source fails");
    assert!(error.to_string().contains("stop here"), "{error}");

    // a transaction that is rolled back
    run(&mut connection, "BEGIN");
    run(&mut connection, &make);
    assert_eq!(value(&mut connection, "SELECT count(*) FROM t"), (3 * ROWS).to_string());
    run(&mut connection, "ROLLBACK");

    // interrupts at different points
    for milliseconds in [1, 20, 60, 150] {
        let handle = connection.interrupt_handle();
        let (send, done) = std::sync::mpsc::channel();
        let sql = make.clone();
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
        match result {
            Err(error) => assert_eq!(error.kind, pintaildb::ErrorKind::Interrupt, "{error}"),
            // it was done before the interrupt came
            Ok(()) => run(&mut connection, "DROP TABLE t"),
        }
    }

    assert_eq!(
        value(
            &mut connection,
            "SELECT string_agg(table_name, ',') FROM pintaildb_tables()"
        ),
        "before"
    );
    assert_eq!(used(&mut connection), at_first, "blocks of tables that are not there");
    // and the next one is whole
    run(&mut connection, &make);
    drop(connection);
    let mut connection = open(&path);
    assert_eq!(
        value(
            &mut connection,
            "SELECT count(*) || ' ' || sum(i) || ' ' || count(s2) FROM t"
        ),
        format!("{} {} {}", 3 * ROWS, 3 * ROWS * (3 * ROWS - 1) / 2, 3 * ROWS)
    );
    let _ = std::fs::remove_dir_all(&directory);
}

/// Threads hold no more rows at once than the limit for rows in memory allows, also of a table with many columns, and
/// a small `memory_limit` is enough.
#[test]
fn wide_rows_on_many_threads_stay_within_the_limits() {
    let directory = directory("wide");
    let mut connection = open(&directory.join("wide.db"));
    run(&mut connection, "SET threads = 16");
    // 800 MB of rows
    let columns: Vec<String> = (0..100).map(|column| format!("i + {column} AS c{column}")).collect();
    run(
        &mut connection,
        &format!(
            "CREATE TABLE wide AS SELECT {} FROM range(1000000) r(i)",
            columns.join(", ")
        ),
    );
    assert_eq!(
        value(&mut connection, "SELECT count(*) || ' ' || sum(c99 - c0) FROM wide"),
        "1000000 99000000"
    );
    run(&mut connection, "SET memory_limit = '200MB'");
    run(
        &mut connection,
        "CREATE TABLE small AS SELECT i, md5(i::VARCHAR) AS s FROM range(3000000) r(i)",
    );
    assert_eq!(
        value(&mut connection, "SELECT count(*) || ' ' || sum(i) FROM small"),
        "3000000 4499998500000"
    );
    let _ = std::fs::remove_dir_all(&directory);
}
