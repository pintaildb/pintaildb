//! The metrics and the preparation of data of `pintaildb-ml` through SQL. The expected numbers of `d` are those of
//! scikit-learn 1.10.

use pintaildb::{Connection, Database};

fn connect() -> Connection {
    let mut con = Database::open_in_memory().unwrap().connect().unwrap();
    // y with a prediction p, and the label l with a probability q and a decision d
    con.query(
        "CREATE TABLE d AS SELECT n, y, p, l, q, q > 0.4 AS d, n % 7 AS g FROM (SELECT n, a / 10.0::DOUBLE AS y, \
         a / 10.0::DOUBLE + (b - 44) / 50.0::DOUBLE AS p, a > 60 AS l, \
         greatest(least((a + b - 44) / 150.0::DOUBLE, 1), 0)::DOUBLE AS q \
         FROM (SELECT n, n * 37 % 101 AS a, n * 53 % 89 AS b FROM range(1000) r(n)))",
    )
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

const METRICS: [(&str, f64); 10] = [
    ("mse(y, p)", 0.2644448),
    ("rmse(y, p)", 0.5142419663932534),
    ("mae(y, p)", 0.44544),
    ("r2_score(y, p)", 0.9689416790896521),
    ("accuracy(l, d)", 0.772),
    ("precision_score(l, d)", 0.7131979695431472),
    ("recall_score(l, d)", 0.7095959595959596),
    ("f1_score(l, d)", 0.7113924050632912),
    ("log_loss(l, q)", 0.4445927925269759),
    ("roc_auc(l, q)", 0.876026406448592),
];

#[test]
fn metrics_agree_with_scikit_learn() {
    let mut con = connect();
    for (metric, expected) in METRICS {
        let got: f64 = one(&mut con, &format!("SELECT {metric} FROM d")).parse().unwrap();
        assert!((got - expected).abs() < 1e-12, "{metric}: {got}, not {expected}");
    }
    // labels as 0 and 1
    for (metric, expected) in &METRICS[4..] {
        let metric = metric
            .replace("(l, d)", "(l::INTEGER, d::INTEGER)")
            .replace("(l,", "(l::INTEGER,");
        let got: f64 = one(&mut con, &format!("SELECT {metric} FROM d")).parse().unwrap();
        assert!((got - expected).abs() < 1e-12, "{metric}: {got}, not {expected}");
    }
}

#[test]
fn rows_with_nulls_are_left_out() {
    let mut con = connect();
    con.query(
        "CREATE TABLE holes AS SELECT * FROM d UNION ALL SELECT n, NULL, p, NULL, q, d, g FROM d \
         UNION ALL SELECT n, y, NULL, l, NULL, NULL, g FROM d",
    )
    .unwrap();
    for (metric, _) in METRICS {
        let same = format!("SELECT (SELECT {metric} FROM d) = (SELECT {metric} FROM holes)");
        assert_eq!(one(&mut con, &same), "true", "{metric}");
        let filtered = metric.replacen("(y", "(CASE WHEN g = 3 THEN y END", 1);
        let filtered = filtered.replacen("(l", "(CASE WHEN g = 3 THEN l END", 1);
        let same = format!("SELECT (SELECT {metric} FROM d WHERE g = 3) = (SELECT {filtered} FROM d)");
        assert_eq!(one(&mut con, &same), "true", "{metric}");
        let none = format!("SELECT {metric} FROM d WHERE n < 0");
        assert_eq!(one(&mut con, &none), "NULL", "{metric}");
    }
}

#[test]
fn what_would_divide_by_zero_is_null() {
    let mut con = connect();
    for metric in [
        "r2_score(5, i)",
        "precision_score(true, false)",
        "recall_score(false, true)",
        "f1_score(false, false)",
        "roc_auc(true, i)",
    ] {
        let sql = format!("SELECT {metric} FROM range(9) r(i)");
        assert_eq!(one(&mut con, &sql), "NULL", "{metric}");
    }
    // small whole numbers whose difference does not fit their type
    let sql = "SELECT mse(1::UTINYINT, 2::UTINYINT), mae(127::TINYINT, (-128)::TINYINT)";
    assert_eq!(row(&mut con, sql), ["1.0", "255.0"]);
}

#[test]
fn metrics_of_groups_and_windows() {
    let mut con = connect();
    for (metric, _) in METRICS {
        let of_one = format!(
            "SELECT count(*) = 7 AND bool_and(m = (SELECT {metric} FROM d WHERE d.g = s.g)) \
             FROM (SELECT g, {metric} AS m FROM d GROUP BY g) s"
        );
        assert_eq!(one(&mut con, &of_one), "true", "{metric}");
        if metric.starts_with("f1_score") {
            continue; // of two aggregates
        }
        let window = format!(
            "SELECT count(*) = 1000 AND bool_and(m = (SELECT {metric} FROM d WHERE d.g = s.g)) \
             FROM (SELECT g, {metric} OVER (PARTITION BY g) AS m FROM d) s"
        );
        assert_eq!(one(&mut con, &window), "true", "{metric} OVER");
    }
    // the two that are aggregates take FILTER
    let sql = "SELECT r2_score(y, p) FILTER (g = 3) = (SELECT r2_score(y, p) FROM d WHERE g = 3), \
               roc_auc(l, q) FILTER (g = 3) = (SELECT roc_auc(l, q) FROM d WHERE g = 3) FROM d";
    assert_eq!(row(&mut con, sql), ["true", "true"]);
}

/// The same digits with any number of threads and in any order of the rows.
#[test]
fn every_run_gives_the_same_digits() {
    let mut con = connect();
    let from = |order: &str| format!("(SELECT d.*, i FROM d, range(300) r(i) {order})");
    let sql = |order: &str, group: &str| {
        format!(
            "SELECT string_agg(s::VARCHAR, ' ' ORDER BY k) FROM (SELECT {group} AS k, [mse(y + i, p), r2_score(y + i, p), \
             log_loss(l, q), roc_auc(l, q + i % 3), fit_scaler([y * i, p]).std[1]] AS s FROM {} GROUP BY k)",
            from(order)
        )
    };
    for group in ["1", "n % 50"] {
        con.query("SET threads = 1").unwrap();
        let expected = one(&mut con, &sql("", group));
        con.query("SET threads = 8").unwrap();
        assert_eq!(one(&mut con, &sql("", group)), expected, "{group}: threads");
        assert_eq!(
            one(&mut con, &sql("ORDER BY hash(n, i)", group)),
            expected,
            "{group}: order"
        );
    }
}

#[test]
fn a_split_is_always_the_same() {
    let mut con = connect();
    let sql = "SELECT count(*) FILTER (ml_split(i, 0.8)), count(*) FILTER (ml_split(i, 0.8, seed := 1)), \
               count(*) FILTER (ml_split(i, 0.8) AND ml_split(i, 0.8, seed := 1)), \
               count(*) FILTER (ml_split(i, 0.5) AND NOT ml_split(i, 0.8)), \
               count(*) FILTER (ml_split(i, 0)), count(*) FILTER (ml_split(i, 1)) FROM range(100000) r(i)";
    let counts: Vec<i64> = row(&mut con, sql).iter().map(|v| v.parse().unwrap()).collect();
    assert!((counts[0] - 80_000).abs() < 600, "{counts:?}");
    assert!((counts[1] - 80_000).abs() < 600, "{counts:?}");
    // another seed gives a split that has nothing to do with the first
    assert!((counts[2] - 64_000).abs() < 800, "{counts:?}");
    // a larger share has the rows of a smaller one
    assert_eq!(counts[3..], [0, 0, 100_000]);
    let texts = "SELECT count(*) FILTER (ml_split('customer ' || i, 0.25)) FROM range(100000) r(i)";
    let count: i64 = one(&mut con, texts).parse().unwrap();
    assert!((count - 25_000).abs() < 700, "{count}");
    for fraction in ["80", "-0.1", "NULL"] {
        let error = error(&mut con, &format!("SELECT ml_split(i, {fraction}) FROM range(3) r(i)"));
        assert!(error.contains("between 0 and 1"), "{error}");
    }
}

/// Labels may have any type of numbers, as files and other programs save them.
#[test]
fn labels_of_all_types() {
    let mut con = connect();
    let metrics = |label: &str| {
        format!(
            "SELECT accuracy({label}, d::INTEGER), precision_score({label}, d), recall_score({label}, d), \
             f1_score({label}, d), log_loss({label}, q), roc_auc({label}, q) FROM d"
        )
    };
    let expected = row(&mut con, &metrics("l"));
    for of in [
        "TINYINT",
        "SMALLINT",
        "INTEGER",
        "BIGINT",
        "HUGEINT",
        "UTINYINT",
        "USMALLINT",
        "UINTEGER",
        "UBIGINT",
        "UHUGEINT",
        "FLOAT",
        "DOUBLE",
        "DECIMAL(4, 1)",
        "DECIMAL(38, 10)",
    ] {
        assert_eq!(row(&mut con, &metrics(&format!("l::INTEGER::{of}"))), expected, "{of}");
    }
    // a sum is a HUGEINT, and a label other than 0 is TRUE
    let sums = "SELECT roc_auc(s, q) FROM (SELECT n, sum(3 * l::INTEGER) AS s, any_value(q) AS q FROM d GROUP BY n)";
    assert_eq!(one(&mut con, sums), expected[5]);
    assert_eq!(
        one(&mut con, "SELECT roc_auc(l::INTEGER / 1e300, q) FROM d"),
        expected[5]
    );
}

/// A key that isn't negative stays on its side when its column gets another type of whole numbers, as in an export of the
/// table. For all others the manual says to cast the key to one type.
#[test]
fn a_split_of_keys_of_other_types() {
    let mut con = connect();
    let sides = |con: &mut Connection, key: &str| {
        let sql = format!("SELECT string_agg(ml_split({key}, 0.5)::INTEGER, '' ORDER BY i) FROM range(100) r(i)");
        one(con, &sql)
    };
    let expected = sides(&mut con, "i");
    for of in [
        "TINYINT",
        "SMALLINT",
        "INTEGER",
        "HUGEINT",
        "UTINYINT",
        "USMALLINT",
        "UINTEGER",
        "UBIGINT",
        "UHUGEINT",
        "DECIMAL(4, 0)",
        "DECIMAL(9, 0)",
        "DECIMAL(18, 0)",
        "DECIMAL(38, 0)",
    ] {
        assert_eq!(sides(&mut con, &format!("i::{of}")), expected, "{of}");
    }
    let large = sides(&mut con, "i * 90000000000000000");
    for of in ["HUGEINT", "UBIGINT", "DECIMAL(38, 0)"] {
        assert_eq!(
            sides(&mut con, &format!("(i * 90000000000000000)::{of}")),
            large,
            "{of}"
        );
    }
    // the others, cast to one type
    let negative = sides(&mut con, "(-i)::BIGINT");
    for of in ["INTEGER", "HUGEINT", "DECIMAL(9, 2)", "DOUBLE", "VARCHAR"] {
        assert_eq!(sides(&mut con, &format!("(-i)::{of}::BIGINT")), negative, "{of}");
    }
}

/// Saved splits must stay as they are from release to release: if this fails, `hash` gives other values, which breaks them.
#[test]
fn splits_do_not_change_between_releases() {
    let mut con = connect();
    let sql = "SELECT string_agg(ml_split(i, 0.5)::INTEGER, '' ORDER BY i), \
               string_agg(ml_split('k' || i, 0.5, seed := 7)::INTEGER, '' ORDER BY i) FROM range(40) r(i)";
    assert_eq!(
        row(&mut con, sql),
        [
            "1101111111101000000001100000011100001101",
            "1010011001001001011001011001100111011100"
        ]
    );
}

#[test]
fn categories_become_columns() {
    let mut con = connect();
    // a column named like nothing in the macro, and those that a lambda is likely to use
    for name in ["c", "x", "value", "categories", "category"] {
        let sql = format!(
            "SELECT string_agg(one_hot({name}, ['a', 'b', 'c'])::VARCHAR, ' ' ORDER BY i) \
             FROM (VALUES (1, 'b'), (2, 'z'), (3, NULL), (4, 'a')) t(i, {name})"
        );
        assert_eq!(
            one(&mut con, &sql),
            "[0.0, 1.0, 0.0] [0.0, 0.0, 0.0] [1.0, 0.0, 0.0]",
            "{name}"
        );
    }
    // beside other inputs of a model; the last category follows from the others
    let sql = "SELECT m.rank, round(linear_predict(m, [10.0] || one_hot('b', ['a', 'b', 'c'])), 6) FROM (SELECT \
               linear_regression(2 * i + 5 * (i % 3), [i] || one_hot(['a', 'b', 'c'][i % 3 + 1], ['a', 'b', 'c'])) AS m \
               FROM range(90) r(i))";
    assert_eq!(row(&mut con, sql), ["3", "25.0"]);
}

#[test]
fn a_scaler_is_fitted_saved_and_used() {
    let mut con = connect();
    con.query("CREATE TABLE scalers AS SELECT fit_scaler([y, p]) AS scaler FROM d")
        .unwrap();
    let expected = [
        5.001,
        5.0022,
        2.917954591833124,
        2.960995096247207,
        -1.3711659568651773,
        -1.0139158973295885,
    ];
    let sql = "SELECT unnest(scaler.mean || scaler.std || scale(scaler, [1, 2])) FROM scalers";
    let result = con.query(sql).unwrap();
    assert_eq!(result.row_count(), expected.len());
    for (at, expected) in expected.iter().enumerate() {
        let got: f64 = result.value(0, at).try_to_string().unwrap().parse().unwrap();
        assert!((got - expected).abs() < 1e-12, "{at}: {got}, not {expected}");
    }
    // scaled values have mean 0 and deviation 1, also of timestamps; a constant gives 0
    let sql = "SELECT list_transform(s.mean, lambda v: round(abs(v), 6)), list_transform(s.std, lambda v: round(v, 6)) \
               FROM (SELECT fit_scaler(scale(f, [1.7e9 + n, 0.1])) AS s FROM d, (SELECT fit_scaler([1.7e9 + n, 0.1]) AS f \
               FROM d))";
    assert_eq!(row(&mut con, sql), ["[0.0, 0.0]", "[1.0, 0.0]"]);
    for (sql, expected) in [
        ("SELECT scale(scaler, [NULL, 5.0022])[1] IS NULL FROM scalers", "true"),
        (
            "SELECT round(scale(scaler, [NULL, 5.0022])[2], 9) + 0 FROM scalers",
            "0.0",
        ),
        ("SELECT scale(scaler, NULL) IS NULL FROM scalers", "true"),
        ("SELECT scale(NULL, [1]) IS NULL", "true"),
        ("SELECT fit_scaler([i]) IS NULL FROM range(0) r(i)", "true"),
        (
            "SELECT fit_scaler(x).mean FROM (VALUES ([1, 2]), ([3, 6]), ([9, NULL]), (NULL)) t(x)",
            "[2.0, 4.0]",
        ),
        (
            "SELECT len(scale(scaler, [i, i])) FROM scalers, range(5000) r(i) WHERE i = 4999",
            "2",
        ),
    ] {
        assert_eq!(one(&mut con, sql), expected, "{sql}");
    }
}

#[test]
fn errors_say_what_is_wrong() {
    let mut con = connect();
    for (sql, part) in [
        (
            "SELECT scale(scaler, [1]) FROM (SELECT fit_scaler([y, p]) AS scaler FROM d)",
            "has 2 inputs, got 1",
        ),
        ("SELECT fit_scaler([y, 'nan'::DOUBLE]) FROM d", "input 2 is"),
        (
            "SELECT fit_scaler(CASE WHEN n < 5 THEN [y] ELSE [y, p] END) FROM d",
            "same length",
        ),
        ("SELECT fit_scaler([]) FROM d", "is empty"),
        ("SELECT roc_auc(l, 'nan'::DOUBLE) FROM d", "NaN"),
    ] {
        let error = error(&mut con, sql);
        assert!(error.contains(part), "{sql}: {error}");
    }
    // NaN is in the average, as it is in avg
    for metric in [
        "mse(y, 'nan'::DOUBLE)",
        "r2_score(y, 'nan'::DOUBLE)",
        "log_loss(l, 'nan'::DOUBLE)",
    ] {
        assert_eq!(
            one(&mut con, &format!("SELECT isnan({metric}) FROM d")),
            "true",
            "{metric}"
        );
    }
}

/// A function of the user's comes first, and the macros don't use a function of the user's in their place.
#[test]
fn functions_of_the_user() {
    let mut con = connect();
    con.query("CREATE MACRO avg(x) AS 42").unwrap();
    con.query("CREATE MACRO mse(a, b) AS 'mine'").unwrap();
    let sql = "SELECT mse(1, 2), mae(y, p) < 1, RMSE(y, p) < 1 FROM d LIMIT 1";
    assert_eq!(row(&mut con, sql), ["mine", "true", "true"]);
    con.query("DROP MACRO mse").unwrap();
    assert_eq!(one(&mut con, "SELECT mse(1, 2)"), "1.0");
    // in a view, and in a macro of the user's
    con.query("CREATE VIEW v AS SELECT mae(y, p) AS m FROM d").unwrap();
    con.query("CREATE MACRO error_of(a, b) AS mae(a, b)").unwrap();
    assert_eq!(
        one(&mut con, "SELECT m = (SELECT error_of(y, p) FROM d) FROM v"),
        "true"
    );
}

/// The names are short ones that users have for things of their own: all of those still work.
#[test]
fn names_of_the_user() {
    let mut con = connect();
    con.query("CREATE TABLE scale(accuracy INTEGER, mse INTEGER)").unwrap();
    con.query("INSERT INTO scale VALUES (1, 2)").unwrap();
    assert_eq!(
        row(&mut con, "SELECT accuracy, scale.mse, mse AS rmse FROM scale"),
        ["1", "2", "2"]
    );
    // each can be created without OR REPLACE, is used, and leaves the function of the system when dropped
    for name in [
        "mse",
        "rmse",
        "mae",
        "accuracy",
        "precision_score",
        "recall_score",
        "f1_score",
        "log_loss",
        "ml_split",
        "one_hot",
        "scale",
        "r2_score",
        "roc_auc",
        "fit_scaler",
    ] {
        con.query(&format!("CREATE MACRO {name}(a, b) AS 'mine ' || a || b"))
            .unwrap();
        assert_eq!(one(&mut con, &format!("SELECT {name}(1, 2)")), "mine 12", "{name}");
        con.query(&format!("DROP MACRO {name}")).unwrap();
    }
    assert_eq!(one(&mut con, "SELECT mse(1, 2)"), "1.0");
    // of another schema on the search path, a temporary one, and one of an attached database
    con.query("CREATE SCHEMA other").unwrap();
    con.query("CREATE MACRO other.mse(a, b) AS 'other'").unwrap();
    assert_eq!(row(&mut con, "SELECT mse(1, 2), other.mse(1, 2)"), ["1.0", "other"]);
    con.query("SET search_path = 'main,other'").unwrap();
    assert_eq!(one(&mut con, "SELECT mse(1, 2)"), "other");
    con.query("RESET search_path").unwrap();
    con.query("CREATE TEMP MACRO mae(a, b) AS 'temporary'").unwrap();
    assert_eq!(one(&mut con, "SELECT mae(1, 2)"), "temporary");
    con.query("ATTACH ':memory:' AS second").unwrap();
    con.query("CREATE MACRO second.accuracy(a, b) AS 'second'").unwrap();
    assert_eq!(one(&mut con, "SELECT accuracy(1, 2)"), "0.0");
    assert_eq!(one(&mut con, "SELECT second.accuracy(1, 2)"), "second");
    con.query("USE second").unwrap();
    assert_eq!(row(&mut con, "SELECT accuracy(1, 2), mse(1, 2)"), ["second", "1.0"]);
}

/// A plain name must not find the macro of an attached database that the same statement names, nor may one of the system,
/// such as `abs`.
#[test]
fn a_plain_name_beside_one_of_an_attached_database() {
    let mut con = connect();
    con.query("ATTACH ':memory:' AS second").unwrap();
    con.query("CREATE MACRO second.accuracy(a, b) AS 'second'").unwrap();
    con.query("CREATE MACRO second.abs(a) AS 'second'").unwrap();
    let sql = "SELECT accuracy(1, 2), second.accuracy(1, 2), abs(-1), second.abs(-1)";
    assert_eq!(row(&mut con, sql), ["0.0", "second", "1", "second"]);
}

/// A macro of an attached database uses the macros beside it, as it does when its file is opened alone: attaching a file
/// must not change what its macros compute. What is not beside it is the function of the system.
#[test]
fn a_macro_of_an_attached_database_uses_those_beside_it() {
    let mut con = connect();
    con.query("ATTACH ':memory:' AS second").unwrap();
    con.query("CREATE MACRO second.accuracy(a, b) AS 'second'").unwrap();
    con.query("CREATE MACRO second.judge(a, b) AS accuracy(a, b) || ' ' || mse(a, b)")
        .unwrap();
    let sql = "SELECT second.judge(1, 2), accuracy(1, 2)";
    assert_eq!(row(&mut con, sql), ["second 1.0", "0.0"]);
    con.query("USE second").unwrap();
    assert_eq!(one(&mut con, "SELECT judge(1, 2)"), "second 1.0");
}

/// Saved views and macros mean the same when the file is opened again.
#[test]
fn saved_views_and_macros() {
    let directory = std::env::temp_dir().join(format!("pintail-ml-names-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let file = directory.join("names.db");
    {
        let mut con = Database::open(&file, false).unwrap().connect().unwrap();
        con.query("CREATE MACRO mse(a, b) AS 'mine'").unwrap();
        con.query("CREATE MACRO two(a, b) AS mse(a, b) || ' ' || mae(a, b)")
            .unwrap();
        con.query("CREATE VIEW v AS SELECT mse(1, 2) AS a, mae(1, 3) AS b, two(1, 4) AS c")
            .unwrap();
        assert_eq!(row(&mut con, "FROM v"), ["mine", "2.0", "mine 3.0"]);
    }
    {
        let mut con = Database::open(&file, false).unwrap().connect().unwrap();
        assert_eq!(row(&mut con, "FROM v"), ["mine", "2.0", "mine 3.0"]);
    }
    std::fs::remove_dir_all(directory).unwrap();
}
