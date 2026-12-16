//! Joins that a query has twice run once. The scans of the shared join read the columns of either, and those the
//! filters read, and no other.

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

#[test]
fn shared_joins_read_the_columns_their_query_does() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    rows(
        &mut connection,
        "CREATE TABLE sales AS SELECT i % 1000 AS day, i % 77 AS item, i % 501 AS customer, i % 13 AS quantity, \
         i AS unread_sale, 'note ' || i AS unread_note FROM range(100000) t(i)",
    );
    rows(
        &mut connection,
        "CREATE TABLE days AS SELECT i AS day, 2000 + i // 100 AS year, i % 12 AS month, i % 7 AS weekday, \
         'day ' || i AS unread_day FROM range(1000) t(i)",
    );
    // the same join with the same filter and other columns of it, and with filters that differ
    let one_filter = ["year = 2003", "year = 2003"];
    let two_filters = ["year = 2003 AND month < 6", "year = 2004 AND weekday = 2"];
    for [first, second] in [one_filter, two_filters] {
        let query = format!(
            "SELECT item, sum(quantity) AS a FROM sales s, days d WHERE s.day = d.day AND {first} GROUP BY item \
             UNION ALL SELECT customer, max(month) FROM sales s, days d WHERE s.day = d.day AND {second} \
             GROUP BY customer ORDER BY ALL"
        );
        let plan = rows(&mut connection, &format!("EXPLAIN {query}")).concat().concat();
        assert!(plan.contains("__common_subplan"), "not shared: {plan}");
        assert!(!plan.contains("unread"), "{plan}");
        let actual = rows(&mut connection, &query);
        assert!(!actual.is_empty());
        rows(&mut connection, "SET disabled_optimizers = 'common_subplan'");
        assert_eq!(actual, rows(&mut connection, &query), "{query}");
        rows(&mut connection, "RESET disabled_optimizers");
    }
}
