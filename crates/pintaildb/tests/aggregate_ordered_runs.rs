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
                     avg(v::DOUBLE) AS mean, sum(CASE WHEN v % 7 > 0 THEN v END) AS some, max(v::VARCHAR) AS text \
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
