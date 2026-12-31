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

/// A list of constants that a query looks the rows of a table up in twice, once with more filters on the table: the
/// table is read once, and each part of the query gets its own rows.
#[test]
fn lists_with_other_filters_beside_them_are_shared() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    rows(
        &mut connection,
        "CREATE TABLE people AS SELECT i AS id, CASE WHEN i % 101 = 0 THEN NULL ELSE (10 + i % 25) || '-' || i END AS phone, \
         CASE WHEN i % 97 = 0 THEN NULL ELSE (i * 7919) % 11000 - 1000 END AS balance, i % 9 AS kind, \
         'note ' || i AS unread_note FROM range(50000) t(i)",
    );
    rows(
        &mut connection,
        "CREATE TABLE visits AS SELECT i * 3 % 40000 AS person FROM range(30000) t(i)",
    );
    let list = "substring(phone, 1, 2) IN ('13', '31', '23', '29', '30', '18', '17')";
    let average = |outer: &str, inner: &str| {
        format!(
            "SELECT substring(phone, 1, 2) AS code, count(*), sum(balance) FROM people WHERE {list} {outer} AND balance > \
             (SELECT avg(balance) FROM people WHERE {list} {inner}) AND NOT EXISTS (FROM visits WHERE person = id) \
             GROUP BY code ORDER BY code"
        )
    };
    let shared = [
        average("", "AND balance > 0"),
        average("AND balance > 0", ""),
        average("AND kind < 5", "AND kind < 5 AND balance > 0"),
        // the column of the filter is one that nothing else of its part reads
        format!(
            "SELECT (SELECT count(id) FROM people WHERE {list} AND kind = 3), (SELECT max(balance) FROM people WHERE {list}), \
             (SELECT min(id) FROM people WHERE {list} AND balance < 100 AND kind = 4)"
        ),
    ];
    // neither part has all rows of the other, and the lists differ
    let apart = [
        average("AND kind < 5", "AND balance > 0"),
        average("", "AND balance > 0").replacen("'13', ", "", 1),
    ];
    for (query, is_shared) in shared.iter().map(|q| (q, true)).chain(apart.iter().map(|q| (q, false))) {
        let plan = rows(&mut connection, &format!("EXPLAIN {query}")).concat().concat();
        assert_eq!(plan.contains("__common_subplan"), is_shared, "{query}: {plan}");
        assert!(!plan.contains("unread"), "{plan}");
        let actual = rows(&mut connection, query);
        assert!(!actual.is_empty());
        rows(&mut connection, "SET disabled_optimizers = 'common_subplan'");
        assert_eq!(actual, rows(&mut connection, query), "{query}");
        rows(&mut connection, "RESET disabled_optimizers");
    }
}
