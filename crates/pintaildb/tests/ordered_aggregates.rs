//! Aggregates with ORDER BY give what they do over rows that come in that order, on any number of threads: rows of equal
//! keys go in as they came.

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

/// `count` rows in groups `g` of very different sizes; `k`, `t`, `d` have equal values and NULLs.
fn connection(count: usize) -> Connection {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    c.query("SET threads = 1").unwrap();
    c.query(&format!(
        "CREATE TABLE t AS SELECT i, CASE WHEN i % 3 = 0 THEN 0 ELSE (i * 7919) % 5000 END AS g, \
         CASE WHEN i % 17 > 0 THEN (i * 104729) % 1000 - 500 END AS k, \
         CASE WHEN i % 13 > 0 THEN 'a longer text with number ' || ((i * 31) % 400) END AS t, \
         ((i * 37) % 101)::DOUBLE / 4 AS d FROM range({count}) r(i)"
    ))
    .unwrap();
    c
}

const ORDERS: &[&str] = &["k", "k DESC NULLS LAST", "t", "t DESC, k", "d, t", "i DESC", "i"];

/// (`first` and `last` are not here: they become `arg_min` and `arg_max` by the key, and threads may give any row of equal
/// keys)
const AGGREGATES: &[&str] = &[
    "list(i%)",
    "string_agg(i::VARCHAR, ','%)",
    "arg_max(i, d%)",
    "lttb(i::DOUBLE, d, 5%)",
    "sum(k%)",
    "count(t%)",
    "avg(d%)",
    "min(t%)",
    "list(i%) FILTER (i % 2 = 0)",
];

/// Makes `sorted`, the rows of `t` in `order`, those of equal keys as they are there: a subquery would lose its ORDER BY
/// under a GROUP BY.
fn sort(c: &mut Connection, order: &str) {
    c.query("SET threads = 1").unwrap();
    c.query(&format!(
        "CREATE OR REPLACE TABLE sorted AS SELECT * FROM t ORDER BY {order}, i"
    ))
    .unwrap();
}

/// The aggregates in `order`, and those over `sorted`.
fn queries(order: &str, groups: &str) -> (String, String) {
    let of = |clause: &str| -> String {
        let aggregates: Vec<String> = AGGREGATES
            .iter()
            .map(|a| a.replacen("%)", &format!("{clause})"), 1))
            .collect();
        aggregates.join(", ")
    };
    let (by, comma) = if groups.is_empty() {
        ("", "")
    } else {
        (" GROUP BY g ORDER BY g", ", ")
    };
    (
        format!("SELECT {groups}{comma}{} FROM t{by}", of(&format!(" ORDER BY {order}"))),
        format!("SELECT {groups}{comma}{} FROM sorted{by}", of("")),
    )
}

#[test]
fn threads_give_what_ordered_rows_do() {
    let mut c = connection(150_000);
    for order in ORDERS {
        sort(&mut c, order);
        for groups in ["g", ""] {
            let (ordered, over_rows) = queries(order, groups);
            c.query("SET threads = 1").unwrap();
            let expected = rows(&mut c, &over_rows);
            assert!(rows(&mut c, &ordered) == expected, "{ordered}");
            c.query("SET threads = 8").unwrap();
            assert!(rows(&mut c, &ordered) == expected, "8 threads: {ordered}");
        }
    }
}

#[test]
fn groups_of_any_columns_keep_their_order() {
    let mut c = connection(60_000);
    sort(&mut c, "k DESC");
    for groups in ["t", "t, g % 50", "i % 7", "k, i % 2 = 0", "d", "ROLLUP (i % 5, t)"] {
        let columns = groups.trim_start_matches("ROLLUP (").trim_end_matches(')');
        let query =
            |list: &str, from: &str| format!("SELECT {columns}, {list} FROM {from} GROUP BY {groups} ORDER BY ALL");
        let ordered = query("list(i ORDER BY k DESC), count(*)", "t");
        c.query("SET threads = 1").unwrap();
        let expected = rows(&mut c, &query("list(i), count(*)", "sorted"));
        c.query("SET threads = 4").unwrap();
        assert!(rows(&mut c, &ordered) == expected, "{ordered}");
    }
}

#[test]
fn groups_on_disk_keep_their_order() {
    let mut c = connection(400_000);
    let directory = std::env::temp_dir().join(format!("pintail-ordered-aggregates-{}", std::process::id()));
    c.query(&format!("SET temp_directory = '{}'", directory.display()))
        .unwrap();
    c.query("SET threads = 4").unwrap();
    // groups of numbers, of texts, of both; and beside DISTINCT, where the rows of new groups go to disk
    let queries = [
        ("g", ""),
        ("t", ""),
        ("t, g % 50", ""),
        ("g", ", count(DISTINCT k) AS n"),
    ]
    .map(|(groups, more)| {
        format!(
            "SELECT count(*), sum(hash(x)) FROM (SELECT {groups}, list(i ORDER BY k) AS l, \
             string_agg(t, ',' ORDER BY d, k) AS s{more} FROM t WHERE g > 0 GROUP BY {groups}) x"
        )
    });
    let expected = queries.each_ref().map(|query| rows(&mut c, query));
    c.query("SET memory_limit = '30MB'").unwrap();
    for (query, expected) in queries.iter().zip(expected) {
        assert_eq!(rows(&mut c, query), expected, "{query}");
    }
    drop(c);
    let _ = std::fs::remove_dir_all(&directory);
}

/// Beside an aggregate that depends on the order of the input, the groups move to partitions once the limit is reached:
/// with the rows that ORDER BY holds back until then.
#[test]
fn rows_held_back_move_with_their_groups() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    let directory = std::env::temp_dir().join(format!("pintail-ordered-moved-{}", std::process::id()));
    c.query(&format!("SET temp_directory = '{}'", directory.display()))
        .unwrap();
    c.query("CREATE TABLE t AS SELECT i, (hash(i) % 1000003)::VARCHAR AS s FROM range(1200000) r(i)")
        .unwrap();
    // groups in a table, and by their keys
    for group in ["i % 4000", "'group ' || (i % 4000)", "[i % 4000]"] {
        let sql = format!(
            "SELECT count(*), sum(len(a)), bit_xor(hash(g, a, b, c, d)) FROM (SELECT {group} AS g, \
             list(i ORDER BY s, i) AS a, string_agg(s, ',' ORDER BY i DESC) AS b, count(i ORDER BY s) AS c, \
             approx_quantile(i, 0.5) AS d FROM t GROUP BY g)"
        );
        c.query("RESET memory_limit").unwrap();
        c.query("SET threads = 1").unwrap();
        let one = rows(&mut c, &sql);
        assert_eq!(one[0][..2], ["4000", "1200000"]);
        for (threads, limit) in [(1, "150MB"), (1, "50MB"), (8, "150MB")] {
            c.query(&format!("SET threads = {threads}")).unwrap();
            c.query(&format!("SET memory_limit = '{limit}'")).unwrap();
            assert_eq!(rows(&mut c, &sql), one, "{threads} threads, {limit}: {sql}");
        }
    }
    drop(c);
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn a_failing_aggregate_ends_the_query() {
    let mut c = connection(200_000);
    c.query("SET threads = 8").unwrap();
    let error = c
        .query("SELECT g, sum((9223372036854775807 - (i % 2))::HUGEINT * 9223372036854775807 * 2 ORDER BY k) FROM t GROUP BY g")
        .expect_err("the sums are too large");
    assert!(
        error.to_string().contains("Overflow") || error.to_string().contains("overflow"),
        "{error}"
    );
    assert_eq!(
        rows(&mut c, "SELECT list(i ORDER BY i DESC) FROM range(3) r(i)"),
        [["[2, 1, 0]"]]
    );
}
