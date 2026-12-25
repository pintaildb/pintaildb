//! Aggregates without GROUP BY that go by the order of the rows give on many threads what they give on one, where many
//! rows have equal keys.

use pintaildb::{Connection, Database};

fn row(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!(result.row_count(), 1, "{sql}");
    (0..result.column_count())
        .map(|column| result.value(column, 0).try_to_string().unwrap_or("NULL".into()))
        .collect()
}

/// Of `i`, which says where a row is in the input, and keys of which many are equal.
const AGGREGATES: &[&str] = &[
    "first(i)",
    "last(i)",
    "any_value(i)",
    "first(n)",
    "last(n)",
    "any_value(n)",
    "first(i ORDER BY k)",
    "last(i ORDER BY k)",
    "any_value(n ORDER BY k)",
    "first(i ORDER BY k DESC, s)",
    "last(i ORDER BY s, k)",
    "first(n ORDER BY s, k)",
    "first(d ORDER BY i DESC)",
    "arg_min(i, k)",
    "arg_max(i, k)",
    "arg_max(s, k)",
    "arg_min(n, s)",
    "arg_max({'i': i, 's': s}, k)",
    "first(i) FILTER (i > 250000)",
    "last(i ORDER BY k) FILTER (i % 3 = 1)",
    "first(i) FILTER (i < 0)",
    // beside them, some that go by all rows
    "count(*)",
    "sum(d)",
    "max(s)",
];

#[test]
fn threads_give_what_one_gives() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    c.query("SET threads = 1").unwrap();
    c.query(
        "CREATE TABLE t AS SELECT i, CASE WHEN i > 130000 AND i % 5 > 0 THEN i END AS n, (i * 7919) % 3 AS k, \
         'a text longer than twelve ' || (i % 2) AS s, i / 8 AS d FROM range(400000) r(i)",
    )
    .unwrap();
    c.query("CREATE TABLE few AS SELECT i FROM t WHERE i % 90000 = 7")
        .unwrap();
    c.query("CREATE TABLE none AS SELECT * FROM t WHERE i < 0").unwrap();
    let sources = [
        "FROM t",
        "FROM none",
        "FROM t WHERE i % 100003 = 5",
        "FROM t WHERE i > 390000",
        "FROM (SELECT * FROM t WHERE i > 200000 UNION ALL SELECT * FROM t WHERE i < 200000)",
        "FROM (SELECT * FROM t ORDER BY i DESC)",
        "FROM (SELECT t.* FROM t JOIN few ON t.i % 90000 = few.i % 90000)",
        // the rows without a match come after the others, in a pipeline of their own
        "FROM (SELECT t.* FROM few RIGHT JOIN (SELECT * FROM t LIMIT 5000) t ON t.i = few.i WHERE few.i IS NOT NULL OR t.i < 3)",
    ];
    for source in sources {
        let of_one: Vec<String> = AGGREGATES
            .iter()
            .flat_map(|aggregate| row(&mut c, &format!("SELECT {aggregate} {source}")))
            .collect();
        c.query("SET threads = 8").unwrap();
        for _ in 0..3 {
            let together = format!("SELECT {} {source}", AGGREGATES.join(", "));
            for ((aggregate, found), expected) in AGGREGATES.iter().zip(row(&mut c, &together)).zip(&of_one) {
                assert_eq!(&found, expected, "{aggregate} {source}");
            }
        }
        // where all of them keep a row or a number, and beside one that keeps the values of all rows
        for (aggregate, expected) in AGGREGATES.iter().zip(&of_one) {
            assert_eq!(
                &row(&mut c, &format!("SELECT {aggregate} {source}"))[0],
                expected,
                "{aggregate} {source}"
            );
            let beside = format!("SELECT {aggregate}, median(i) {source}");
            assert_eq!(&row(&mut c, &beside)[0], expected, "{beside}");
        }
        c.query("SET threads = 1").unwrap();
    }
    // the first and last rows are those of the table
    c.query("SET threads = 8").unwrap();
    assert_eq!(
        row(&mut c, "SELECT first(i), last(i), any_value(n) FROM t"),
        ["0", "399999", "130001"]
    );
}

#[test]
fn rows_of_a_shared_cte_keep_their_order() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    c.query("CREATE TABLE t AS SELECT i, i % 2 AS k FROM range(300000) r(i)")
        .unwrap();
    let query = "WITH w AS MATERIALIZED (SELECT i, k FROM t WHERE i % 7 > 0) \
                 SELECT (SELECT first(i ORDER BY k) FROM w), (SELECT last(i) FROM w WHERE k = 0), (SELECT sum(i) FROM w)";
    c.query("SET threads = 1").unwrap();
    let expected = row(&mut c, query);
    c.query("SET threads = 8").unwrap();
    for _ in 0..5 {
        assert_eq!(row(&mut c, query), expected);
    }
}
