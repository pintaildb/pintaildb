//! The native Parquet reader reads past the batches of a row group that a filter on the file row numbers rules out
//! (the semi join of a Top-N's late materialization, a `WHERE` on `file_row_number`), and over whole pages where it
//! can: the rows that come out, and their row numbers, are those a filter over every row gives.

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

/// The rows the scans of `sql` put out, by the row counts of its plan's scans.
fn scanned_rows(connection: &mut Connection, sql: &str) -> Vec<u64> {
    let plan = rows(connection, &format!("EXPLAIN ANALYZE {sql}")).concat().concat();
    plan.split("Table Scan")
        .skip(1)
        .filter_map(|scan| {
            let line = scan
                .lines()
                .find(|line| line.trim_start_matches(['│', ' ']).contains(" rows"))?;
            let digits: String = line
                .trim_start_matches(['│', ' '])
                .split(" rows")
                .next()?
                .chars()
                .filter(char::is_ascii_digit)
                .collect();
            digits.parse().ok()
        })
        .collect()
}

const ROWS: usize = 250_000;

#[test]
fn row_number_filters_read_past_batches() {
    let directory = std::env::temp_dir().join(format!("pintail-parquet-row-skip-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    // `id` is the row number; `d` is large in a few places only
    rows(
        &mut connection,
        &format!(
            "CREATE TABLE t AS SELECT i AS id, CASE WHEN i % 49999 = 7 THEN 10.0 + i ELSE (i * 7919 % 1000) / 1000.0 END \
             AS d, 'item_' || (i * 31 % 99991) AS s, 'c' || (i % 7) AS c, \
             CASE WHEN i % 5 = 0 THEN NULL ELSE i % 100 END AS n FROM range({ROWS}) r(i)"
        ),
    );
    for (name, options) in [
        ("default", ""),
        ("small_pages", ", DATA_PAGE_SIZE_LIMIT 4096"),
        ("v2", ", PARQUET_VERSION 'V2', DATA_PAGE_SIZE_LIMIT 8192"),
        ("zstd", ", COMPRESSION zstd, DATA_PAGE_SIZE_LIMIT 8192"),
    ] {
        let path = directory.join(format!("{name}.parquet"));
        let file = path.to_str().unwrap();
        rows(
            &mut connection,
            &format!("COPY t TO '{file}' (ROW_GROUP_SIZE 60000{options})"),
        );
        for threads in [1, 4] {
            rows(&mut connection, &format!("SET threads = {threads}"));
            // the Top-N, its late materialization by row number
            let top = |from: &str| format!("SELECT * FROM {from} ORDER BY d DESC, id LIMIT 7");
            assert_eq!(
                rows(&mut connection, &top(&format!("read_parquet('{file}')"))),
                rows(&mut connection, &top("t")),
                "{name}, {threads} threads"
            );
            for filter in [
                "file_row_number IN (0, 2047, 2048, 59999, 60000, 131071, 249999)",
                "file_row_number BETWEEN 4000 AND 4100 OR file_row_number > 249990",
                "file_row_number < 3 AND n IS NULL",
                "file_row_number = 123456 AND c = 'c3'",
                "file_row_number > 1000000",
            ] {
                let sql = format!(
                    "SELECT file_row_number, * FROM read_parquet('{file}', file_row_number = true) WHERE {filter} \
                     ORDER BY file_row_number"
                );
                let expected = format!(
                    "SELECT id AS file_row_number, *, id AS file_row_number FROM t WHERE {} ORDER BY id",
                    filter.replace("file_row_number", "id")
                );
                assert_eq!(
                    rows(&mut connection, &sql),
                    rows(&mut connection, &expected),
                    "{filter}: {name}, {threads} threads"
                );
            }
        }
        // the fetch of the Top-N's rows puts out the batches that hold them, not their row groups
        rows(&mut connection, "SET threads = 1");
        let scanned = scanned_rows(
            &mut connection,
            &format!("SELECT * FROM read_parquet('{file}') ORDER BY d DESC LIMIT 3"),
        );
        assert!(
            scanned.iter().any(|&rows| rows <= 3 * 2048),
            "{name}: the scans put out {scanned:?} rows"
        );
    }
    std::fs::remove_dir_all(&directory).ok();
}
