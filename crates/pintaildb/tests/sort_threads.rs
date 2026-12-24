//! ORDER BY on several threads gives what it gives on one: rows with equal keys in the order they came in, also when
//! the rows do not fit in memory.

use pintaildb::{Connection, Database};

/// More than the sorted rows a thread reads at a time, so that several threads read them.
const ROWS: i64 = 400_000;

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn numbers(connection: &mut Connection, sql: &str) -> Vec<Option<i64>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| result.value(0, row).as_i128().map(|number| number as i64))
        .collect()
}

fn text(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.value(0, 0).try_to_string().unwrap()
}

/// A table of `ROWS` rows: `i` counts them, `k` has 997 values and NULLs, `s` a few long strings.
fn connect() -> Connection {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    run(
        &mut connection,
        &format!(
            "CREATE TABLE t AS SELECT i, CASE WHEN i % 1000 = 0 THEN NULL ELSE (i * 7919) % 997 END::INTEGER AS k,
             'a string that is longer than a key has room for ' || (i % 13) AS s, [i, i + 1] AS l
             FROM range({ROWS}) r(i)"
        ),
    );
    connection
}

fn key(i: i64) -> Option<i64> {
    (i % 1000 != 0).then_some((i * 7919) % 997)
}

/// `i` of the rows by `k`, NULLs last, then by `i`.
fn by_key() -> Vec<Option<i64>> {
    let mut rows: Vec<i64> = (0..ROWS).collect();
    rows.sort_by_key(|&i| (key(i).is_none(), key(i)));
    rows.into_iter().map(Some).collect()
}

/// `i` of the rows by `s`, last first, then by `i`.
fn by_text() -> Vec<Option<i64>> {
    let mut rows: Vec<i64> = (0..ROWS).collect();
    rows.sort_by_key(|&i| std::cmp::Reverse((i % 13).to_string()));
    rows.into_iter().map(Some).collect()
}

#[test]
fn ties_keep_the_order_of_the_input() {
    let mut connection = connect();
    for threads in [1, 3, 8] {
        run(&mut connection, &format!("SET threads = {threads}"));
        assert!(numbers(&mut connection, "SELECT i FROM t ORDER BY k NULLS LAST") == by_key());
        assert!(numbers(&mut connection, "SELECT i FROM t ORDER BY s DESC") == by_text());
        // every column is of the same row
        let wrong = "SELECT count(*) FROM (FROM t ORDER BY s, k) WHERE l != [i, i + 1]
                     OR s != 'a string that is longer than a key has room for ' || (i % 13)
                     OR k IS DISTINCT FROM CASE WHEN i % 1000 = 0 THEN NULL ELSE (i * 7919) % 997 END";
        assert_eq!(text(&mut connection, wrong), "0");
    }
}

#[test]
fn rows_past_the_memory_limit_come_in_the_same_order() {
    let mut connection = connect();
    run(
        &mut connection,
        "CREATE TABLE wide AS SELECT i, k, s, s || i AS s2, s || (i + 1) AS s3 FROM t",
    );
    let directory = std::env::temp_dir().join(format!("pintail-sort-threads-{}", std::process::id()));
    run(
        &mut connection,
        &format!("SET temp_directory = '{}'", directory.display()),
    );
    // the limit is for the sort: the table is in memory already
    let held = numbers(
        &mut connection,
        "SELECT sum(memory_usage_bytes)::BIGINT FROM pintaildb_memory()",
    )[0]
    .unwrap_or(0);
    run(
        &mut connection,
        &format!("SET memory_limit = '{}B'", held + 24 * 1024 * 1024),
    );
    for threads in [1, 3, 8] {
        run(&mut connection, &format!("SET threads = {threads}"));
        let sorted =
            "SELECT i FROM (SELECT i, s2, s3, k FROM wide ORDER BY k NULLS LAST) WHERE length(s2) + length(s3) > 0";
        assert!(numbers(&mut connection, sorted) == by_key(), "{threads} threads");
        run(&mut connection, &format!("CREATE OR REPLACE TABLE saved AS {sorted}"));
        assert!(
            numbers(&mut connection, "SELECT i FROM saved") == by_key(),
            "saved on {threads} threads"
        );
        let mut twice = by_key();
        twice.extend(by_key());
        let branches = format!("SELECT i FROM ({sorted}) UNION ALL SELECT i FROM ({sorted})");
        assert!(
            numbers(&mut connection, &branches) == twice,
            "{threads} threads, two sorts"
        );
    }
    let _ = std::fs::remove_dir_all(directory);
    // the rows did go to files: with nowhere to put them there is no room
    run(&mut connection, "SET temp_directory = ''");
    assert!(connection.query("SELECT i, s2, s3 FROM wide ORDER BY k").is_err());
}

#[test]
fn what_reads_sorted_rows_sees_their_order() {
    let mut connection = connect();
    let queries = [
        "SELECT first(i) FROM (FROM t ORDER BY k DESC NULLS LAST, i)",
        "SELECT last(i) FROM (FROM t ORDER BY k DESC NULLS LAST, i)",
        "SELECT md5(list(i)::VARCHAR) FROM (FROM t ORDER BY k, i)",
        "SELECT md5(string_agg(i, ',')) FROM (FROM t ORDER BY s, k, i)",
        "SELECT sum(i * n) FROM (SELECT i, row_number() OVER () AS n FROM (FROM t ORDER BY k, i))",
        "SELECT sum(i) FROM (SELECT i FROM (FROM t ORDER BY k, i) LIMIT 1000 OFFSET 150000)",
        "SELECT arg_min(i, 0) FROM (FROM t ORDER BY k, i DESC)",
    ];
    run(&mut connection, "SET threads = 1");
    let expected: Vec<String> = queries.iter().map(|sql| text(&mut connection, sql)).collect();
    run(&mut connection, "SET threads = 8");
    for (sql, expected) in queries.iter().zip(expected) {
        assert_eq!(text(&mut connection, sql), expected, "{sql}");
    }
    run(&mut connection, "CREATE TABLE sorted AS FROM t ORDER BY k NULLS LAST");
    assert!(numbers(&mut connection, "SELECT i FROM sorted") == by_key());
}

#[test]
fn rows_a_join_finds_no_match_for_are_sorted_too() {
    let mut connection = connect();
    for threads in [1, 8] {
        run(&mut connection, &format!("SET threads = {threads}"));
        let joined = numbers(
            &mut connection,
            &format!(
                "SELECT coalesce(a.i, b.j) FROM t a FULL JOIN (SELECT i + {ROWS} // 2 AS j FROM range({ROWS}) r(i)) b
                 ON a.i = b.j ORDER BY 1 DESC"
            ),
        );
        assert!(joined == (0..ROWS + ROWS / 2).rev().map(Some).collect::<Vec<_>>());
    }
}

#[test]
fn an_error_in_the_input_ends_the_sort() {
    let mut connection = connect();
    run(&mut connection, "SET threads = 8");
    let error = connection
        .query(
            "SELECT * FROM (SELECT i, (CASE WHEN i = 333333 THEN 'x' ELSE '1' END)::INTEGER AS n FROM t) ORDER BY n, i",
        )
        .expect_err("a text that is no number");
    assert!(error.to_string().contains("Could not convert string 'x'"), "{error}");
    assert_eq!(
        numbers(&mut connection, "SELECT i FROM t ORDER BY i DESC LIMIT 1"),
        [Some(ROWS - 1)]
    );
}
