//! Groups that are columns of a small joined table are found by its rows, and must be those of their values.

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
fn groups_of_joined_rows_are_those_of_their_values() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    for sql in [
        // keys past those of the tables joined, for rows without a match
        "CREATE TABLE facts AS SELECT i, (i * 7919 % 3300)::INTEGER AS item, (i * 31 % 420)::INTEGER AS day, i % 101 AS n \
         FROM range(300000) r(i)",
        // several items with the same values, short and long strings, and NULLs of each column
        "CREATE TABLE items AS SELECT i::INTEGER AS item, CASE WHEN i % 11 = 0 THEN NULL ELSE 'c' || (i % 17) END AS class, \
         CASE WHEN i % 13 = 0 THEN NULL ELSE 'a product name that is not inlined ' || (i % 900) END AS name, \
         CASE WHEN i % 7 = 0 THEN NULL ELSE i % 5 END AS size, (i % 3)::DOUBLE AS weight FROM range(3000) r(i)",
        "CREATE TABLE days AS SELECT i::INTEGER AS day, 'month ' || (i // 30) AS month, 2000 + i // 365 AS year FROM range(400) r(i)",
        // more rows than are given as dictionaries
        "CREATE TABLE many AS SELECT i::INTEGER AS item, 'c' || (i % 17) AS class, 'name ' || (i % 900) AS name, \
         i % 5 AS size, 1.5::DOUBLE AS weight FROM range(25000) r(i)",
    ] {
        rows(&mut connection, sql);
    }
    let joins = [
        "facts JOIN items USING (item)",
        "facts LEFT JOIN items USING (item)",
        "facts RIGHT JOIN items USING (item)",
        "facts JOIN many USING (item)",
        "facts JOIN items USING (item) JOIN days USING (day)",
        "facts LEFT JOIN days USING (day) LEFT JOIN items USING (item)",
        "(SELECT * FROM facts JOIN items USING (item) WHERE n + size > 60) facts",
        // the same columns from two joins of one table, whose rows differ
        "facts JOIN items USING (item) JOIN (SELECT item AS other, class AS month, name AS year FROM items) o ON other = day",
    ];
    let keys: &[&[&str]] = &[
        &["class"],
        &["name", "class"],
        &["name", "class", "size", "weight"],
        &["size", "weight"],
        &["name", "month", "year"],
    ];
    for threads in [1, 4] {
        rows(&mut connection, &format!("SET threads = {threads}"));
        for join in joins {
            for keys in keys {
                if keys.contains(&"month") && !join.contains("days") && !join.contains("month") {
                    continue;
                }
                let select = |keys: &[String]| {
                    let numbered: Vec<String> = (1..=keys.len()).map(|n| n.to_string()).collect();
                    format!(
                        "SELECT {}, count(*), sum(n), min(i), max(i) FROM {join} GROUP BY {} ORDER BY ALL",
                        keys.join(", "),
                        numbered.join(", ")
                    )
                };
                let plain: Vec<String> = keys.iter().map(|key| key.to_string()).collect();
                // values made for each row, which no joined row stands for
                let made: Vec<String> = keys
                    .iter()
                    .map(|key| format!("CASE WHEN i >= 0 THEN {key} END"))
                    .collect();
                let actual = rows(&mut connection, &select(&plain));
                assert!(!actual.is_empty());
                assert_eq!(
                    actual,
                    rows(&mut connection, &select(&made)),
                    "{threads} {}",
                    select(&plain)
                );
            }
            let rollup = |name: &str| {
                format!(
                    "SELECT {name} AS k, class AS c, count(*), sum(n) FROM {join} GROUP BY ROLLUP (k, c) ORDER BY ALL"
                )
            };
            let actual = rows(&mut connection, &rollup("name"));
            assert_eq!(
                actual,
                rows(&mut connection, &rollup("CASE WHEN i >= 0 THEN name END")),
                "{threads} {join}"
            );
        }
    }
}

/// A join that runs again for each round of a recursive query has another build side each time.
#[test]
fn groups_of_a_join_that_runs_again() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    rows(
        &mut connection,
        "CREATE TABLE edges AS SELECT i AS source, (i * 7 + 3) % 500 AS target, 'node ' || (i % 50) AS label, i % 3 AS kind FROM range(500) r(i)",
    );
    let sql = |label: &str| {
        format!(
            "WITH RECURSIVE walk(node, step) AS (SELECT 0::BIGINT, 0 UNION ALL SELECT target, step + 1 FROM walk JOIN edges ON node = source WHERE step < 40) \
             SELECT {label} AS l, kind, count(*), sum(step) FROM walk JOIN edges ON node = source GROUP BY l, kind ORDER BY ALL"
        )
    };
    let actual = rows(&mut connection, &sql("label"));
    assert!(actual.len() > 5);
    assert_eq!(
        actual,
        rows(&mut connection, &sql("CASE WHEN step >= 0 THEN label END"))
    );
}
