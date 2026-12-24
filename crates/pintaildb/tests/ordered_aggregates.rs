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

const AGGREGATES: &[&str] = &[
    "list(i%)",
    "string_agg(i::VARCHAR, ','%)",
    "first(i%)",
    "last(t%)",
    "arg_max(i, d%)",
    "lttb(i::DOUBLE, d, 5%)",
    "sum(k%)",
    "count(t%)",
    "avg(d%)",
    "min(t%)",
    "list(i%) FILTER (i % 2 = 0)",
];

/// The aggregates in `order`, and those over `t` in that order.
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
        format!(
            "SELECT {groups}{comma}{} FROM (SELECT * FROM t ORDER BY {order}, i){by}",
            of("")
        ),
    )
}

#[test]
fn threads_give_what_ordered_rows_do() {
    let mut c = connection(150_000);
    for order in ORDERS {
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
fn groups_on_disk_keep_their_order() {
    let mut c = connection(400_000);
    let directory = std::env::temp_dir().join(format!("pintail-ordered-aggregates-{}", std::process::id()));
    c.query(&format!("SET temp_directory = '{}'", directory.display()))
        .unwrap();
    c.query("SET threads = 4").unwrap();
    let query = "SELECT count(*), sum(hash(g, l, s)) FROM (SELECT g, list(i ORDER BY k) AS l, \
                 string_agg(t, ',' ORDER BY d, k) AS s FROM t WHERE g > 0 GROUP BY g)";
    let expected = rows(&mut c, query);
    c.query("SET memory_limit = '30MB'").unwrap();
    assert_eq!(rows(&mut c, query), expected);
    drop(c);
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn a_failing_aggregate_ends_the_query() {
    let mut c = connection(200_000);
    c.query("SET threads = 8").unwrap();
    let error = c
        .query("SELECT g, sum((9223372036854775807 - (i % 2))::HUGEINT * 9223372036854775807 * 2 ORDER BY k) FROM t GROUP BY g")
        .err()
        .expect("the sums are too large");
    assert!(
        error.to_string().contains("Overflow") || error.to_string().contains("overflow"),
        "{error}"
    );
    assert_eq!(
        rows(&mut c, "SELECT list(i ORDER BY i DESC) FROM range(3) r(i)"),
        [["[2, 1, 0]"]]
    );
}
