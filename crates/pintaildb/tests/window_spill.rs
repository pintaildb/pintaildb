//! Windows whose rows are more than the memory limit has room for write them to files, and give what they give without a
//! limit, to the last digit.

use pintaildb::{Connection, Database, StreamItem};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| format!("{:?}", result.value(column, row)))
                .collect()
        })
        .collect()
}

/// What windows hold in memory, and in files.
fn held(connection: &mut Connection) -> (usize, usize) {
    let sql = "SELECT memory_usage_bytes, temporary_storage_bytes FROM pintaildb_memory() WHERE tag = 'WINDOW'";
    let result = connection.query(sql).unwrap();
    let bytes = |column| result.value(column, 0).try_to_string().unwrap().parse().unwrap();
    (bytes(0), bytes(1))
}

struct Spilling {
    database: Database,
    directory: std::path::PathBuf,
}

impl Spilling {
    fn new(name: &str) -> Self {
        let directory = std::env::temp_dir().join(format!("pintail-window-spill-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        Self {
            database: Database::open_in_memory().unwrap(),
            directory,
        }
    }

    fn connect(&self) -> Connection {
        let mut connection = self.database.connect().unwrap();
        let directory = format!("SET temp_directory = '{}'", self.directory.display());
        connection.query(&directory).unwrap();
        connection
    }

    fn files(&self) -> usize {
        std::fs::read_dir(&self.directory).map_or(0, |files| files.count())
    }
}

impl Drop for Spilling {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

const TABLE: &str = "CREATE TABLE t AS SELECT i, i * 7919 % 5003 AS k,
    CASE WHEN i % 11 = 0 THEN NULL ELSE 'a text that is not short, ' || i % 701 END AS s,
    CASE i % 5 WHEN 0 THEN 'nan'::DOUBLE WHEN 1 THEN 0.0::DOUBLE WHEN 2 THEN -0.0::DOUBLE ELSE i % 3 END AS z,
    (i * 0.1)::DOUBLE / 3 AS d, i % 97 AS o, [i % 13, NULL] AS l, INTERVAL (i % 40) DAY AS v FROM range(60000) r(i)";

/// Each is of all rows, whose windows are to be compared: with keys that repeat, in the orders the input has or not.
const WINDOWS: [&str; 17] = [
    "row_number() OVER (PARTITION BY k ORDER BY o)",
    "row_number() OVER (PARTITION BY k)",
    "rank() OVER (PARTITION BY s ORDER BY o DESC), dense_rank() OVER (PARTITION BY s ORDER BY o DESC, k)",
    "sum(d) OVER (PARTITION BY s ORDER BY o)",
    "sum(d) OVER (PARTITION BY z), avg(d) OVER (PARTITION BY z ORDER BY i)",
    "avg(d) OVER (PARTITION BY k ORDER BY i ROWS BETWEEN 3 PRECEDING AND 2 FOLLOWING)",
    "count(*) OVER (PARTITION BY k ORDER BY o RANGE BETWEEN 10 PRECEDING AND 5 FOLLOWING)",
    "lag(s, 2, 'none') OVER (PARTITION BY k ORDER BY i DESC), lead(i) OVER (PARTITION BY k ORDER BY i DESC)",
    "string_agg(s, '-') OVER (PARTITION BY k ORDER BY i ROWS 2 PRECEDING)",
    "count(DISTINCT o) OVER (PARTITION BY s), median(d) OVER (PARTITION BY k)",
    "sum(i) FILTER (WHERE o > 50) OVER (PARTITION BY l ORDER BY i)",
    "first_value(d) OVER (PARTITION BY v, z ORDER BY o, i), ntile(7) OVER (PARTITION BY v, z ORDER BY o, i)",
    "percent_rank() OVER (PARTITION BY i % 2 ORDER BY d), cume_dist() OVER (PARTITION BY i % 2 ORDER BY d)",
    "sum(d) OVER (PARTITION BY i >= 0 ORDER BY i), lag(s) OVER (PARTITION BY i >= 0 ORDER BY i)",
    "max(s) OVER (PARTITION BY k ORDER BY i), row_number() OVER (PARTITION BY o ORDER BY i), sum(k) OVER (ORDER BY i)",
    "sum(k) OVER (PARTITION BY i // 100 ORDER BY i)",
    // one partition, whose peers keep the order they came in
    "row_number() OVER w, rank() OVER w, lag(s) OVER w, first_value(i) OVER w, sum(d) OVER w WINDOW w AS (PARTITION BY i >= 0 ORDER BY o)",
];

#[test]
fn windows_past_the_limit_give_the_same() {
    let spilling = Spilling::new("same");
    let mut connection = spilling.connect();
    connection.query(TABLE).unwrap();
    // the rows of a join, of a union and of one thread come to the window in other ways than those of a table
    let sources = [
        "t",
        "(SELECT * FROM t WHERE i < 30000 UNION ALL SELECT * FROM t WHERE i >= 30000)",
        "(SELECT * FROM t ORDER BY i LIMIT 59000)",
    ];
    for (at, window) in WINDOWS.iter().enumerate() {
        let source = sources[at % sources.len()];
        let (window, named) = window.split_once(" WINDOW ").unwrap_or((window, ""));
        let named = if named.is_empty() {
            String::new()
        } else {
            format!("WINDOW {named}")
        };
        let sql = format!("SELECT i, {window} FROM {source} {named} ORDER BY i");
        same_past_the_limit(&spilling, &mut connection, &sql);
    }
}

/// Without PARTITION BY a sort takes the rows. They leave in the same order as from memory, so none is asked for: with ties
/// in the order they came, peers that end within a chunk, go on over many or are all rows, and results that need rows
/// that come later.
const WHOLE: [&str; 20] = [
    "row_number() OVER (ORDER BY o)",
    "rank() OVER w, dense_rank() OVER w, percent_rank() OVER w, cume_dist() OVER w FROM (SELECT * FROM t) WINDOW w AS (ORDER BY o)",
    "rank() OVER w, dense_rank() OVER w, percent_rank() OVER w, cume_dist() OVER w FROM t WINDOW w AS (ORDER BY z, s DESC NULLS LAST)",
    "ntile(7) OVER (ORDER BY i), ntile(100000) OVER (ORDER BY i DESC)",
    "sum(d) OVER (ORDER BY i), avg(d) OVER (ORDER BY i), sum(d) OVER (ORDER BY o), avg(d) OVER (ORDER BY o)",
    "sum(d) OVER (ORDER BY o, i ROWS UNBOUNDED PRECEDING), count(*) OVER (ORDER BY o), count(s) OVER (ORDER BY o, i)",
    "sum(k) OVER (ORDER BY i % 2), avg(k) OVER (ORDER BY i % 2), sum(k::DECIMAL(9, 2)) OVER (ORDER BY i % 2)",
    "sum(k::HUGEINT) OVER (ORDER BY l), avg(k::DECIMAL(30, 5)) OVER (ORDER BY l), sum(k::SMALLINT) OVER (ORDER BY l, i)",
    "lag(s, 2, 'none') OVER (ORDER BY i DESC), lead(i) OVER (ORDER BY i DESC), lead(s, 2000, 'end') OVER (ORDER BY i DESC)",
    "lag(d, 2047) OVER (ORDER BY v), lag(d, 0) OVER (ORDER BY v), lead(l, -3) OVER (ORDER BY v), lag(v, -1) OVER (ORDER BY v)",
    "first_value(s) OVER (ORDER BY i), first_value(s IGNORE NULLS) OVER (ORDER BY i), nth_value(s, 5000) OVER (ORDER BY i)",
    "last_value(s) OVER (ORDER BY o), last_value(s IGNORE NULLS) OVER (ORDER BY o), nth_value(d, 3) OVER (ORDER BY o)",
    "min(s) OVER (ORDER BY i), max(s) OVER (ORDER BY i), min(z) OVER (ORDER BY i), max(z) OVER (ORDER BY i DESC)",
    "min(k) OVER (ORDER BY o DESC), max(v) OVER (ORDER BY o DESC), min(l) OVER (ORDER BY o DESC), any_value(s) OVER (ORDER BY o DESC)",
    "stddev(d) OVER (ORDER BY i), var_pop(d) OVER (ORDER BY i ROWS UNBOUNDED PRECEDING), first(s) OVER (ORDER BY i), last(s) OVER (ORDER BY i)",
    "sum(i) FILTER (WHERE o > 50) OVER (ORDER BY i), min(s) FILTER (WHERE o > 90) OVER (ORDER BY i), count(*) FILTER (WHERE o < 0) OVER (ORDER BY i)",
    "sum(d) OVER (ORDER BY i ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING), row_number() OVER (ORDER BY i)",
    "rank() OVER (ORDER BY o), sum(d) OVER (ORDER BY o), row_number() OVER (ORDER BY o, i DESC), lead(i) OVER (ORDER BY o, i DESC)",
    // these need more of the rows before: they stay in memory
    "median(d) OVER (ORDER BY o), count(DISTINCT s) OVER (ORDER BY o), row_number() OVER (ORDER BY o)",
    "sum(d) OVER (ORDER BY i ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING), sum(k) OVER (ORDER BY o)",
];

/// Frames that move with the row: of few rows and of more than a part of the sort has, with ends before and after it, and
/// with offsets that differ from row to row, so that a frame has rows from before those of the one before.
const MOVING: [&str; 27] = [
    "avg(d) OVER (ORDER BY i ROWS 5 PRECEDING), sum(d) OVER (ORDER BY i ROWS BETWEEN 3 PRECEDING AND 2 FOLLOWING)",
    "sum(d) OVER (ORDER BY o ROWS 30000 PRECEDING), count(s) OVER (ORDER BY o ROWS BETWEEN 1 FOLLOWING AND 9000 FOLLOWING)",
    "sum(k) OVER (ORDER BY o RANGE 5 PRECEDING), avg(d) OVER (ORDER BY o RANGE BETWEEN 2 PRECEDING AND 1 FOLLOWING), rank() OVER (ORDER BY o)",
    "sum(k) OVER (ORDER BY i DESC RANGE BETWEEN 100 PRECEDING AND 5000 FOLLOWING), lead(i) OVER (ORDER BY i DESC)",
    "count(*) OVER (ORDER BY nullif(o, 3) RANGE BETWEEN 1 PRECEDING AND CURRENT ROW), sum(i) OVER (ORDER BY nullif(o, 3) RANGE BETWEEN CURRENT ROW AND 2 FOLLOWING)",
    "count(*) OVER (ORDER BY nullif(i % 9000, 3) NULLS FIRST RANGE BETWEEN 7 PRECEDING AND 3 PRECEDING)",
    "sum(k) OVER (ORDER BY DATE '2020-01-01' + (i // 50)::INTEGER RANGE BETWEEN INTERVAL 1 MONTH PRECEDING AND INTERVAL 3 DAY FOLLOWING)",
    "sum(k) OVER (ORDER BY i // 7 GROUPS BETWEEN 3 PRECEDING AND 1 FOLLOWING), min(s) OVER (ORDER BY i // 7 GROUPS 2 PRECEDING)",
    "count(*) OVER (ORDER BY o GROUPS BETWEEN 4 PRECEDING AND 2 PRECEDING), sum(d) OVER (ORDER BY o GROUPS BETWEEN 1 FOLLOWING AND 2 FOLLOWING)",
    "min(s) OVER w, max(s) OVER w, min(z) OVER w, max(k) OVER w, any_value(s) OVER w FROM t WINDOW w AS (ORDER BY i ROWS 40 PRECEDING)",
    "first_value(s) OVER w, last_value(s IGNORE NULLS) OVER w, nth_value(d, 3) OVER w FROM t WINDOW w AS (ORDER BY i ROWS BETWEEN 10 PRECEDING AND 4 PRECEDING)",
    "stddev(d) OVER (ORDER BY i ROWS 5 PRECEDING), var_pop(d) OVER (ORDER BY i ROWS BETWEEN 700 PRECEDING AND 300 FOLLOWING)",
    "stddev(d) OVER (ORDER BY i ROWS 20000 PRECEDING), stddev(d) OVER (ORDER BY i ROWS 100000 PRECEDING), stddev(d) OVER (ORDER BY i RANGE 5000 PRECEDING)",
    "product(1 + d / 1e7) OVER (ORDER BY i ROWS 300 PRECEDING), corr(d, o) OVER (ORDER BY i ROWS 20 PRECEDING), skewness(d) OVER (ORDER BY i ROWS 20 PRECEDING)",
    "median(d) OVER (ORDER BY i ROWS 100 PRECEDING), mode(o) OVER (ORDER BY i ROWS 100 PRECEDING), quantile_cont(d, 0.9) OVER (ORDER BY i ROWS 9 PRECEDING)",
    "count(DISTINCT o) OVER (ORDER BY i ROWS 150 PRECEDING), sum(DISTINCT o) OVER (ORDER BY i ROWS 9 PRECEDING), sum(DISTINCT d) OVER (ORDER BY i ROWS 9 PRECEDING)",
    "string_agg(s, '-') OVER (ORDER BY i ROWS 2 PRECEDING), list(i ORDER BY o) OVER (ORDER BY i ROWS BETWEEN 3 PRECEDING AND 1 FOLLOWING)",
    "sum(d) FILTER (WHERE o > 50) OVER (ORDER BY i ROWS 12 PRECEDING), first_value(s ORDER BY o) OVER (ORDER BY i ROWS 12 PRECEDING)",
    "sum(k) OVER (ORDER BY i ROWS 9 PRECEDING EXCLUDE CURRENT ROW), stddev(d) OVER (ORDER BY i ROWS BETWEEN 90 PRECEDING AND 90 FOLLOWING EXCLUDE CURRENT ROW)",
    "sum(k) OVER (ORDER BY i // 5 ROWS BETWEEN 9 PRECEDING AND 2 FOLLOWING EXCLUDE GROUP), sum(k) OVER (ORDER BY i // 5 RANGE 3 PRECEDING EXCLUDE TIES)",
    "sum(k) OVER (ORDER BY i ROWS BETWEEN o * 90 PRECEDING AND o FOLLOWING), count(*) OVER (ORDER BY i ROWS BETWEEN o FOLLOWING AND 40 FOLLOWING)",
    "sum(k) OVER (ORDER BY i RANGE BETWEEN CASE WHEN i % 20011 = 20010 THEN 19000 ELSE 1 END PRECEDING AND CURRENT ROW), row_number() OVER (ORDER BY i)",
    "sum(d) OVER (ORDER BY i ROWS 3 PRECEDING), sum(d) OVER (ORDER BY i), row_number() OVER (ORDER BY i), lag(s) OVER (ORDER BY i)",
    // frames without rows, and those of all rows or of none, far from their row
    "sum(d) OVER (ORDER BY i ROWS BETWEEN 1 PRECEDING AND 5 PRECEDING), count(*) OVER (ORDER BY i ROWS BETWEEN 5 FOLLOWING AND 2 FOLLOWING), count(*) OVER (ORDER BY i RANGE BETWEEN 1 PRECEDING AND 5 PRECEDING)",
    "sum(d) OVER (ORDER BY i ROWS BETWEEN 90000 PRECEDING AND 80000 PRECEDING), max(s) OVER (ORDER BY i ROWS BETWEEN 25000 PRECEDING AND 24990 PRECEDING), min(k) OVER (ORDER BY i ROWS BETWEEN 25000 FOLLOWING AND 90000 FOLLOWING)",
    "avg(d) OVER (ORDER BY nullif(o, 3) DESC NULLS LAST RANGE BETWEEN 4 PRECEDING AND 2 PRECEDING), sum(d) OVER (ORDER BY nullif(o, 3) DESC NULLS LAST RANGE BETWEEN 1 FOLLOWING AND 200 FOLLOWING), min(s) OVER (ORDER BY nullif(o, 3) DESC NULLS LAST GROUPS BETWEEN 1 FOLLOWING AND 3 FOLLOWING)",
    // the digits of these go by where the distinct values are among all rows: they stay in memory
    "stddev(DISTINCT o) OVER (ORDER BY i ROWS 50 PRECEDING), sum(d) OVER (ORDER BY i ROWS 50 PRECEDING)",
];

#[test]
fn moving_frames_past_the_limit_give_the_same() {
    let spilling = Spilling::new("moving");
    let mut connection = spilling.connect();
    connection.query(TABLE).unwrap();
    for (at, window) in MOVING.iter().enumerate() {
        // those of a union on threads don't stream
        let source = match at % 2 {
            0 => "(SELECT * FROM t WHERE i < 30000 UNION ALL SELECT * FROM t WHERE i >= 30000)",
            _ => "t",
        };
        let sql = if window.contains(" FROM ") {
            format!("SELECT *, {window}")
        } else {
            format!("SELECT *, {window} FROM {source}")
        };
        same_past_the_limit(&spilling, &mut connection, &sql);
    }
    // the same of one partition too large for the limit
    let partition = "SELECT i, avg(d) OVER w, stddev(d) OVER w, max(s) OVER w FROM t
        WINDOW w AS (PARTITION BY i >= 0 ORDER BY i ROWS BETWEEN 60 PRECEDING AND 5 FOLLOWING) ORDER BY i";
    same_past_the_limit(&spilling, &mut connection, partition);
    // what rounds, over partitions of one row fewer than the frame has, as many and one more: all rows, or 50 each
    for (partition, preceding) in [("", [19998, 19999, 20000]), ("PARTITION BY i // 50", [48, 49, 50])] {
        for preceding in preceding {
            let sql = format!(
                "SELECT i, stddev(d) OVER w, var_pop(d) OVER w, sem(d) OVER w, product(1 + d / 1e7) OVER w
                FROM t WHERE i < 20000 WINDOW w AS ({partition} ORDER BY i ROWS {preceding} PRECEDING) ORDER BY i"
            );
            same_past_the_limit(&spilling, &mut connection, &sql);
        }
    }
    connection.query("SET debug_force_external = true").unwrap();
    for (frame, message) in [
        ("ROWS (i - 50000) PRECEDING", "cannot be negative"),
        ("RANGE (i - 50000) PRECEDING", "Invalid RANGE PRECEDING value"),
    ] {
        let sql = format!("SELECT sum(k) OVER (ORDER BY i DESC {frame}) FROM t");
        let error = connection.query(&sql).expect_err("a negative offset").to_string();
        assert!(error.contains(message), "{error}");
        assert_eq!(spilling.files(), 0, "{sql}");
    }
}

#[test]
fn windows_over_all_rows_past_the_limit_give_the_same() {
    let spilling = Spilling::new("whole");
    let mut connection = spilling.connect();
    connection.query(TABLE).unwrap();
    let sources = [
        "t",
        "(SELECT * FROM t WHERE i < 30000 UNION ALL SELECT * FROM t WHERE i >= 30000)",
        "(SELECT * FROM t ORDER BY i LIMIT 59000)",
    ];
    for (at, window) in WHOLE.iter().enumerate() {
        let source = sources[at % sources.len()];
        let sql = if window.contains(" FROM ") {
            format!("SELECT *, {window}")
        } else {
            format!("SELECT *, {window} FROM {source}")
        };
        same_past_the_limit(&spilling, &mut connection, &sql);
    }
    // all rows are peers without an order, and those of a union on threads don't stream
    let total = "SELECT i, sum(d) OVER (), rank() OVER (), count(*) OVER () FROM
        (SELECT * FROM t WHERE i < 30000 UNION ALL SELECT * FROM t WHERE i >= 30000) ORDER BY i";
    same_past_the_limit(&spilling, &mut connection, total);
    // with offsets of more rows than are kept in memory, or than there can be
    for offset in ["2048", "9223372036854775807", "-9223372036854775807"] {
        let sql = format!(
            "SELECT i, lag(i, {offset}, -1) OVER (ORDER BY i), lead(s, {offset}) OVER (ORDER BY i) FROM t WHERE i < 20000"
        );
        same_past_the_limit(&spilling, &mut connection, &sql);
    }
}

/// `sql`, of nearly all rows of the table, gives the same rows in the same order from memory and from files.
fn same_past_the_limit(spilling: &Spilling, connection: &mut Connection, sql: &str) {
    let mut answers = Vec::new();
    for (threads, limit, forced) in [
        (4, "4GB", false),
        (4, "4GB", true),
        (1, "8MB", false),
        (8, "8MB", false),
    ] {
        for set in [
            format!("threads = {threads}"),
            format!("memory_limit = '{limit}'"),
            format!("debug_force_external = {forced}"),
        ] {
            connection.query(&format!("SET {set}")).unwrap();
        }
        answers.push((rows(connection, sql), threads, limit, forced));
    }
    let expected = answers[0].0.clone();
    assert!(expected.len() >= 20000);
    for (answer, threads, limit, forced) in answers {
        if let Some(row) = (0..expected.len()).find(|&row| answer.get(row) != Some(&expected[row])) {
            let (is, not) = (answer.get(row), &expected[row]);
            panic!("{threads} threads, {limit}, forced {forced}: {sql}: {is:?}, not {not:?}");
        }
    }
    assert_eq!(spilling.files(), 0, "{sql}");
}

/// What a sort holds in files.
fn sorted_in_files(connection: &mut Connection) -> usize {
    let sql = "SELECT temporary_storage_bytes FROM pintaildb_memory() WHERE tag = 'ORDER_BY'";
    let result = connection.query(sql).unwrap();
    result.value(0, 0).try_to_string().unwrap().parse().unwrap()
}

/// The rows of a window without PARTITION BY are in files while they leave, also those that wait for the last of their
/// peers, and nothing is left of them after the query, an error or an interrupt.
#[test]
fn windows_over_all_rows_stay_within_the_limit() {
    let spilling = Spilling::new("whole-files");
    let mut connection = spilling.connect();
    let mut other = spilling.connect();
    connection.query("SET memory_limit = '40MB'").unwrap();
    let windows = [
        "row_number() OVER (ORDER BY i DESC) AS r",
        "sum(i) OVER (ORDER BY i) AS r",
        // all rows but one are peers
        "sum(i) OVER (ORDER BY i > 0) AS r, lead(i) OVER (ORDER BY i > 0) AS l",
        "avg(i) OVER (ORDER BY i ROWS 5 PRECEDING)::BIGINT AS r",
        "sum(i) OVER (ORDER BY i DESC RANGE BETWEEN 1000 PRECEDING AND 1000 FOLLOWING) AS r",
    ];
    for (at, window) in windows.into_iter().enumerate() {
        let sql = format!("SELECT i, {window} FROM range(3000000) t(i)");
        for threads in [1, 4] {
            connection.query(&format!("SET threads = {threads}")).unwrap();
            let (mut most, mut sorted, mut waiting, mut calls, mut count) = (0, 0, 0, 0, 0);
            connection
                .query_stream(&sql, |item| {
                    let StreamItem::Chunk(chunk) = item else {
                        return Ok(());
                    };
                    count += chunk.len();
                    calls += 1;
                    if calls % 50 == 1 {
                        let (memory, files) = held(&mut other);
                        most = most.max(memory);
                        waiting = waiting.max(files);
                        sorted = sorted.max(sorted_in_files(&mut other));
                    }
                    Ok(())
                })
                .unwrap();
            assert_eq!(count, 3_000_000);
            assert!(sorted > 10 << 20, "{sql}: {sorted} bytes sorted in files");
            assert_eq!(waiting > 10 << 20, at == 2, "{sql}: {waiting} bytes wait in files");
            assert!(most <= 20_000_000, "{sql}: {most} bytes in memory");
            assert_eq!((held(&mut other), spilling.files()), ((0, 0), 0), "{sql}");
        }
        let wrong =
            format!("SELECT sum(CAST(CASE WHEN i = 1500000 THEN 'x' ELSE '1' END AS INTEGER) + r) FROM ({sql})");
        let error = connection.query(&wrong).expect_err("not a number").to_string();
        assert!(error.contains("Conversion Error"), "{error}");
        assert_eq!((held(&mut other), spilling.files()), ((0, 0), 0), "{sql}: an error");

        let handle = connection.interrupt_handle();
        let error = connection
            .query_stream(&sql, |item| {
                if matches!(item, StreamItem::Chunk(_)) {
                    handle.interrupt();
                }
                Ok(())
            })
            .expect_err("interrupted")
            .to_string();
        assert!(error.contains("Interrupt"), "{error}");
        assert_eq!((held(&mut other), spilling.files()), ((0, 0), 0), "{sql}: an interrupt");
    }
}

/// The rows are in files while they leave, no more of them in memory than the limit has room for, and nothing is left
/// of them after the query, nor after an error or an interrupt.
#[test]
fn files_go_away_with_the_query() {
    let spilling = Spilling::new("files");
    let mut connection = spilling.connect();
    let mut other = spilling.connect();
    connection.query("SET memory_limit = '30MB'").unwrap();
    let window = |value: &str, count: usize| {
        format!("SELECT i, row_number() OVER (PARTITION BY {value} ORDER BY i DESC) AS r FROM range({count}) t(i)")
    };
    for threads in [1, 4] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        let (mut most, mut stored, mut calls, mut count) = (0, 0, 0, 0);
        connection
            .query_stream(&window("i % 1000", 3_000_000), |item| {
                let StreamItem::Chunk(chunk) = item else {
                    return Ok(());
                };
                count += chunk.len();
                calls += 1;
                if calls % 50 == 1 {
                    let (memory, files) = held(&mut other);
                    most = most.max(memory);
                    stored = stored.max(files);
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(count, 3_000_000);
        assert!(stored > 30 << 20, "{threads} threads: {stored} bytes in files");
        assert!(most <= 30_000_000, "{threads} threads: {most} bytes in memory");
        assert_eq!((held(&mut other), spilling.files()), ((0, 0), 0), "{threads} threads");
    }

    let wrong = window(
        "CAST(CASE WHEN i = 2900000 THEN 'x' ELSE '1' END AS INTEGER)",
        3_000_000,
    );
    let error = connection.query(&wrong).expect_err("not a number").to_string();
    assert!(error.contains("Conversion Error"), "{error}");
    assert_eq!((held(&mut other), spilling.files()), ((0, 0), 0), "an error");

    let handle = connection.interrupt_handle();
    let directory = spilling.directory.clone();
    let interrupt = std::thread::spawn(move || {
        // once there are files, or after a while in any case
        for _ in 0..3000 {
            if std::fs::read_dir(&directory).map_or(0, |files| files.count()) > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        handle.interrupt();
    });
    let query = format!("SELECT max(r) FROM ({})", window("i % 1000", 50_000_000));
    let error = connection.query(&query).expect_err("interrupted").to_string();
    interrupt.join().unwrap();
    assert!(error.contains("Interrupt"), "{error}");
    assert_eq!((held(&mut other), spilling.files()), ((0, 0), 0), "an interrupt");
}

/// The same while the files are read back: rows that have left already, then an error in what they go to, or an interrupt.
#[test]
fn files_go_away_when_reading_them_ends_early() {
    let spilling = Spilling::new("reading");
    let mut connection = spilling.connect();
    let mut other = spilling.connect();
    connection.query("SET memory_limit = '30MB'").unwrap();
    let window = "SELECT i, sum(i) OVER (PARTITION BY i % 1000 ORDER BY i) AS q FROM range(3000000) t(i)";
    for threads in [1, 4] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        // the last row of a partition: it leaves after most of its file has
        let wrong =
            format!("SELECT sum(CAST(CASE WHEN i = 2999999 THEN 'x' ELSE '1' END AS INTEGER) + q) FROM ({window})");
        let error = connection.query(&wrong).expect_err("not a number").to_string();
        assert!(error.contains("Conversion Error"), "{error}");
        assert_eq!(
            (held(&mut other), spilling.files()),
            ((0, 0), 0),
            "{threads} threads, an error"
        );

        let handle = connection.interrupt_handle();
        let mut files = 0;
        let error = connection
            .query_stream(window, |item| {
                if !matches!(item, StreamItem::Chunk(_)) {
                    return Ok(());
                }
                files = files.max(spilling.files());
                handle.interrupt();
                Ok(())
            })
            .expect_err("interrupted")
            .to_string();
        assert!(error.contains("Interrupt"), "{error}");
        assert!(files > 0, "{threads} threads: the rows came from memory");
        assert_eq!(
            (held(&mut other), spilling.files()),
            ((0, 0), 0),
            "{threads} threads, an interrupt"
        );
    }
}

/// One partition with far more rows than the limit has room for: splitting its file does not help, so a sort takes its rows,
/// as those of a window without PARTITION BY.
#[test]
fn one_partition_past_the_limit_is_sorted_in_files() {
    let spilling = Spilling::new("one");
    let mut connection = spilling.connect();
    let mut other = spilling.connect();
    let window = "SELECT i, row_number() OVER w AS r, sum(i) OVER w AS q
        FROM (SELECT i * 7919 % 1000003 AS i FROM range(1000003) r(i)) WINDOW w AS (PARTITION BY i >= 5 ORDER BY i)";
    let sql = format!("SELECT count(*), sum(r * (i % 1000)), max(q) FROM ({window})");
    let expected = rows(&mut connection, &sql);
    connection.query("SET memory_limit = '20MB'").unwrap();
    for threads in [1, 4] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        assert_eq!(rows(&mut connection, &sql), expected, "{threads} threads");
        assert_eq!(spilling.files(), 0);
        let (mut most, mut sorted, mut calls) = (0, 0, 0);
        connection
            .query_stream(window, |item| {
                if matches!(item, StreamItem::Chunk(_)) {
                    calls += 1;
                    if calls % 50 == 1 {
                        most = most.max(held(&mut other).0);
                        sorted = sorted.max(sorted_in_files(&mut other));
                    }
                }
                Ok(())
            })
            .unwrap();
        assert!(sorted > 5 << 20, "{threads} threads: {sorted} bytes sorted in files");
        assert!(most < 10_000_000, "{threads} threads: {most} bytes in memory");
        assert_eq!((held(&mut other), spilling.files()), ((0, 0), 0), "{threads} threads");
    }
}

/// With `temp_file_encryption`, no text of the rows is in the files.
#[test]
fn encrypted_files_give_the_rows_back() {
    let spilling = Spilling::new("encrypted");
    let mut connection = spilling.connect();
    connection.query(TABLE).unwrap();
    let sql = "SELECT i, s, row_number() OVER (PARTITION BY k ORDER BY o) FROM t";
    let mut expected = rows(&mut connection, sql);
    expected.sort();
    connection.query("SET memory_limit = '8MB'").unwrap();
    // one thread reads the files one after another, and waits once a few chunks are not read yet: most files are still there
    // when the first chunk comes. Several may have read them all by then, if the one with the first rows is slow
    connection.query("SET threads = 1").unwrap();
    for encrypted in [false, true] {
        connection
            .query(&format!("SET temp_file_encryption = {encrypted}"))
            .unwrap();
        let (mut plain, mut files, mut answer) = (false, 0, Vec::new());
        connection
            .query_stream(sql, |item| {
                let StreamItem::Chunk(chunk) = item else {
                    return Ok(());
                };
                if files == 0 {
                    for file in std::fs::read_dir(&spilling.directory).unwrap().flatten() {
                        files += 1;
                        let bytes = std::fs::read(file.path()).unwrap_or_default();
                        plain |= bytes.windows(11).any(|text| text == b"a text that");
                    }
                }
                for row in 0..chunk.len() {
                    let value = |column: usize| format!("{:?}", chunk.column(column).get_value(row));
                    answer.push((0..3).map(value).collect::<Vec<_>>());
                }
                Ok(())
            })
            .unwrap();
        assert!(files > 0);
        assert_eq!(plain, !encrypted);
        answer.sort();
        assert!(answer == expected, "encrypted {encrypted}");
    }
}

/// Partitions that each fit, but not together, and are too large for a thread's share: they are not all worked on at once.
#[test]
fn large_partitions_take_turns() {
    let spilling = Spilling::new("turns");
    let mut connection = spilling.connect();
    let mut other = spilling.connect();
    let window = "SELECT i, row_number() OVER (PARTITION BY i % 10 ORDER BY i DESC) AS r FROM range(3000000) t(i)";
    let sum = format!("SELECT count(*), sum(r * (i % 1000)), min(r), max(r) FROM ({window})");
    // rows with equal keys, of which the first in the input comes first
    let ties = sum.replace("ORDER BY i DESC", "ORDER BY i % 7");
    assert!(ties != sum);
    let expected = rows(&mut connection, &sum);
    let expected_ties = rows(&mut connection, &ties);
    // half of the limit has room for two or three of the ten, each with 300,000 rows
    connection.query("SET memory_limit = '100MB'").unwrap();
    for threads in [1, 8] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        assert_eq!(rows(&mut connection, &sum), expected, "{threads} threads");
        assert_eq!(rows(&mut connection, &ties), expected_ties, "{threads} threads");
        let mut orders = Vec::new();
        for _ in 0..2 {
            let mut order = Vec::new();
            let done = AtomicBool::new(false);
            // looked at from beside the query: its rows may all wait for the reader before that has the first
            let most = std::thread::scope(|scope| {
                let looks = scope.spawn(|| {
                    // since the files grew last: before that, rows gather up to the limit
                    let (mut most, mut files) = (0, 0);
                    while !done.load(Ordering::Relaxed) {
                        let (memory, written) = held(&mut other);
                        if written > files {
                            (most, files) = (0, written);
                        } else {
                            most = most.max(memory);
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    most
                });
                let result = connection.query_stream(window, |item| {
                    if let StreamItem::Chunk(chunk) = item {
                        order.push(format!("{:?}", chunk.column(0).get_value(0)));
                    }
                    Ok(())
                });
                done.store(true, Ordering::Relaxed);
                result.unwrap();
                looks.join().unwrap()
            });
            assert!(
                (1..60_000_000).contains(&most),
                "{threads} threads: {most} bytes in memory"
            );
            orders.push(order);
        }
        assert!(orders[0] == orders[1], "{threads} threads: the order of the rows");
        assert_eq!((held(&mut other), spilling.files()), ((0, 0), 0), "{threads} threads");
    }
}

/// Windows over other orders in one query, each with files of its own, and long texts in rows that wait and as the least
/// value so far; nothing is left when a LIMIT ends the query early.
#[test]
fn long_texts_and_several_orders() {
    let spilling = Spilling::new("long");
    let mut connection = spilling.connect();
    let mut other = spilling.connect();
    connection
        .query(
            "CREATE TABLE t AS SELECT i, i * 7919 % 20011 AS k, repeat('a long text ' || i * 31 % 9973 || ' ', 40) AS s
            FROM range(20000) r(i)",
        )
        .unwrap();
    let windows =
        "SELECT i, s, min(s) OVER (ORDER BY i), first_value(s) OVER (ORDER BY k), lag(s, 3) OVER (ORDER BY k DESC),
        max(s) OVER (ORDER BY i % 2), sum(i) OVER (ORDER BY i % 2, k), row_number() OVER (ORDER BY s) FROM t";
    same_past_the_limit(&spilling, &mut connection, windows);
    connection.query("SET debug_force_external = false").unwrap();
    connection.query("SET memory_limit = '8MB'").unwrap();
    for sql in [windows, "SELECT i, s, max(s) OVER (ORDER BY i % 1) FROM t"] {
        for threads in [1, 8] {
            connection.query(&format!("SET threads = {threads}")).unwrap();
            assert_eq!(rows(&mut connection, &format!("{sql} LIMIT 10")).len(), 10);
            assert_eq!((held(&mut other), spilling.files()), ((0, 0), 0), "{sql}");
        }
    }
}
