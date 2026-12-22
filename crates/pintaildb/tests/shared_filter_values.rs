//! A function of a Parquet column that a filter of the scan and the query above it both use is worked out once for each
//! row, and gives the results, and the errors, of the reader that works it out twice.

use pintaildb::udf::*;
use pintaildb::{Connection, DataChunk, Database, Error, ErrorKind, LogicalType, Result};
use pintaildb_common::vector::Vector;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// `counted(i)` is `i % 100`, and counts its rows; it fails for a negative `i`.
struct Counted(Arc<AtomicUsize>);

impl ScalarUdf for Counted {
    fn bind(&self, _: &ScalarUdfBindInput<'_>) -> Result<Arc<dyn ScalarUdfExecutor>> {
        Ok(Arc::new(Counted(Arc::clone(&self.0))))
    }
}

impl ScalarUdfExecutor for Counted {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> Result<()> {
        self.0.fetch_add(arguments.len(), Ordering::SeqCst);
        for row in 0..arguments.len() {
            let value = arguments.column(0).get_value(row).as_i128().unwrap_or(0) as i64;
            if value < 0 {
                return Err(Error::new(ErrorKind::InvalidInput, "counted: a negative number"));
            }
            result.data_mut::<i64>()[row] = value % 100;
        }
        Ok(())
    }
}

fn rows(conn: &mut Connection, sql: &str) -> std::result::Result<Vec<String>, String> {
    let result = conn.query(sql).map_err(|e| e.to_string())?;
    Ok((0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| {
                    let value = result.value(column, row);
                    value.try_to_string().unwrap_or_else(|_| "NULL".to_string())
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect())
}

/// A file of a test, gone with it.
struct File(PathBuf);

impl File {
    fn new(name: &str) -> Self {
        Self(std::env::temp_dir().join(format!("pintaildb-{name}-{}.parquet", std::process::id())))
    }
}

impl Drop for File {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

const ROWS: usize = 50_000;

/// A connection, `counted`'s rows so far, and a file of numbers, negative ones where `bad`, timestamps and texts.
fn connect(file: &File) -> (Connection, Arc<AtomicUsize>, String) {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    conn.register_scalar_functions(ScalarUdfSet {
        name: "counted".to_string(),
        functions: vec![ScalarUdfOverload {
            name: "counted".to_string(),
            arguments: vec![LogicalType::BIGINT],
            varargs: None,
            return_type: LogicalType::BIGINT,
            special_handling: false,
            volatile: false,
            function: Arc::new(Counted(Arc::clone(&count))),
        }],
    })
    .unwrap();
    let path = file.0.display().to_string();
    conn.query(&format!(
        "COPY (SELECT i, i % 7 AS k, i % 1000 = 7 AS bad, CASE WHEN bad THEN -i ELSE i END AS n, \
         CASE WHEN i % 11 <> 3 THEN TIMESTAMP '1969-11-01' + INTERVAL (i * 977) SECOND END AS ts, \
         CASE WHEN bad THEN 'none' ELSE (i % 400)::VARCHAR END AS t, \
         json_object('a', i % 50, 'b', 'x' || i) AS j \
         FROM range({ROWS}) r(i)) TO '{path}' (FORMAT parquet, ROW_GROUP_SIZE 20000)"
    ))
    .unwrap();
    (conn, count, format!("'{path}'"))
}

/// The rows of `sql`, or its error, are those of the reader that shares nothing.
fn check(conn: &mut Connection, sql: &str) -> std::result::Result<Vec<String>, String> {
    conn.query("SET parquet_native_decoder = false").unwrap();
    let expected = rows(conn, sql);
    conn.query("SET parquet_native_decoder = true").unwrap();
    for threads in [1, 4] {
        conn.query(&format!("SET threads = {threads}")).unwrap();
        assert_eq!(rows(conn, sql), expected, "{threads} threads: {sql}");
    }
    expected
}

#[test]
fn a_function_runs_once_for_each_row() {
    let file = File::new("runs-once");
    let (mut conn, count, from) = connect(&file);
    conn.query("SET threads = 1").unwrap();
    for (sql, runs) in [
        (
            "SELECT counted(i), count(*) FROM {f} WHERE counted(i) > 5 GROUP BY 1 ORDER BY 1",
            ROWS,
        ),
        (
            "SELECT sum(counted(i) + 1), max(counted(i)) FROM {f} WHERE counted(i) > 5",
            ROWS,
        ),
        (
            "SELECT max(counted(i) * 2 + k) FROM {f} WHERE counted(i) > 5 AND counted(i) < 90",
            ROWS,
        ),
        (
            "SELECT max(x) FROM (SELECT counted(i) AS x, k FROM {f}) WHERE x > 5 AND k < 9",
            ROWS,
        ),
        // only in the filter, in several places
        ("SELECT count(*) FROM {f} WHERE counted(i) < 5 OR counted(i) > 90", ROWS),
        // of another column than the filter's: once in each place
        ("SELECT max(counted(k)) FROM {f} WHERE counted(i) >= 0", 2 * ROWS),
    ] {
        count.store(0, Ordering::SeqCst);
        rows(&mut conn, &sql.replace("{f}", &from)).unwrap();
        assert_eq!(count.load(Ordering::SeqCst), runs, "{sql}");
    }
}

#[test]
fn results_are_those_of_a_reader_that_shares_nothing() {
    let file = File::new("shared-results");
    let (mut conn, _, from) = connect(&file);
    for sql in [
        "SELECT hour(ts), avg(i) FROM {f} WHERE hour(ts) > 5 GROUP BY 1 HAVING avg(i) > 16 ORDER BY 1",
        "SELECT hour(ts), hour(ts) + 1, minute(ts), ts, i FROM {f} WHERE hour(ts) > 5 AND minute(ts) < 30 ORDER BY i LIMIT 50",
        "SELECT hour(ts) AS h, count(*) FROM {f} WHERE hour(ts) IS NULL OR hour(ts) IN (3, 4, 9) GROUP BY ALL ORDER BY ALL",
        "SELECT strftime(ts, '%Y-%m') AS m, sum(k) FROM {f} WHERE strftime(ts, '%Y-%m') LIKE '%-1%' GROUP BY m ORDER BY m",
        // the same function with other arguments, or of another column, is another value
        "SELECT strftime(ts, '%m'), count(*) FROM {f} WHERE strftime(ts, '%d') > '20' GROUP BY 1 ORDER BY 1",
        "SELECT max(counted(k)), max(counted(i)) FROM {f} WHERE counted(i) < 50",
        "SELECT date_part('hour', ts), date_part('minute', ts), count(*) FROM {f} WHERE date_part('hour', ts) = 7 GROUP BY ALL ORDER BY ALL",
        // one within another, and casts beside functions
        "SELECT upper(substring(t, 1, 2)), substring(t, 1, 2), count(*) FROM {f} WHERE upper(substring(t, 1, 2)) > '3' AND substring(t, 1, 2) <> '35' GROUP BY ALL ORDER BY ALL",
        "SELECT length(t), max(t::INTEGER) FROM {f} WHERE NOT bad AND length(t) > 1 GROUP BY 1 ORDER BY 1",
        "SELECT max(hour(ts::DATE::TIMESTAMP)), max(hour(ts)) FROM {f} WHERE hour(ts::DATE::TIMESTAMP) = 0",
        "SELECT j->>'$.a', count(*) FROM {f} WHERE j->>'$.a' > '3' GROUP BY 1 ORDER BY 1",
        // filters on other columns before and after, and none kept
        "SELECT sum(hour(ts)), count(*) FROM {f} WHERE k = 3 AND hour(ts) BETWEEN 4 AND 20 AND i % 5 = 2",
        "SELECT sum(hour(ts)) FROM {f} WHERE hour(ts) > 30",
        "SELECT sum(hour(ts)) FILTER (hour(ts) < 9), hour(ts) % 3 AS r FROM {f} WHERE hour(ts) > 5 GROUP BY r ORDER BY r",
        "SELECT i, row_number() OVER (PARTITION BY hour(ts) ORDER BY i) AS n FROM {f} WHERE hour(ts) > 21 QUALIFY n < 3 ORDER BY i",
        "SELECT * FROM {f} WHERE hour(ts) > 21 AND strftime(ts, '%d') = '30' ORDER BY i LIMIT 9",
        // in the SELECT list and in GROUP BY at once
        "SELECT hour(ts), hour(ts) * 2, min(hour(ts)), count(*) FROM {f} WHERE hour(ts) <> 4 GROUP BY hour(ts) ORDER BY 1",
        // no row kept of most chunks, and of whole row groups
        "SELECT sum(hour(ts)), count(ts) FROM {f} WHERE i > 41000 AND i < 41500 AND hour(ts) > 5",
        "SELECT hour(ts), i FROM {f} WHERE hour(ts) > 5 AND i % 9000 = 11 ORDER BY i",
        // the row numbers of a file, for which the scan runs its filters itself
        "SELECT max(file_row_number), sum(hour(ts)) FROM read_parquet({f}, file_row_number = true) WHERE hour(ts) > 5",
    ] {
        let found = check(&mut conn, &sql.replace("{f}", &from)).unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert!(!found.is_empty(), "{sql}");
    }
    // each call of a volatile function is another
    let found = rows(
        &mut conn,
        &format!("SELECT count(*) FROM {from} WHERE greatest(random(), k - 100.0) <> greatest(random(), k - 100.0)"),
    );
    assert_ne!(found.unwrap(), ["0"]);
}

/// A value that the filter works out only for some of the rows it keeps is not worked out for the others.
#[test]
fn errors_a_query_avoids_stay_away() {
    let file = File::new("shared-errors");
    let (mut conn, _, from) = connect(&file);
    for sql in [
        "SELECT count(*), sum(CASE WHEN NOT bad THEN counted(n) END) FROM {f} WHERE CASE WHEN bad THEN true ELSE counted(n) > 5 END",
        "SELECT sum(CASE WHEN n >= 0 THEN counted(n) END) FROM {f} WHERE n < 0 OR counted(n) > 5",
        "SELECT sum(CASE WHEN n >= 0 THEN counted(n) END) FROM {f} WHERE CASE WHEN n < 0 THEN true ELSE counted(n) > 5 END",
        "SELECT sum(CASE WHEN t <> 'none' THEN t::INTEGER END) FROM {f} WHERE t = 'none' OR t::INTEGER > 5",
        "SELECT sum(TRY(t::INTEGER)), count(*) FROM {f} WHERE TRY(t::INTEGER) IS NULL OR TRY(t::INTEGER) > 7",
        "SELECT sum(CASE WHEN t <> 'none' THEN t::INTEGER END) FROM {f} WHERE coalesce(nullif(t, 'none'), 'x') = 'x' OR k = 2",
    ] {
        check(&mut conn, &sql.replace("{f}", &from)).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    // it fails on rows that another filter leaves out, before it or after
    for sql in [
        "SELECT sum(counted(n)) FROM {f} WHERE n >= 0 AND counted(n) > 5",
        "SELECT sum(counted(n)) FROM {f} WHERE i % 1000 = 8 AND counted(n) > 5",
        "SELECT sum(counted(n)) FROM {f} WHERE NOT bad AND counted(n) > 5",
    ] {
        check(&mut conn, &sql.replace("{f}", &from)).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    for sql in [
        "SELECT sum(counted(n)) FROM {f} WHERE counted(n) > 5",
        "SELECT sum(counted(n)) FROM {f} WHERE n < 0 OR counted(n) > 5",
    ] {
        let error = check(&mut conn, &sql.replace("{f}", &from)).expect_err(sql);
        assert!(error.contains("a negative number"), "{error}");
    }
}
