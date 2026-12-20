//! A GROUP BY on threads of rows in the order of their group keeps the groups of each thread's table as a run, and
//! puts runs that share no group together without looking any group up. Its groups are those of one thread: for
//! runs apart from each other, for a group whose rows two threads read, for runs that overlap (which go into
//! partitions as the groups of any table do), and for rows partly in order.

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

const ROWS: usize = 2_000_000;

/// The group of row `i`, and how many groups the rows have.
const KEYS: &[(&str, usize)] = &[
    // in order, four rows a group: threads read stretches apart from each other, and some groups in two parts
    ("i // 4", ROWS / 4),
    // in order, a group a row
    ("i", ROWS),
    // in order twice over: the runs of the second half are the groups of the first
    ("(i % 1000000) // 2", 500_000),
    // in order, then not: tables with groups looked up after runs
    (
        "CASE WHEN i < 1200000 THEN i // 3 ELSE (hash(i) % 400000)::BIGINT END",
        400_000,
    ),
    // going down: no run at all
    ("(2000000 - i) // 4", ROWS / 4 + 1),
];

#[test]
fn groups_in_the_order_of_their_key_are_those_of_one_thread() {
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    for &(key, groups) in KEYS {
        run(
            &mut c,
            &format!("CREATE OR REPLACE TABLE t AS SELECT {key} AS k, i AS v FROM range({ROWS}) r(i)"),
        );
        let query = "SELECT count(*), sum(c), sum(total), sum(hash(k, c, total, low, high, mean, sevenths, text)) FROM \
                     (SELECT k, count(*) AS c, sum(v) AS total, min(v) AS low, max(v) AS high, \
                     avg(v::DOUBLE) AS mean, sum(CASE WHEN v % 7 > 0 THEN v END) AS sevenths, max(v::VARCHAR) AS text \
                     FROM t GROUP BY k)";
        // those whose states all wait packed, which the text's don't
        let packed = "SELECT count(*), sum(c), sum(total), sum(hash(k, c, total, low, high, mean)) FROM (SELECT k, \
                      count(*) AS c, sum(v) AS total, min(v) AS low, max(v) AS high, avg(v::DOUBLE) AS mean \
                      FROM t GROUP BY k)";
        run(&mut c, "SET threads = 1");
        let serial = one(&mut c, query);
        let serial_packed = one(&mut c, packed);
        assert_eq!(serial[0], groups.to_string(), "{key}");
        assert_eq!(serial[1], ROWS.to_string(), "{key}");
        for threads in [2, 8] {
            run(&mut c, &format!("SET threads = {threads}"));
            assert_eq!(one(&mut c, query), serial, "{key} on {threads} threads");
            assert_eq!(one(&mut c, packed), serial_packed, "{key} on {threads} threads");
        }
    }
}

/// More than a million rows a thread, each of a group of its own, after which a thread no longer looks its rows up: in
/// order, where it never did, and in no order.
#[test]
fn groups_of_a_row_each_past_a_million_a_thread() {
    const ROWS: i128 = 5_000_000;
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    run(
        &mut c,
        &format!("CREATE TABLE t AS SELECT i, (i * 7919) % {ROWS} AS k, i % 1000 AS v FROM range({ROWS}) r(i)"),
    );
    run(&mut c, "SET threads = 4");
    for key in ["i", "k"] {
        let query = format!(
            "SELECT count(*), count(DISTINCT g), sum(g), sum(c), sum(total), sum(low), max(high) FROM \
             (SELECT {key} AS g, count(*) AS c, sum(v) AS total, min(v) AS low, max(v) AS high FROM t GROUP BY g)"
        );
        let keys = ROWS * (ROWS - 1) / 2;
        let values = ROWS / 1000 * (999 * 1000 / 2);
        let expected = [ROWS, ROWS, keys, ROWS, values, values, 999].map(|value| value.to_string());
        assert_eq!(one(&mut c, &query), expected, "{key}");
    }
}
