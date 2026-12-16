//! The filters of the scans of a materialized CTE reach the scans of its definition.

use pintaildb::Database;

/// With three scans of the CTE, of which two share a condition that the third doesn't have, the column all three
/// restrict is still filtered where the definition reads it.
#[test]
fn filters_of_three_scans_reach_the_table() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(
            "CREATE TABLE sales AS SELECT i % 50 AS customer, i % 1000 % 20 + 1990 AS year, i % 7 AS price \
             FROM range(20000) t(i)",
        )
        .unwrap();
    let query = "WITH totals AS MATERIALIZED (
            SELECT customer, year, sum(price) AS total, 's' AS kind FROM sales GROUP BY ALL
            UNION ALL
            SELECT customer, year, sum(price + 1) AS total, 'w' AS kind FROM sales GROUP BY ALL)
        SELECT count(*), sum(a.total), sum(b.total), sum(c.total) FROM totals a, totals b, totals c
        WHERE a.customer = b.customer AND b.customer = c.customer
            AND a.kind = 's' AND a.year = 2001 AND a.total > 0
            AND b.kind = 's' AND b.year = 2002
            AND c.kind = 'w' AND c.year = 2001";
    let mut rows = |sql: &str| {
        let result = connection.query(sql).unwrap();
        (0..result.row_count())
            .map(|row| {
                (0..result.column_count())
                    .map(|column| result.value(column, row).try_to_string().unwrap())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let filtered = rows(query);
    let plan = rows(&format!("EXPLAIN {query}"));
    assert_eq!(plan.matches("year >= 2001").count(), 2, "{plan}");
    rows("SET disabled_optimizers = 'cte_filter_pusher'");
    assert_eq!(rows(query), filtered);
}
