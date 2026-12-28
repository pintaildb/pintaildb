//! A cast that fails on some rows is no error where a join or a filter leaves those rows out first.

use pintaildb::{Connection, Database};

/// The rows of `sql`, each with its values between bars.
fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            let values: Vec<String> = (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect();
            values.join("|")
        })
        .collect()
}

fn connect() -> Connection {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    for sql in [
        "CREATE TABLE dim AS SELECT i AS id, i % 5 AS a, i % 3 AS b FROM range(100) t(i) WHERE i <> 50",
        "CREATE TABLE fact AS SELECT i % 100 AS id, CASE WHEN i % 100 = 50 THEN 'oops' ELSE (i % 7)::VARCHAR END AS v \
         FROM range(10000) t(i)",
        "CREATE TABLE structs AS SELECT {'d': s} AS g FROM (VALUES ('2023-01-01'), ('')) t(s)",
        "CREATE TABLE lists AS SELECT * FROM (VALUES (1, '[1,2]'), (2, 'not a list'), (3, '[3]')) t(id, s)",
    ] {
        connection.query(sql).unwrap();
    }
    connection
}

#[test]
fn an_aggregate_of_a_cast_reads_the_rows_of_the_join() {
    let mut connection = connect();
    let sql = "SELECT a, b, sum(CAST(v AS INTEGER)) FROM fact JOIN dim ON fact.id = dim.id \
               GROUP BY a, b ORDER BY a, b LIMIT 3";
    assert_eq!(rows(&mut connection, sql), ["0|0|2100", "0|1|1800", "0|2|1802"]);
    // with a side that has every row, an error stays one
    let error = connection.query("SELECT sum(CAST(v AS INTEGER)) FROM fact JOIN range(100) t(id) USING (id)");
    assert!(error.unwrap_err().to_string().contains("oops"));
}

#[test]
fn a_filter_on_a_cast_runs_after_the_join_and_the_filters_below_it() {
    let mut connection = connect();
    let sql = "SELECT count(*) FROM (SELECT CAST(v AS INTEGER) AS n FROM fact JOIN dim USING (id)) WHERE n >= 0";
    assert_eq!(rows(&mut connection, sql), ["9900"]);
}

#[test]
fn a_cast_of_a_struct_field_runs_after_the_filter() {
    let mut connection = connect();
    for sql in [
        "SELECT g.d::DATE FROM structs WHERE length(g.d) > (SELECT 0)",
        "SELECT g.d::DATE FROM structs WHERE g.d IN (SELECT '2023-01-01')",
        "SELECT g.d::DATE FROM (FROM structs ORDER BY g.d DESC LIMIT 1)",
    ] {
        assert_eq!(rows(&mut connection, sql), ["2023-01-01"], "{sql}");
    }
}

#[test]
fn a_condition_on_the_table_beside_an_unnest_runs_before_it() {
    let mut connection = connect();
    let sql = "SELECT id, v FROM lists JOIN UNNEST(CAST(s AS INTEGER[])) AS u(v) ON s LIKE '[%' ORDER BY ALL";
    assert_eq!(rows(&mut connection, sql), ["1|1", "1|2", "3|3"]);
}

#[test]
fn a_filter_on_a_calculation_that_cannot_fail_runs_in_the_scan() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    for sql in [
        "CREATE TABLE a AS SELECT i::INTEGER AS k, (i % 1000)::INTEGER AS x FROM range(100000) t(i)",
        "CREATE TABLE b AS SELECT (i * 1000)::INTEGER AS k FROM range(100) t(i)",
        "INSERT INTO b VALUES (5), (1005)",
        "CREATE TABLE large AS SELECT 2147483647 AS x, -1 AS k UNION ALL SELECT 4, 5",
    ] {
        connection.query(sql).unwrap();
    }
    let over =
        |from: &str| format!("SELECT y FROM (SELECT a.x + 1 AS y FROM {from} a JOIN b ON a.k = b.k) WHERE y = 6");
    assert_eq!(rows(&mut connection, &over("a")), ["6", "6"]);
    let mut plan = |from: &str| rows(&mut connection, &format!("EXPLAIN {}", over(from))).join("\n");
    let above_the_join = |plan: &str| plan.find("= 6").unwrap() < plan.find("Join").unwrap();
    assert!(!above_the_join(&plan("a")));
    assert!(!above_the_join(&plan("(SELECT k, x FROM a)")));
    // the largest INTEGER has no match in the join, which has to come first
    assert!(above_the_join(&plan("large")));
    let large = over("large").replace("y = 6", "y = 5");
    assert_eq!(rows(&mut connection, &large), ["5"]);
}
