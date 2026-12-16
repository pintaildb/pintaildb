//! The native Parquet reader runs the filters on one column each as it reads, and reads the other columns for the
//! rows they keep only: what comes out is what a filter over the whole rows gives, with NULLs, dictionary and plain
//! strings, row numbers, and filters that fail.

use pintaildb::{Connection, Database};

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

const ROWS: usize = 300_000;

#[test]
fn filters_run_as_the_parquet_file_is_read() {
    let directory = std::env::temp_dir().join(format!("pintail-parquet-filter-first-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("t.parquet");
    let file = path.to_str().unwrap();
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    // `s` has too many values for a dictionary, which the writer gives up part way; `c` has few; `n` and `m` have
    // NULLs; `t` is a number as text up to row 200000, then not
    rows(
        &mut connection,
        &format!(
            "COPY (SELECT i AS id, (i * 7919 % 1000) / 1000.0 AS d, 'item_' || (i * 31 % 99991) AS s, \
             'c' || (i % 7) AS c, CASE WHEN i % 5 = 0 THEN NULL ELSE i % 100 END AS n, \
             CASE WHEN i % 3 = 0 THEN NULL ELSE 'long string number ' || i END AS m, \
             CASE WHEN i < 200000 THEN (i % 10)::VARCHAR ELSE 'x' END AS t \
             FROM range({ROWS}) r(i)) TO '{file}' (ROW_GROUP_SIZE 100000)"
        ),
    );
    rows(
        &mut connection,
        &format!("CREATE TABLE t AS SELECT * FROM read_parquet('{file}')"),
    );
    for threads in [1, 4] {
        rows(&mut connection, &format!("SET threads = {threads}"));
        for filter in [
            "d > 0.9",
            "d > 0.5 AND s LIKE '%77%'",
            "d > 0.99 AND c = 'c3'",
            "n IS NULL AND d < 0.1",
            "n > 90 AND m LIKE '%9'",
            "c = 'c1' AND m IS NULL",
            "id % 1000 = 0 AND s > 'item_5'",
            "id < 0",
            "d > 0.2 AND n < 50 AND c <> 'c2' AND m IS NOT NULL",
            // `t` is a number in the rows `id` keeps
            "id < 150000 AND CAST(t AS INTEGER) > 7",
        ] {
            let sql = |from: &str| format!("SELECT * FROM {from} WHERE {filter} ORDER BY id");
            assert_eq!(
                rows(&mut connection, &sql(&format!("read_parquet('{file}')"))),
                rows(&mut connection, &sql("t")),
                "{filter} with {threads} threads"
            );
            let count = |from: &str| format!("SELECT count(*), sum(id), max(s), min(m) FROM {from} WHERE {filter}");
            assert_eq!(
                rows(&mut connection, &count(&format!("read_parquet('{file}')"))),
                rows(&mut connection, &count("t")),
                "{filter} with {threads} threads"
            );
        }
        // the row numbers of the rows kept, which the reader reads every row for
        let numbered = format!(
            "SELECT file_row_number, id, s FROM read_parquet('{file}', file_row_number = true) \
             WHERE d > 0.95 AND c = 'c4' ORDER BY id"
        );
        let expected = rows(
            &mut connection,
            "SELECT id, id, s FROM t WHERE d > 0.95 AND c = 'c4' ORDER BY id",
        );
        assert_eq!(rows(&mut connection, &numbered), expected, "{threads} threads");
        // a filter that fails on a row the filters before it keep still fails
        let failing = format!("SELECT count(*) FROM read_parquet('{file}') WHERE id > 100 AND CAST(t AS INTEGER) > 7");
        let error = connection
            .query(&failing)
            .err()
            .map(|e| e.to_string().lines().next().unwrap_or_default().to_string());
        let table_error = connection
            .query("SELECT count(*) FROM t WHERE id > 100 AND CAST(t AS INTEGER) > 7")
            .err()
            .map(|e| e.to_string().lines().next().unwrap_or_default().to_string());
        assert!(error.is_some(), "{failing} did not fail");
        assert_eq!(error, table_error, "{threads} threads");
    }
    std::fs::remove_dir_all(&directory).ok();
}
