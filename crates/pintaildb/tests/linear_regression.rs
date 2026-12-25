//! `linear_regression`, `ridge_regression` and `linear_predict` through SQL.

use pintaildb::{Connection, Database, Value};

fn connect() -> Connection {
    Database::open_in_memory().unwrap().connect().unwrap()
}

/// The one row of `sql`, as text.
fn row(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!(result.row_count(), 1, "{sql}");
    (0..result.column_count())
        .map(|c| result.value(c, 0).try_to_string().unwrap())
        .collect()
}

fn error(connection: &mut Connection, sql: &str) -> String {
    match connection.query(sql) {
        Ok(_) => panic!("no error: {sql}"),
        Err(error) => error.to_string(),
    }
}

/// 200,000 rows in which y is `3 + 2 * a - 0.5 * b`, but for `noise`, and `t` is a timestamp in seconds.
fn table(connection: &mut Connection) {
    let sql = "CREATE TABLE d AS SELECT i, i % 50 AS g, a, b, t, 3 + 2 * a - 0.5 * b AS y, \
               3 + 2 * a - 0.5 * b + (i * 31 % 101 - 50) / 100.0 AS noisy \
               FROM (SELECT i, (i * 7919 % 1009) / 10.0::DOUBLE AS a, i * 104729 % 997 AS b, \
               1700000000 + i % 86400 AS t FROM range(200000) r(i))";
    connection.query(sql).unwrap();
}

#[test]
fn a_model_is_fitted_saved_and_used() {
    let mut con = connect();
    table(&mut con);
    con.query("CREATE TABLE models AS SELECT 'm' AS name, linear_regression(y, [a, b]) AS model FROM d")
        .unwrap();
    let sql = "SELECT round(model.intercept, 9), list_transform(model.weights, lambda w: round(w, 9)), model.n, \
               model.rank, round(model.r2, 9) FROM models";
    assert_eq!(row(&mut con, sql), ["3.0", "[2.0, -0.5]", "200000", "2", "1.0"]);
    let sql = "SELECT count(*) FROM d, models WHERE name = 'm' AND abs(linear_predict(model, [a, b]) - y) < 1e-9";
    assert_eq!(row(&mut con, sql), ["200000"]);
    // the other ways to name a model
    let sql = "SELECT round(linear_predict((SELECT model FROM models), [10, 4]), 9)";
    assert_eq!(row(&mut con, sql), ["21.0"]);
    con.query("SET VARIABLE m = (SELECT model FROM models)").unwrap();
    assert_eq!(
        row(&mut con, "SELECT round(linear_predict(getvariable('m'), [10, 4]), 9)"),
        ["21.0"]
    );
}

/// One input gives what `regr_slope` and the others give, also of groups.
#[test]
fn one_input_agrees_with_regr() {
    let mut con = connect();
    table(&mut con);
    let sql = "SELECT count(*), max(abs(m.weights[1] / s - 1)), max(abs(m.intercept / i - 1)), max(abs(m.r2 / r - 1)) \
               FROM (SELECT g, linear_regression(noisy, [a]) AS m, regr_slope(noisy, a) AS s, \
               regr_intercept(noisy, a) AS i, regr_r2(noisy, a) AS r FROM d GROUP BY g)";
    let result = con.query(sql).unwrap();
    assert_eq!(result.value(0, 0), Value::bigint(50));
    for column in 1..4 {
        let difference: f64 = result.value(column, 0).try_to_string().unwrap().parse().unwrap();
        assert!(difference < 1e-9, "column {column}: {difference}");
    }
}

/// The same digits with any number of threads, in any order of the rows, and where groups spill.
#[test]
fn every_run_gives_the_same_digits() {
    let mut con = connect();
    table(&mut con);
    let directory = std::env::temp_dir().join(format!("pintail-regression-{}", std::process::id()));
    con.query(&format!("SET temp_directory = '{}'", directory.display()))
        .unwrap();
    let models = |con: &mut Connection, from: &str, group: &str| {
        let sql = format!(
            "SELECT string_agg(m::VARCHAR, ' ' ORDER BY k) FROM (SELECT {group} AS k, ridge_regression(noisy, [a, b, t, \
             a * b], 0.5) AS m FROM {from} GROUP BY k)"
        );
        row(con, &sql).remove(0)
    };
    for group in ["1", "g", "i % 20011"] {
        con.query("SET threads = 1").unwrap();
        let one = models(&mut con, "d", group);
        assert!(one.contains("intercept"), "{one:.200}");
        con.query("SET threads = 8").unwrap();
        assert_eq!(models(&mut con, "d", group), one, "{group}: threads");
        assert_eq!(
            models(&mut con, "(SELECT * FROM d ORDER BY hash(i))", group),
            one,
            "{group}: order"
        );
        con.query("SET memory_limit = '100MB'").unwrap();
        assert_eq!(models(&mut con, "d", group), one, "{group}: memory");
        con.query("RESET memory_limit").unwrap();
    }
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn nulls_are_left_out() {
    let mut con = connect();
    let rows = "(VALUES (1.0, [1.0]), (3.0, [2.0]), (5.0, [3.0]), (NULL, [9.0]), (9.0, NULL), (9.0, [NULL])) t(y, x)";
    let sql = format!("SELECT m.n, round(m.weights[1], 9) FROM (SELECT linear_regression(y, x) AS m FROM {rows})");
    assert_eq!(row(&mut con, &sql), ["3", "2.0"]);
    for sql in [
        "SELECT linear_regression(y, x) IS NULL FROM (VALUES (NULL::DOUBLE, [1.0])) t(y, x)",
        "SELECT linear_regression(i, [i]) IS NULL FROM range(0) r(i)",
        "SELECT linear_predict(NULL, [1]) IS NULL",
        "SELECT linear_predict(m, [NULL::DOUBLE]) IS NULL FROM (SELECT linear_regression(i, [i]) AS m FROM range(5) r(i))",
    ] {
        assert_eq!(row(&mut con, sql), ["true"], "{sql}");
    }
}

#[test]
fn whole_numbers_decimals_and_arrays_are_inputs() {
    let mut con = connect();
    for x in ["[i, 2]", "[i::DECIMAL(9, 2)]", "[i, 7]::DOUBLE[2]", "[i::FLOAT]"] {
        let sql = format!("SELECT round((linear_regression(3 * i, {x})).weights[1], 9) FROM range(20) r(i)");
        assert_eq!(row(&mut con, &sql), ["3.0"], "{x}");
    }
}

/// A macro of the user's that has the name of one of the functions is found first, as before they were there.
#[test]
fn macros_of_the_user_keep_their_names() {
    let mut con = connect();
    con.query("CREATE MACRO linear_predict(a, b) AS a + b").unwrap();
    assert_eq!(row(&mut con, "SELECT linear_predict(1, 2)"), ["3"]);
    con.query("CREATE MACRO linear_regression(a, b) AS TABLE SELECT a AS c, b AS d")
        .unwrap();
    assert_eq!(row(&mut con, "FROM linear_regression(1, 2)"), ["1", "2"]);
}

#[test]
fn errors_say_what_is_wrong() {
    let mut con = connect();
    for (sql, part) in [
        ("SELECT linear_regression(i, []) FROM range(3) r(i)", "is empty"),
        (
            "SELECT linear_regression(i, range(1001)) FROM range(3) r(i)",
            "1000 inputs at most",
        ),
        (
            "SELECT linear_regression(i, CASE WHEN i < 2 THEN [i] ELSE [i, i] END) FROM range(3) r(i)",
            "same length",
        ),
        (
            "SELECT linear_regression(i, [1, 'nan'::DOUBLE]) FROM range(3) r(i)",
            "input 2 is",
        ),
        (
            "SELECT linear_regression('inf'::DOUBLE, [i]) FROM range(3) r(i)",
            "y is",
        ),
        ("SELECT ridge_regression(i, [i], -1) FROM range(3) r(i)", "not negative"),
        (
            "SELECT ridge_regression(i, [i], i) FROM range(3) r(i)",
            "the same for all rows",
        ),
        (
            "SELECT linear_predict(m, [1, 2]) FROM (SELECT linear_regression(i, [i]) AS m FROM range(3) r(i))",
            "1 inputs, got 2",
        ),
    ] {
        let error = error(&mut con, sql);
        assert!(error.contains(part), "{sql}: {error}");
    }
}
