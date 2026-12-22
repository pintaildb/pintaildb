//! UNION ALL over Parquet files of one row group: the columns nothing reads are not read, the branches run side by side
//! below an aggregate, and a text that a filter and the query cast is converted once. The results are those of the same
//! rows in a table, and of the reader that does none of it.

use pintaildb::{Connection, Database, ErrorKind};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

fn rows(conn: &mut Connection, sql: &str) -> Vec<String> {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let (rows, columns) = (result.row_count(), result.column_count());
    (0..rows)
        .map(|row| {
            let values: Vec<String> = (0..columns)
                .map(|column| {
                    let value = result.try_value(column, row).unwrap();
                    value.try_to_string().unwrap_or_else(|_| "NULL".to_string())
                })
                .collect();
            values.join("|")
        })
        .collect()
}

/// A folder of its own for the files of a test, gone with it.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("pintaildb-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn file(&self, name: &str) -> String {
        self.0.join(name).display().to_string()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Files `a` and `b` of one large row group each, and `c` of a few small ones, with a text of a timestamp (NULL in some
/// rows), another that nothing reads, which is no timestamp, and numbers; and their rows in the table `stored`.
fn connect(folder: &Folder) -> (Connection, String) {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    let files = [("a", 200_000, 1_000_000), ("b", 150_000, 30_000), ("c", 20_000, 5000)];
    let mut branches = Vec::new();
    let mut stored = Vec::new();
    for (at, (name, count, group)) in files.into_iter().enumerate() {
        let file = folder.file(&format!("{name}.parquet"));
        let seconds = 100 + at * 37;
        conn.query(&format!(
            "COPY (SELECT CASE WHEN i % 1000 <> 7 THEN strftime(TIMESTAMP '2009-01-01' + INTERVAL (i * {seconds}) SECOND, \
             '%Y-%m-%d %H:%M:%S') END AS ts, 'no time ' || i AS other, i % 13 AS k, i * 0.25::DOUBLE AS d \
             FROM range({count}) r(i)) TO '{file}' (FORMAT parquet, ROW_GROUP_SIZE {group})"
        ))
        .unwrap();
        branches.push(format!(
            "SELECT ts::TIMESTAMP AS t, other, k, d, '{name}' AS f FROM '{file}'"
        ));
        stored.push(format!(
            "SELECT CASE WHEN i % 1000 <> 7 THEN TIMESTAMP '2009-01-01' + INTERVAL (i * {seconds}) SECOND END AS t, \
             'no time ' || i AS other, i % 13 AS k, i * 0.25::DOUBLE AS d, '{name}' AS f FROM range({count}) r(i)"
        ));
    }
    conn.query(&format!("CREATE TABLE stored AS {}", stored.join(" UNION ALL ")))
        .unwrap();
    (conn, format!("({})", branches.join(" UNION ALL ")))
}

const RANGES: [&str; 5] = [
    // all rows, a part of some files, a few rows, none
    "t >= '2009-01-01' AND t < '2027-01-01'",
    "t >= '2009-03-05 12:00:00' AND t < '2009-06-01'",
    "t >= '2009-02-01' AND t < '2009-02-01 00:30:00'",
    "t > '2030-01-01' AND t < '2031-01-01'",
    // with a filter on another column, before and after
    "k > 10 AND t >= '2009-02-01' AND t < '2009-08-01' AND d < 20000",
];

#[test]
fn results_are_those_of_the_stored_rows() {
    let folder = Folder::new("union-branches");
    let (mut conn, union) = connect(&folder);
    for threads in [1, 4] {
        conn.query(&format!("SET threads = {threads}")).unwrap();
        for native in [true, false] {
            conn.query(&format!("SET parquet_native_decoder = {native}")).unwrap();
            for range in RANGES {
                for query in [
                    format!(
                        "SELECT date_trunc('month', t), count(*), sum(k), max(d) FROM {{t}} WHERE {range} GROUP BY 1 ORDER BY 1"
                    ),
                    format!("SELECT count(*) FROM {{t}} WHERE {range}"),
                    format!("SELECT min(t), max(t), count(t), min(f), sum(d) FROM {{t}} WHERE {range}"),
                    format!("SELECT f, t, k FROM {{t}} WHERE {range} ORDER BY t, f LIMIT 20"),
                    format!(
                        "SELECT md5(string_agg(t::VARCHAR || k, ',' ORDER BY t, f, k)) FROM {{t}} WHERE {range} AND d < 3000"
                    ),
                    format!("SELECT count(DISTINCT t), count(DISTINCT k) FROM {{t}} WHERE {range}"),
                ] {
                    let expected = rows(&mut conn, &query.replace("{t}", "stored"));
                    let got = rows(&mut conn, &query.replace("{t}", &union));
                    assert_eq!(got, expected, "{threads} threads, native {native}: {query}");
                }
            }
        }
    }
}

/// One file without a union: the text read as it is too, other casts of it, TRY_CAST, and casts in an aggregate.
#[test]
fn casts_that_filters_share() {
    let folder = Folder::new("shared-casts");
    let (mut conn, _) = connect(&folder);
    let file = format!("'{}'", folder.file("a.parquet"));
    let all = "ts::TIMESTAMP >= '2009-02-01' AND ts::TIMESTAMP < '2009-04-01'";
    for query in [
        format!("SELECT count(*), min(ts), max(ts::TIMESTAMP), min(ts::TIMESTAMP)::VARCHAR FROM {file} WHERE {all}"),
        format!("SELECT ts::DATE, count(*), min(ts::TIMESTAMP) FROM {file} WHERE {all} GROUP BY 1 ORDER BY 1 LIMIT 9"),
        format!("SELECT TRY_CAST(ts AS TIMESTAMP), ts::TIMESTAMP, ts FROM {file} WHERE {all} ORDER BY 3 LIMIT 9"),
        format!(
            "SELECT ts::TIMESTAMP AS x, ts::TIMESTAMP + INTERVAL 1 DAY, k FROM {file} WHERE {all} AND k = 3 ORDER BY x LIMIT 9"
        ),
        format!(
            "SELECT count(*), max(TRY_CAST(other AS TIMESTAMP)) FROM {file} WHERE TRY_CAST(other AS TIMESTAMP) IS NULL AND k = 1"
        ),
        format!("SELECT count(*) FROM {file} WHERE {all} AND length(ts) = 19 AND ts > '2009-02-03'"),
        format!("SELECT sum(k) FILTER (ts::TIMESTAMP > '2009-03-01'), count(*) FROM {file} WHERE {all}"),
        format!("SELECT count(*) FROM {file} WHERE ts::TIMESTAMP IS NULL OR ts::TIMESTAMP > '2009-08-01'"),
    ] {
        conn.query("SET parquet_native_decoder = false").unwrap();
        let expected = rows(&mut conn, &query);
        conn.query("SET parquet_native_decoder = true").unwrap();
        assert_eq!(rows(&mut conn, &query), expected, "{query}");
        assert!(!expected.is_empty(), "{query}");
    }
}

/// A text that does not cast is an error where the filter or the query casts it, and none where a filter before it
/// leaves its row out.
#[test]
fn texts_that_do_not_cast() {
    let folder = Folder::new("bad-casts");
    let (mut conn, union) = connect(&folder);
    let bad = union.replacen("ts::TIMESTAMP", "other::TIMESTAMP", 1);
    for threads in [1, 4] {
        conn.query(&format!("SET threads = {threads}")).unwrap();
        for sql in [
            format!(
                "SELECT date_trunc('month', t), count(*) FROM {bad} WHERE t >= '2009-01-01' AND t < '2027-01-01' GROUP BY 1"
            ),
            format!("SELECT max(t) FROM {bad}"),
        ] {
            let error = conn.query(&sql).map(|_| ()).expect_err(&sql);
            assert!(error.to_string().contains("no time"), "{error}");
        }
        // nothing reads the column that does not cast
        assert_eq!(
            rows(&mut conn, &format!("SELECT count(*), sum(k) FROM {bad}")),
            rows(&mut conn, "SELECT count(*), sum(k) FROM stored")
        );
    }
}

#[test]
fn columns_nothing_reads_are_not_read() {
    let folder = Folder::new("unread-columns");
    let (mut conn, union) = connect(&folder);
    let plan = rows(
        &mut conn,
        &format!("EXPLAIN SELECT k, count(*) FROM {union} GROUP BY k"),
    )
    .join("\n");
    assert!(!plan.contains("other") && !plan.contains("TIMESTAMP"), "{plan}");
    let table = "SELECT other, k, d FROM stored";
    for (query, expected) in [
        (
            "SELECT sum(d), sum(d) + count(*) FROM {t}",
            "SELECT 2 * sum(d), 2 * sum(d) + 2 * count(*) FROM stored",
        ),
        ("SELECT count(*) FROM {t}", "SELECT 2 * count(*) FROM stored"),
        // a UNION compares all of its columns
        (
            "SELECT count(k) FROM (SELECT k, f FROM stored UNION SELECT k, f || 'x' FROM stored)",
            "SELECT 6 * count(DISTINCT k) FROM stored",
        ),
        (
            "SELECT count(k) FROM (SELECT k, d FROM stored EXCEPT SELECT k, d + 0.5 FROM stored WHERE d < 0)",
            "SELECT count(*) FROM (SELECT DISTINCT k, d FROM stored)",
        ),
        (
            "SELECT count(k) FROM (SELECT k, d FROM stored INTERSECT SELECT k, d FROM stored WHERE d < 9)",
            "SELECT count(*) FROM (SELECT DISTINCT k, d FROM stored WHERE d < 9)",
        ),
        // a column that one branch's filter alone reads, and branches of other types
        (
            "SELECT sum(k) FROM (SELECT k, d, other FROM stored WHERE d < 100 UNION ALL SELECT k, d, other FROM stored WHERE other = 'no time 7')",
            "SELECT sum(k) FILTER (d < 100) + sum(k) FILTER (other = 'no time 7') FROM stored",
        ),
        (
            "SELECT sum(x) FROM (SELECT k::TINYINT AS x, f FROM stored UNION ALL SELECT k::VARCHAR::BIGINT, f FROM stored UNION ALL SELECT 0.5, 'z')",
            "SELECT 2 * sum(k) + 0.5 FROM stored",
        ),
        // a subquery that reads the columns of the rows around it
        (
            "SELECT count(*) FROM {t} u WHERE EXISTS (SELECT 1 FROM range(5) r(i) WHERE i = u.k)",
            "SELECT 2 * count(*) FROM stored WHERE k < 5",
        ),
        (
            "SELECT d FROM {t} ORDER BY k, d DESC LIMIT 1",
            "SELECT max(d) FROM stored WHERE k = 0",
        ),
        (
            "WITH u AS MATERIALIZED (SELECT * FROM {t}) SELECT sum(a.k) FROM u a WHERE a.d = 1",
            "SELECT 2 * sum(k) FROM stored WHERE d = 1",
        ),
    ] {
        let query = query.replace("{t}", &format!("({table} UNION ALL {table})"));
        let (got, expected) = (rows(&mut conn, &query), rows(&mut conn, expected));
        assert_eq!(got, expected, "{query}");
    }
}

/// Aggregates that see the rows in order get them in the order of the branches, and a LIMIT those of the first.
#[test]
fn rows_keep_the_order_of_the_branches() {
    let folder = Folder::new("branch-order");
    let (mut conn, union) = connect(&folder);
    for threads in [1, 4] {
        conn.query(&format!("SET threads = {threads}")).unwrap();
        for query in [
            "SELECT first(d), last(d), first(f), last(f) FROM {t}",
            "SELECT f, first(d), last(d) FROM {t} GROUP BY f ORDER BY f",
            "SELECT md5(string_agg(d::VARCHAR, ',')), md5(list(k)::VARCHAR) FROM {t} WHERE d % 100 = 0",
            "SELECT count(*), sum(d), min(f), max(f) FROM (SELECT d, f FROM {t} LIMIT 210000)",
            "SELECT d, f FROM {t} LIMIT 5 OFFSET 199998",
        ] {
            let expected = rows(&mut conn, &query.replace("{t}", "stored"));
            assert_eq!(
                rows(&mut conn, &query.replace("{t}", &union)),
                expected,
                "{threads} threads: {query}"
            );
        }
    }
}

/// More groups than the memory limit has room for, from branches that run at once.
#[test]
fn branches_within_a_memory_limit() {
    let folder = Folder::new("branch-memory");
    let (mut conn, union) = connect(&folder);
    conn.query("SET threads = 4").unwrap();
    let query =
        "SELECT count(*), sum(n), sum(s) FROM (SELECT other, f, count(*) AS n, sum(k) AS s FROM {t} GROUP BY other, f)";
    let expected = rows(&mut conn, &query.replace("{t}", "stored"));
    assert!(expected[0].starts_with("370000|370000|"), "{expected:?}");
    conn.query("DROP TABLE stored").unwrap();
    conn.query("SET memory_limit = '100MB'").unwrap();
    assert_eq!(rows(&mut conn, &query.replace("{t}", &union)), expected);
}

/// An error in one branch, whichever, ends the query while the others run, and so does an interrupt.
#[test]
fn errors_and_interrupts_while_other_branches_run() {
    let folder = Folder::new("branch-errors");
    let (mut conn, _) = connect(&folder);
    conn.query("SET threads = 4").unwrap();
    let (a, b) = (folder.file("a.parquet"), folder.file("b.parquet"));
    let good = |file: &str| format!("SELECT k, d FROM '{file}'");
    let bad = format!("SELECT CASE WHEN d = 25000 THEN error('branch failed') ELSE k END, d FROM '{b}'");
    for branches in [
        [bad.clone(), good(&a), good(&b)],
        [good(&a), bad.clone(), good(&b)],
        [good(&a), good(&b), bad],
    ] {
        let sql = format!("SELECT k, sum(d) FROM ({}) GROUP BY k", branches.join(" UNION ALL "));
        for _ in 0..5 {
            let error = conn.query(&sql).map(|_| ()).expect_err(&sql);
            assert!(error.to_string().contains("branch failed"), "{error}");
        }
        assert_eq!(rows(&mut conn, "SELECT count(*) FROM stored"), ["370000"]);
    }
    // each branch long enough to be interrupted while the others run
    conn.query("SET max_execution_time = 30000").unwrap();
    let long = |file: &str| format!("SELECT x.k, x.d FROM '{file}' x, range(20000) r(i) WHERE hash(x.d, i) = 1");
    let sql = format!("SELECT k, sum(d) FROM ({} UNION ALL {}) GROUP BY k", long(&a), long(&b));
    let handle = conn.interrupt_handle();
    let (send, done) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        send.send(conn.query(&sql).map(|_| ())).unwrap();
        conn
    });
    let result = loop {
        match done.recv_timeout(Duration::from_millis(50)) {
            Ok(result) => break result,
            Err(mpsc::RecvTimeoutError::Timeout) => handle.interrupt(),
            Err(mpsc::RecvTimeoutError::Disconnected) => panic!("the query thread panicked"),
        }
    };
    assert_eq!(
        result.expect_err("the query was interrupted").kind,
        ErrorKind::Interrupt
    );
    let mut conn = worker.join().unwrap();
    assert_eq!(rows(&mut conn, "SELECT 42"), ["42"]);
}

/// Texts that cast but for the rows another filter leaves out: the same result, or an error, as without the reader that
/// casts each text once.
#[test]
fn casts_that_fail_for_rows_a_filter_drops() {
    let folder = Folder::new("dropped-casts");
    let (mut conn, _) = connect(&folder);
    let file = folder.file("mixed.parquet");
    conn.query(&format!(
        "COPY (SELECT i % 4 AS k, CASE WHEN i % 4 = 0 THEN 'bad ' || i ELSE strftime(TIMESTAMP '2009-01-01' + INTERVAL (i) MINUTE, \
         '%Y-%m-%d %H:%M:%S') END AS txt, i AS v FROM range(150000) r(i)) TO '{file}'"
    ))
    .unwrap();
    let range = "txt::TIMESTAMP >= '2009-01-20' AND txt::TIMESTAMP < '2009-03-01'";
    let run = |conn: &mut Connection, sql: &str| match conn.query(sql) {
        Ok(_) => Ok(rows(conn, sql)),
        Err(error) => Err(error.kind),
    };
    let mut passed = 0;
    for filter in [
        format!("k > 0 AND {range}"),
        format!("{range} AND k > 0"),
        format!("txt LIKE '2009%' AND {range}"),
        format!("{range} AND v % 4 <> 0"),
        format!("{range} AND v > 140000"),
        range.to_string(),
        range.replace("txt::TIMESTAMP", "TRY_CAST(txt AS TIMESTAMP)"),
    ] {
        let cast = if filter.contains("TRY_CAST") {
            "TRY_CAST(txt AS TIMESTAMP)"
        } else {
            "txt::TIMESTAMP"
        };
        let sql = format!("SELECT count(*), min({cast}), max({cast}), sum(v) FROM '{file}' WHERE {filter}");
        conn.query("SET parquet_native_decoder = false").unwrap();
        let expected = run(&mut conn, &sql);
        conn.query("SET parquet_native_decoder = true").unwrap();
        assert_eq!(run(&mut conn, &sql), expected, "{sql}");
        passed += usize::from(expected.is_ok());
    }
    // some of them do run
    assert!(passed >= 2, "{passed}");
}

/// Branches that have no rows: a file without any, one whose files a filter leaves out, and a filter that is never
/// true; and one file in several branches.
#[test]
fn empty_branches_and_one_file_twice() {
    let folder = Folder::new("empty-branches");
    let (mut conn, union) = connect(&folder);
    let (a, none) = (folder.file("a.parquet"), folder.file("none.parquet"));
    conn.query(&format!("COPY (SELECT * FROM '{a}' WHERE false) TO '{none}'"))
        .unwrap();
    let columns = "ts::TIMESTAMP AS t, other, k, d, 'a' AS f";
    let empty = [
        format!("SELECT {columns} FROM '{none}'"),
        format!("SELECT {columns} FROM read_parquet('{a}', filename = true) WHERE filename = 'another'"),
        format!("SELECT {columns} FROM '{a}' WHERE k > 100"),
    ];
    for threads in [1, 4] {
        conn.query(&format!("SET threads = {threads}")).unwrap();
        for query in [
            "SELECT count(*), sum(d), min(t), max(t) FROM {t} WHERE t >= '2009-01-01' AND t < '2027-01-01'",
            "SELECT k, count(*) FROM {t} GROUP BY k ORDER BY k",
        ] {
            let expected = rows(&mut conn, &query.replace("{t}", "stored"));
            let all = format!(
                "({} UNION ALL SELECT * FROM {union} UNION ALL {})",
                empty[0],
                empty[1..].join(" UNION ALL ")
            );
            assert_eq!(
                rows(&mut conn, &query.replace("{t}", &all)),
                expected,
                "{threads} threads: {query}"
            );
            let got = rows(
                &mut conn,
                &query.replace("{t}", &format!("({})", empty.join(" UNION ALL "))),
            );
            let expected = rows(&mut conn, &query.replace("{t}", "(SELECT * FROM stored WHERE false)"));
            assert_eq!(got, expected, "{threads} threads, no rows: {query}");
            let twice = format!("(SELECT {columns} FROM '{a}' UNION ALL SELECT {columns} FROM '{a}')");
            let expected = rows(
                &mut conn,
                &query.replace("{t}", "(SELECT x.* FROM stored x, range(2) WHERE f = 'a')"),
            );
            assert_eq!(
                rows(&mut conn, &query.replace("{t}", &twice)),
                expected,
                "{threads} threads, twice: {query}"
            );
        }
    }
}
