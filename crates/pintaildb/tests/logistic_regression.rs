//! `logistic_regression`, `logistic_predict` and `logistic_proba` through SQL. The expected numbers are those of
//! scikit-learn 1.10 (`LogisticRegression`, solver `newton-cholesky`).

use pintaildb::{Connection, Database};

/// 3000 mails with two inputs, a third of them spam.
fn connect() -> Connection {
    let mut con = Database::open_in_memory().unwrap().connect().unwrap();
    con.query(
        "CREATE TABLE mails AS SELECT n, c = 2 AS spam, \
         c * 1.5::DOUBLE + (n * 37 % 101) / 20.0::DOUBLE AS a, (n * 53 % 89) / 10.0::DOUBLE - c * (n % 2) AS b \
         FROM (SELECT n, (n * 7 + n // 11) % 3 AS c FROM range(3000) r(n))",
    )
    .unwrap();
    con.query("CREATE TABLE models AS SELECT logistic_regression(spam, [a, b]) AS m FROM mails")
        .unwrap();
    con
}

fn row(con: &mut Connection, sql: &str) -> Vec<String> {
    let result = con.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!(result.row_count(), 1, "{sql}");
    (0..result.column_count())
        .map(|c| result.value(c, 0).try_to_string().unwrap_or("NULL".into()))
        .collect()
}

fn one(con: &mut Connection, sql: &str) -> String {
    row(con, sql).remove(0)
}

fn error(con: &mut Connection, sql: &str) -> String {
    match con.query(sql) {
        Ok(_) => panic!("no error: {sql}"),
        Err(error) => error.to_string(),
    }
}

/// Checks numbers with other characters between them.
fn near(got: &str, expected: &[f64], tolerance: f64) {
    let numbers = got.split(|c: char| "[], ".contains(c)).filter(|part| !part.is_empty());
    let numbers: Vec<f64> = numbers.map(|part| part.parse().unwrap()).collect();
    assert_eq!(numbers.len(), expected.len(), "{got}");
    for (got, expected) in numbers.iter().zip(expected) {
        assert!(
            (got - expected).abs() <= tolerance * expected.abs(),
            "{got}, not {expected}"
        );
    }
}

#[test]
fn the_model_is_that_of_scikit_learn() {
    let mut con = connect();
    for (alpha, expected) in [
        ("", [-4.583605892575928, 0.892898948451659, -0.09316569556140439]),
        (", 1", [-4.583605892575928, 0.892898948451659, -0.09316569556140439]),
        (", 100", [-4.142375722780278, 0.7964253125697087, -0.08827279433321572]),
        (", 0", [-4.589061146222607, 0.8940861195874394, -0.0932256937512464]),
    ] {
        let sql = format!(
            "SELECT m.intercept, m.weights, m.n, m.converged, m.iterations BETWEEN 3 AND 10 \
             FROM (SELECT logistic_regression(spam, [a, b]{alpha}) AS m FROM mails)"
        );
        let model = row(&mut con, &sql);
        near(&format!("{} {}", model[0], model[1]), &expected, 1e-9);
        assert_eq!(model[2..], ["3000", "true", "true"], "{alpha}");
    }
    let sql = "SELECT avg((logistic_predict(m, [a, b]) = spam)::INTEGER), roc_auc(spam, logistic_proba(m, [a, b])), \
               any_value(logistic_proba(m, [6, 1])) FROM mails, models";
    let given = row(&mut con, sql).join(" ");
    near(
        &given,
        &[0.7963333333333333, 0.8424419959705884, 0.6638775301066488],
        1e-9,
    );
    let sql =
        "SELECT count(*) FROM mails, models WHERE logistic_predict(m, [a, b]) <> (logistic_proba(m, [a, b]) >= 0.5)";
    assert_eq!(one(&mut con, sql), "0");
}

/// Labels that are numbers: 0 is FALSE and 1 is TRUE.
#[test]
fn labels_that_are_numbers() {
    let mut con = connect();
    for label in [
        "spam::INTEGER",
        "spam::TINYINT",
        "spam::BIGINT",
        "spam::INTEGER::UBIGINT",
        "spam::INTEGER::HUGEINT",
        "spam::INTEGER::FLOAT",
        "spam::INTEGER::DECIMAL(4, 1)",
        "CASE WHEN spam THEN 1 ELSE -0.0::DOUBLE END",
    ] {
        let sql = format!(
            "SELECT m = (SELECT m FROM models) FROM (SELECT logistic_regression({label}, [a, b]) AS m FROM mails)"
        );
        assert_eq!(one(&mut con, &sql), "true", "{label}");
    }
}

/// The same digits with any number of threads, in any order of the rows, and where rows go to files.
#[test]
fn every_run_gives_the_same_digits() {
    let mut con = connect();
    con.query(
        "CREATE TABLE big AS SELECT n + 3000 * i AS n, spam, a + i / 7.0::DOUBLE AS a, b FROM mails, range(60) r(i)",
    )
    .unwrap();
    let directory = std::env::temp_dir().join(format!("pintail-logistic-{}", std::process::id()));
    con.query(&format!("SET temp_directory = '{}'", directory.display()))
        .unwrap();
    let models = |con: &mut Connection, from: &str, group: &str| {
        let sql = format!(
            "SELECT string_agg(m::VARCHAR, ' ' ORDER BY k) FROM (SELECT {group} AS k, \
             logistic_regression(spam, [a, b, a * b]) AS m FROM {from} GROUP BY k)"
        );
        one(con, &sql)
    };
    for group in ["1", "n % 50", "n % 2003"] {
        con.query("SET threads = 1").unwrap();
        let first = models(&mut con, "big", group);
        assert!(first.contains("'converged': true"), "{first:.200}");
        con.query("SET threads = 8").unwrap();
        assert!(models(&mut con, "big", group) == first, "threads, {group}");
        let shuffled = "(SELECT * FROM big ORDER BY hash(n))";
        assert!(models(&mut con, shuffled, group) == first, "order, {group}");
    }
    con.query("RESET threads").unwrap();
    // 180,000 rows of 41 numbers are 59 MB
    let wide =
        "SELECT m::VARCHAR FROM (SELECT logistic_regression(spam, list_resize([a, b, a * b], 40, 1)) AS m FROM big)";
    let first = one(&mut con, wide);
    con.query("SET memory_limit = '40MB'").unwrap();
    assert!(one(&mut con, wide) == first, "limit");
    con.query("RESET memory_limit").unwrap();
    // and so for groups with many rows each. Of many with few, the newest rows stay in memory: too many of them are an error
    con.query("SET threads = 2").unwrap();
    for groups in [5, 2003] {
        let sql = format!(
            "SELECT string_agg(m::VARCHAR, ' ' ORDER BY k) FROM (SELECT n % {groups} AS k, \
             logistic_regression(spam, list_resize([a, b, a * b], 40, 1)) AS m FROM big GROUP BY k)"
        );
        let first = one(&mut con, &sql);
        con.query("SET memory_limit = '40MB'").unwrap();
        if groups == 5 {
            assert!(one(&mut con, &sql) == first, "limit, {groups} groups");
        } else {
            let full = error(&mut con, &sql);
            assert!(full.contains("Out of Memory"), "{full}");
            let left = std::fs::read_dir(&directory).map_or(0, |files| files.count());
            assert_eq!(left, 0, "files after an error");
        }
        con.query("RESET memory_limit").unwrap();
    }
    con.query("RESET threads").unwrap();
    con.query("SET memory_limit = '40MB'").unwrap();
    con.query("SET max_temp_directory_size = '5MB'").unwrap();
    let full = error(&mut con, wide);
    assert!(full.contains("max_temp_directory_size"), "{full}");
    let left = std::fs::read_dir(&directory).map_or(0, |files| files.count());
    assert_eq!(left, 0, "files after an error");
    con.query("RESET max_temp_directory_size").unwrap();
    con.query("SET temp_directory = ''").unwrap();
    let error = error(&mut con, wide);
    assert!(error.contains("Out of Memory"), "{error}");
    let held = "SELECT memory_usage_bytes FROM pintaildb_memory() WHERE tag = 'HASH_TABLE'";
    assert_eq!(one(&mut con, held), "0");
    let _ = std::fs::remove_dir_all(directory);
}

/// Without a penalty the unit of an input does not matter, nor how far from 0 it is.
#[test]
fn units_do_not_matter() {
    let mut con = connect();
    let sql = "SELECT max(abs(logistic_proba(m, [a, b]) - logistic_proba(s, [1e9 + a, 1e-9 * b]))) < 1e-6 FROM mails, \
               (SELECT logistic_regression(spam, [a, b], 0) AS m, \
               logistic_regression(spam, [1e9 + a, 1e-9 * b], 0) AS s FROM mails)";
    assert_eq!(one(&mut con, sql), "true");
}

#[test]
fn inputs_that_say_nothing() {
    let mut con = connect();
    // a constant, and one that follows from another
    let sql = "SELECT m.weights[2], m.weights[4], m.converged, abs(m.weights[1] - 0.8940861195874394) < 1e-8 \
               FROM (SELECT logistic_regression(spam, [a, 5, b, 2 * a + 1], 0) AS m FROM mails)";
    assert_eq!(row(&mut con, sql), ["0.0", "0.0", "true", "true"]);
    // one so small that the penalty leaves nothing of its weight, though it varies
    let sql = "SELECT m.weights[2], m.converged, abs(m.weights[1] / alone.weights[1] - 1) < 1e-12 \
               FROM (SELECT logistic_regression(spam, [a, b * 1e-157]) AS m, logistic_regression(spam, [a]) AS alone FROM mails)";
    assert_eq!(row(&mut con, sql), ["0.0", "true", "true"]);
    // no input that varies: how often the label is TRUE
    let sql = "SELECT abs(logistic_proba(logistic_regression(spam, [1]), [1]) - avg(spam::INTEGER)) < 1e-12 FROM mails";
    assert_eq!(one(&mut con, sql), "true");
}

/// Where the inputs tell the labels apart, no weights are the best without a penalty.
#[test]
fn labels_that_the_inputs_separate() {
    let mut con = connect();
    for label in ["a > 3", "a > 3 OR (a = 3 AND n % 2 = 0)"] {
        for (alpha, converged) in [("0", "false"), ("1", "true")] {
            let sql = format!(
                "SELECT any_value(m.converged), any_value(isfinite(m.intercept)), avg((logistic_predict(m, [a]) = l)::INTEGER) > 0.95 \
                 FROM (SELECT {label} AS l, a FROM mails), \
                 (SELECT logistic_regression({label}, [a], {alpha}) AS m FROM mails)"
            );
            assert_eq!(row(&mut con, &sql), [converged, "true", "true"], "{label}, {alpha}");
        }
    }
}

#[test]
fn nulls_and_few_rows() {
    let mut con = connect();
    let nothing = "SELECT logistic_regression(spam, [a, b]) FROM mails WHERE ";
    for rows in ["n < 0", "spam", "NOT spam", "n = 1"] {
        assert_eq!(one(&mut con, &format!("{nothing}{rows}")), "NULL", "{rows}");
    }
    let sql = "SELECT m = (SELECT m FROM models) FROM (SELECT logistic_regression(l, [x, y]) AS m FROM \
               (SELECT spam AS l, a AS x, b AS y FROM mails UNION ALL VALUES (NULL, 1, 2), (true, NULL, 2), (false, 1, NULL)))";
    assert_eq!(one(&mut con, sql), "true");
    let sql = "SELECT logistic_predict(m, NULL), logistic_predict(m, [1, NULL]), logistic_proba(m, [NULL, 1]), \
               logistic_proba(CASE WHEN m IS NULL THEN m END, [1, 2]) FROM models";
    assert_eq!(row(&mut con, sql), ["NULL"; 4]);
}

/// In a window with one frame for a partition, its rows get their group's model. A frame that grows would need a fit for each row.
#[test]
fn models_of_windows() {
    let mut con = connect();
    let sql = "SELECT count(*), bool_and(w.m = g.m) FROM (SELECT n % 5 AS k, logistic_regression(spam, [a, b]) \
               OVER (PARTITION BY n % 5) AS m FROM mails) w \
               JOIN (SELECT n % 5 AS k, logistic_regression(spam, [a, b]) AS m FROM mails GROUP BY k) g USING (k)";
    assert_eq!(row(&mut con, sql), ["3000", "true"]);
    let error = error(
        &mut con,
        "SELECT logistic_regression(spam, [a, b]) OVER (ORDER BY n) FROM mails",
    );
    assert!(error.contains("a window whose frame grows"), "{error}");
}

#[test]
fn errors_say_what_is_wrong() {
    let mut con = connect();
    for (sql, part) in [
        (
            "SELECT logistic_regression(spam, []) FROM mails",
            "the list of inputs is empty",
        ),
        (
            "SELECT logistic_regression(spam, CASE WHEN n > 9 THEN [a] ELSE [a, b] END) FROM mails",
            "same length",
        ),
        (
            "SELECT logistic_regression(spam, [a, 'nan'::DOUBLE]) FROM mails",
            "input 2 is NaN",
        ),
        (
            "SELECT logistic_regression(CASE WHEN spam THEN 'nan'::DOUBLE ELSE 0 END, [a]) FROM mails",
            "must be 0 or 1, got NaN",
        ),
        (
            "SELECT logistic_regression(n % 3, [a]) FROM mails",
            "must be 0 or 1, got 2",
        ),
        (
            "SELECT logistic_regression(-(spam::INTEGER), [a]) FROM mails",
            "must be 0 or 1, got -1",
        ),
        (
            "SELECT logistic_regression(spam, list_resize([a], 1001, 1)) FROM mails",
            "1000 inputs at most, got 1001",
        ),
        ("SELECT logistic_regression(spam, [a], -1) FROM mails", "not negative"),
        (
            "SELECT logistic_regression(spam, [a], n) FROM mails",
            "same for all rows",
        ),
        (
            "SELECT logistic_predict(m, [a]) FROM mails, models",
            "the model has 2 inputs, got 1",
        ),
        (
            "SELECT logistic_proba(m, [a]) FROM mails, models",
            "logistic_proba: the model has 2 inputs, got 1",
        ),
        (
            "SELECT logistic_proba(m, [1, 'nan'::DOUBLE]) FROM models",
            "logistic_proba: input 2 is NaN",
        ),
        (
            "SELECT logistic_predict(m, ['-inf'::DOUBLE, 1]) FROM models",
            "logistic_predict: input 1 is -inf",
        ),
        (
            "SELECT logistic_proba(logistic_regression(spam, [5]), ['inf'::DOUBLE]) FROM mails",
            "input 1 is inf",
        ),
        (
            "SELECT logistic_proba(struct_update(m, weights := [9, -9]::DOUBLE[]), [1e308, 1e308]) FROM models",
            "too large for the model",
        ),
    ] {
        let error = error(&mut con, sql);
        assert!(error.contains(part), "{sql}: {error}");
    }
}
