//! `logistic_regression` of labels that are texts, with any number of classes. The expected numbers are those of
//! scikit-learn 1.10 (`LogisticRegression`, solver `newton-cholesky`), less their mean over the classes.

use pintaildb::{Connection, Database};

/// 3000 mails of three kinds with two inputs.
fn connect() -> Connection {
    let mut con = Database::open_in_memory().unwrap().connect().unwrap();
    con.query(
        "CREATE TABLE mails AS SELECT n, ['ham', 'news', 'spam'][1 + c] AS kind, \
         c * 1.5::DOUBLE + (n * 37 % 101) / 20.0::DOUBLE AS a, (n * 53 % 89) / 10.0::DOUBLE - c * (n % 2) AS b \
         FROM (SELECT n, (n * 7 + n // 11) % 3 AS c FROM range(3000) r(n))",
    )
    .unwrap();
    con.query("CREATE TABLE models AS SELECT logistic_regression(kind, [a, b]) AS m FROM mails")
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
        assert!((got - expected).abs() <= tolerance, "{got}, not {expected}");
    }
}

#[test]
fn the_model_is_that_of_scikit_learn() {
    let mut con = connect();
    let default = [
        2.373149827959352,
        0.4904010796589387,
        -2.8635509076182903,
        -0.6868571710678294,
        0.07541435847445589,
        -0.004796560209055069,
        -0.001898766811018425,
        0.6916537312768846,
        -0.07351559166343746,
    ];
    let strong = [
        2.146654838616877,
        0.4240327181627371,
        -2.570687556779614,
        -0.6223343060530516,
        0.07125154010468836,
        -0.0003077477230081015,
        -0.0020066935277889783,
        0.6226420537760597,
        -0.06924484657689937,
    ];
    let none = [
        2.375885436553895,
        0.49121950744407056,
        -2.867104943997966,
        -0.6876342440324281,
        0.07546422289262548,
        -0.0048547142727931964,
        -0.0018971780351367078,
        0.6924889583052214,
        -0.07356704485748879,
    ];
    for (alpha, expected) in [("", default), (", 1", default), (", 100", strong), (", 0", none)] {
        let sql = format!(
            "SELECT m.intercept, m.weights, m.classes, m.n, m.converged, m.iterations BETWEEN 3 AND 10 \
             FROM (SELECT logistic_regression(kind, [a, b]{alpha}) AS m FROM mails)"
        );
        let model = row(&mut con, &sql);
        near(&format!("{} {}", model[0], model[1]), &expected, 1e-9);
        assert_eq!(model[2..], ["[ham, news, spam]", "3000", "true", "true"], "{alpha}");
    }
    let sql = "SELECT avg((logistic_predict(m, [a, b]) = kind)::INTEGER), \
               any_value(map_values(logistic_proba(m, [3, 1]))) FROM mails, models";
    let given = row(&mut con, sql).join(" ");
    let expected = [0.541, 0.42080213558241136, 0.45864784595471497, 0.12055001846287368];
    near(&given, &expected, 1e-9);
    let sql = "SELECT logistic_predict(m, [3, 1]), logistic_predict(m, [6, 1]), logistic_predict(m, [0, 5]), \
               map_keys(logistic_proba(m, [3, 1])), typeof(logistic_proba(m, [3, 1])) FROM models";
    let expected = ["news", "spam", "ham", "[ham, news, spam]", "MAP(VARCHAR, DOUBLE)"];
    assert_eq!(row(&mut con, sql), expected);
    let sql = "SELECT count(*) FROM (SELECT logistic_predict(m, [a, b]) AS best, logistic_proba(m, [a, b]) AS p FROM mails, models) \
               WHERE p[best] < list_max(map_values(p)) OR abs(list_sum(map_values(p)) - 1) > 1e-12";
    assert_eq!(one(&mut con, sql), "0");
}

/// Two texts give the probabilities of a BOOLEAN, whichever of them comes first.
#[test]
fn two_classes_are_as_true_and_false() {
    let mut con = connect();
    for (yes, no) in [("spam", "other"), ("a", "b")] {
        let label = format!("CASE WHEN kind = 'spam' THEN '{yes}' ELSE '{no}' END");
        for alpha in [0, 1, 100] {
            let sql = format!(
                "SELECT max(abs(logistic_proba(t, [a, b])['{yes}'] - logistic_proba(m, [a, b]))) < 1e-9 FROM mails, \
                 (SELECT logistic_regression({label}, [a, b], {alpha}) AS t, \
                 logistic_regression(kind = 'spam', [a, b], {alpha}) AS m FROM mails)"
            );
            assert_eq!(one(&mut con, &sql), "true", "{yes}, {alpha}");
        }
    }
}

/// The same digits with any number of threads, in any order of the rows, and where rows go to files.
#[test]
fn every_run_gives_the_same_digits() {
    let mut con = connect();
    con.query(
        "CREATE TABLE big AS SELECT n + 3000 * i AS n, kind, a + i / 7.0::DOUBLE AS a, b FROM mails, range(20) r(i)",
    )
    .unwrap();
    let directory = std::env::temp_dir().join(format!("pintail-classes-{}", std::process::id()));
    con.query(&format!("SET temp_directory = '{}'", directory.display()))
        .unwrap();
    let models = |con: &mut Connection, from: &str, group: &str| {
        let sql = format!(
            "SELECT string_agg(m::VARCHAR, ' ' ORDER BY k) FROM (SELECT {group} AS k, \
             logistic_regression(kind, [a, b, a * b]) AS m FROM {from} GROUP BY k)"
        );
        one(con, &sql)
    };
    for group in ["1", "n % 50"] {
        con.query("SET threads = 1").unwrap();
        let first = models(&mut con, "big", group);
        assert!(first.contains("'converged': true"), "{first:.200}");
        con.query("SET threads = 8").unwrap();
        assert!(models(&mut con, "big", group) == first, "threads, {group}");
        let shuffled = "(SELECT * FROM big ORDER BY hash(n))";
        assert!(models(&mut con, shuffled, group) == first, "order, {group}");
    }
    // 60,000 rows of 41 numbers are 20 MB
    let wide =
        "SELECT m::VARCHAR FROM (SELECT logistic_regression(kind, list_resize([a, b, a * b], 40, 1)) AS m FROM big)";
    let first = one(&mut con, wide);
    con.query("SET memory_limit = '20MB'").unwrap();
    assert!(one(&mut con, wide) == first, "limit");
    let _ = std::fs::remove_dir_all(directory);
}

/// A class that the inputs tell apart leaves the others as they are, also where it has most of the rows.
#[test]
fn a_class_that_is_far_away() {
    let mut con = connect();
    con.query(
        "CREATE TABLE far AS SELECT kind, a, b FROM mails UNION ALL \
         SELECT 'aaa', 1000 + a, b FROM mails, range(5) UNION ALL SELECT 'zzz', a, 1000 + b FROM mails",
    )
    .unwrap();
    for (alpha, converged) in [("1", "true"), ("0.001", "true"), ("0", "false")] {
        let sql = format!(
            "SELECT any_value(m.converged), \
             count(*) FILTER (WHERE kind IN ('aaa', 'zzz') AND logistic_predict(m, [a, b]) <> kind), \
             bool_and(list_sum(m.weights[1]) < 1e300) FROM far, \
             (SELECT logistic_regression(kind, [a, b], {alpha}) AS m FROM far)"
        );
        assert_eq!(row(&mut con, &sql), [converged, "0", "true"], "{alpha}");
    }
}

#[test]
fn nulls_and_few_classes() {
    let mut con = connect();
    let nothing = "SELECT logistic_regression(kind, [a, b]) FROM mails WHERE ";
    for rows in ["n < 0", "kind = 'spam'", "n = 1"] {
        assert_eq!(one(&mut con, &format!("{nothing}{rows}")), "NULL", "{rows}");
    }
    // a class only in rows that are left out is not in the model
    let sql = "SELECT m = (SELECT m FROM models) FROM (SELECT logistic_regression(l, [x, y]) AS m FROM \
               (SELECT kind AS l, a AS x, b AS y FROM mails UNION ALL VALUES (NULL, 1, 2), ('new', NULL, 2), ('new', 1, NULL)))";
    assert_eq!(one(&mut con, sql), "true");
    let sql = "SELECT logistic_predict(m, NULL), logistic_predict(m, [1, NULL]), logistic_proba(m, [NULL, 1]), \
               logistic_proba(CASE WHEN m IS NULL THEN m END, [1, 2]) FROM models";
    assert_eq!(row(&mut con, sql), ["NULL"; 4]);
    // no input that varies: the share of each class
    let sql = "SELECT map_values(logistic_proba(logistic_regression(kind, [1]), [1])) FROM mails";
    let shares = [1091.0 / 3000.0, 1091.0 / 3000.0, 818.0 / 3000.0];
    near(&one(&mut con, sql), &shares, 1e-12);
    // whole numbers as classes, and an ENUM
    let sql = "SELECT logistic_predict(logistic_regression((n % 3)::VARCHAR, [n % 3]), [2]) FROM mails";
    assert_eq!(one(&mut con, sql), "2");
    con.query("CREATE TYPE kinds AS ENUM ('spam', 'news', 'ham')").unwrap();
    let sql = "SELECT logistic_regression(kind::kinds, [a, b]) = (SELECT m FROM models) FROM mails";
    assert_eq!(one(&mut con, sql), "true");
}

#[test]
fn models_of_windows() {
    let mut con = connect();
    let sql = "SELECT count(*), bool_and(w.m = g.m) FROM (SELECT n % 5 AS k, logistic_regression(kind, [a, b]) \
               OVER (PARTITION BY n % 5) AS m FROM mails) w \
               JOIN (SELECT n % 5 AS k, logistic_regression(kind, [a, b]) AS m FROM mails GROUP BY k) g USING (k)";
    assert_eq!(row(&mut con, sql), ["3000", "true"]);
}

#[test]
fn errors_say_what_is_wrong() {
    let mut con = connect();
    for (sql, part) in [
        (
            "SELECT logistic_regression(n::VARCHAR, [a]) FROM mails",
            "1000 classes at most",
        ),
        (
            "SELECT logistic_regression((n % 100)::VARCHAR, list_transform(range(30), lambda i: hash(n, i) % 100)) FROM mails",
            "100 classes with 30 inputs are too many",
        ),
        ("SELECT logistic_regression(kind, [a], -1) FROM mails", "not negative"),
        (
            "SELECT logistic_predict(m, [a]) FROM mails, models",
            "logistic_predict: the model has 2 inputs, got 1",
        ),
        (
            "SELECT logistic_proba(m, [1, 'nan'::DOUBLE]) FROM models",
            "logistic_proba: input 2 is NaN",
        ),
        (
            "SELECT logistic_proba(struct_update(m, weights := [[9, -9], [9, 9], [1, 1]]::DOUBLE[][]), [1e308, 1e308]) FROM models",
            "too large for the model",
        ),
        (
            "SELECT logistic_proba(struct_update(m, intercept := [1]::DOUBLE[]), [1, 1]) FROM models",
            "not a model of logistic_regression",
        ),
    ] {
        let error = error(&mut con, sql);
        assert!(error.contains(part), "{sql}: {error}");
    }
}
