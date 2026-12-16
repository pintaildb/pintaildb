//! The count of an outer join by the key of its preserved side is counted below the join, by the
//! key of the other side, when that side is a scan with a NOT LIKE of a column without NULLs: C++ has
//! put that filter into the scan by then, where it keeps most rows (TPC-H Q13). The rows must be those
//! of the plan that counts above the join.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut rows: Vec<Vec<String>> = (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect()
        })
        .collect();
    rows.sort();
    rows
}

fn plan(connection: &mut Connection, sql: &str) -> String {
    rows(connection, &format!("EXPLAIN {sql}"))
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n")
}

const COUNT: &str = "SELECT d.k, count(f.id) FROM dim d LEFT JOIN fact f ON d.k = f.k \
                     AND f.c NOT LIKE '%special%requests%' GROUP BY d.k";

const QUERIES: &[&str] = &[
    COUNT,
    "SELECT d.k, count(*) FROM dim d LEFT JOIN fact f ON d.k = f.k \
     AND f.c NOT LIKE '%special%requests%' GROUP BY d.k",
    "SELECT n, count(*) FROM (SELECT d.k, count(f.id) FROM dim d LEFT JOIN fact f ON d.k = f.k \
     AND f.c NOT LIKE '%special%requests%' GROUP BY d.k) t(k, n) GROUP BY n",
    "SELECT d.k, count(f.id) FROM fact f RIGHT JOIN dim d ON d.k = f.k \
     AND f.c NOT LIKE '%special%' GROUP BY d.k",
    // a filter that is not one on the scan's column stays above it
    "SELECT d.k, count(f.id) FROM dim d LEFT JOIN fact f ON d.k = f.k \
     AND f.c NOT LIKE '%special%requests%' AND f.id % 7 <> f.k % 5 GROUP BY d.k",
];

#[test]
fn counts_below_an_outer_join_are_those_above_it() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    // keys of `dim` without rows in `fact`, and keys of `fact` without one in `dim`
    connection
        .query("CREATE TABLE dim AS SELECT i AS k FROM range(15000) r(i)")
        .unwrap();
    connection
        .query(
            "CREATE TABLE fact AS SELECT i AS id, CASE WHEN i % 11 = 0 THEN NULL ELSE i * 7 % 12000 END AS k, \
             CASE WHEN i % 9 = 0 THEN 'the special packages requests' ELSE 'plain ' || (i % 100) END AS c \
             FROM range(200000) r(i)",
        )
        .unwrap();
    connection.query("CHECKPOINT").unwrap();
    assert!(
        plan(&mut connection, COUNT).contains("COALESCE"),
        "the count is not below the join:\n{}",
        plan(&mut connection, COUNT)
    );
    for sql in QUERIES {
        let got = rows(&mut connection, sql);
        connection
            .query("SET disabled_optimizers='partial_aggregate_pushdown'")
            .unwrap();
        let expected = rows(&mut connection, sql);
        connection.query("RESET disabled_optimizers").unwrap();
        assert_eq!(got, expected, "{sql}");
    }
}
