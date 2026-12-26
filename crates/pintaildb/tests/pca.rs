//! `pca` and `pca_transform` through SQL. The expected numbers are those of scikit-learn 1.10 (`PCA`).

use pintaildb::{Connection, Database};

/// 3000 rows of four inputs, three of which mostly follow one number.
fn connect() -> Connection {
    let mut con = Database::open_in_memory().unwrap().connect().unwrap();
    con.query(
        "CREATE TABLE d AS SELECT n, t + (n * 37 % 101) / 50.0::DOUBLE AS a, 2 * t - (n * 53 % 89) / 30.0::DOUBLE AS b, \
         5 - t / 2 + (n * 31 % 97) / 20.0::DOUBLE AS c, (n * 17 % 23) / 4.0::DOUBLE AS e \
         FROM (SELECT n, (n * 7919 % 1009) / 100.0::DOUBLE AS t FROM range(3000) r(n))",
    )
    .unwrap();
    con.query("CREATE TABLE models AS SELECT pca([a, b, c, e]) AS m FROM d")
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

/// Checks a list of numbers, or a list of lists.
fn near(got: &str, expected: &[f64]) {
    let numbers = got.split(|c: char| "[], ".contains(c)).filter(|part| !part.is_empty());
    let numbers: Vec<f64> = numbers.map(|part| part.parse().unwrap()).collect();
    assert_eq!(numbers.len(), expected.len(), "{got}");
    for (got, expected) in numbers.iter().zip(expected) {
        assert!(
            (got - expected).abs() <= 1e-12 * expected.abs().max(1.0),
            "{got}, not {expected}"
        );
    }
}

const MEAN: [f64; 4] = [
    6.040699999999999,
    8.61359999999999,
    4.8803833333333415,
    2.7509166666666665,
];
const COMPONENTS: [f64; 16] = [
    0.4337776998222233,
    0.8719315908083093,
    -0.2270925920483231,
    0.0010782969010325054,
    0.00013236527607397893,
    -0.00014185752758682235,
    0.004456390275339223,
    0.9999900514213077,
    0.08150440081771947,
    0.21303714144201344,
    0.973629062370897,
    -0.00431948148838516,
    0.8973259843912467,
    -0.4408519674370858,
    0.021343479783207164,
    -0.00027643059762405087,
];
const VARIANCE: [f64; 4] = [
    45.11883818618514,
    2.7522376450385693,
    1.89589213311565,
    0.421351699437547,
];
const RATIO: [f64; 4] = [
    0.8989908107792134,
    0.05483821063300071,
    0.0377755650282111,
    0.008395413559574797,
];
/// of the inputs 1, 2, 3 and 4
const TRANSFORMED: [f64; 4] = [
    -7.524782012565107,
    1.240962160026264,
    -3.655972925909763,
    -1.6480117261910463,
];

/// of the three rows of [`more_inputs_than_rows`]
const FEW_COMPONENTS: [f64; 8] = [
    -0.2865886281124455,
    -0.47420492548942106,
    0.6440924295380956,
    -0.5273913054743247,
    -0.6704569545145163,
    -0.2315398481898968,
    0.10228097529802842,
    0.6974348521083559,
];
const FEW_VARIANCE: [f64; 2] = [9.555050463303894, 3.444949536696106];

#[test]
fn the_model_is_that_of_scikit_learn() {
    let mut con = connect();
    let model = row(
        &mut con,
        "SELECT m.mean, m.components, m.variance, m.ratio, m.n FROM models",
    );
    for (got, expected) in model.iter().zip([&MEAN[..], &COMPONENTS, &VARIANCE, &RATIO, &[3000.0]]) {
        near(got, expected);
    }
    near(
        &one(&mut con, "SELECT pca_transform(m, [1, 2, 3, 4]) FROM models"),
        &TRANSFORMED,
    );
    // the first ones only
    let sql =
        "SELECT m.components, m.ratio, pca_transform(m, [1, 2, 3, 4]) FROM (SELECT pca([a, b, c, e], 2) AS m FROM d)";
    let first = row(&mut con, sql);
    near(&first[0], &COMPONENTS[..8]);
    near(&first[1], &RATIO[..2]);
    near(&first[2], &TRANSFORMED[..2]);
    // how many may come from a table
    for ty in ["TINYINT", "INTEGER", "BIGINT", "UINTEGER"] {
        let sql = format!("SELECT m.components FROM (SELECT pca([a, b, c, e], k) AS m FROM d, (SELECT 2::{ty} AS k))");
        assert_eq!(one(&mut con, &sql), first[0], "{ty}");
    }
}

/// Along the components the rows vary as the model says, around 0, and each on its own.
#[test]
fn transformed_rows_vary_as_the_model_says() {
    let mut con = connect();
    let sql = "SELECT list_transform([avg(t[1]), avg(t[4]), corr(t[1], t[2]), corr(t[2], t[4])], lambda v: abs(v) < 1e-10), \
               abs(var_samp(t[1]) / any_value(m.variance[1]) - 1) < 1e-10, \
               abs(var_samp(t[4]) / any_value(m.variance[4]) - 1) < 1e-10 \
               FROM (SELECT m, pca_transform(m, [a, b, c, e]) AS t FROM d, models)";
    assert_eq!(row(&mut con, sql), ["[true, true, true, true]", "true", "true"]);
}

/// The same digits with any number of threads, in any order of the rows, and where groups spill.
#[test]
fn every_run_gives_the_same_digits() {
    let mut con = connect();
    con.query("CREATE TABLE big AS SELECT n + 3000 * i AS n, a + i / 7.0::DOUBLE AS a, b, c * i AS c, e FROM d, range(60) r(i)")
        .unwrap();
    let directory = std::env::temp_dir().join(format!("pintail-pca-{}", std::process::id()));
    con.query(&format!("SET temp_directory = '{}'", directory.display()))
        .unwrap();
    let models = |con: &mut Connection, from: &str, group: &str| {
        let sql = format!(
            "SELECT string_agg(m::VARCHAR, ' ' ORDER BY k) FROM (SELECT {group} AS k, pca([a, b, c, e], 3) AS m \
             FROM {from} GROUP BY k)"
        );
        one(con, &sql)
    };
    for group in ["1", "n % 50", "n % 20011"] {
        con.query("SET threads = 1").unwrap();
        let first = models(&mut con, "big", group);
        assert!(first.contains("components"), "{first:.200}");
        con.query("SET threads = 8").unwrap();
        assert!(models(&mut con, "big", group) == first, "threads, {group}");
        let shuffled = "(SELECT * FROM big ORDER BY hash(n))";
        assert!(models(&mut con, shuffled, group) == first, "order, {group}");
        con.query("SET memory_limit = '100MB'").unwrap();
        assert!(models(&mut con, "big", group) == first, "limit, {group}");
        con.query("RESET memory_limit").unwrap();
    }
    let _ = std::fs::remove_dir_all(directory);
}

/// A timestamp in seconds keeps the digits of how it varies.
#[test]
fn large_values_keep_their_digits() {
    let mut con = connect();
    let sql = "SELECT list_transform(range(1, 5), lambda i: abs(p.variance[i] / q.variance[i] - 1) < 1e-12) \
               FROM (SELECT pca([a, b, c, n / 1024]) AS p, pca([a, b, c, 1700000000 + n / 1024]) AS q FROM d)";
    assert_eq!(one(&mut con, sql), "[true, true, true, true]");
}

#[test]
fn nulls_constants_and_few_rows() {
    let mut con = connect();
    assert_eq!(one(&mut con, "SELECT pca([a, b]) FROM d WHERE n < 0"), "NULL");
    let sql = "SELECT m.n, m.mean FROM (SELECT pca([x, y]) AS m FROM (VALUES (1, 2), (3, 4), (NULL, 9)) t(x, y))";
    assert_eq!(row(&mut con, sql), ["2", "[2.0, 3.0]"]);
    let sql = "SELECT pca_transform(m, NULL), pca_transform(m, [1, 2, NULL, 4]), \
               pca_transform(CASE WHEN m IS NULL THEN m END, [1, 2, 3, 4]) FROM models";
    assert_eq!(row(&mut con, sql), ["NULL"; 3]);
    let sql = "SELECT list_bool_or(list_transform(list_concat(pca_transform(m, [1, 'nan'::DOUBLE, 3, 4]), \
               pca_transform(m, ['inf'::DOUBLE, 2, 3, 4])), lambda v: isfinite(v))) FROM models";
    assert_eq!(one(&mut con, sql), "false");
    // one row, or the same ones: no variance, and still two directions
    for from in ["range(1)", "range(9)"] {
        let sql = format!(
            "SELECT m.variance, m.ratio, len(m.components), pca_transform(m, [3, 4]) \
             FROM (SELECT pca([3, 4]) AS m FROM {from})"
        );
        assert_eq!(row(&mut con, &sql), ["[0.0, 0.0]", "[0.0, 0.0]", "2", "[0.0, 0.0]"]);
    }
    // two inputs that say the same, and one that says nothing: a direction, its first weight positive
    let sql = "SELECT list_transform(m.components[1], lambda w: round(w, 12)), m.ratio[1] \
               FROM (SELECT pca([-a, a, 7]) AS m FROM d)";
    assert_eq!(row(&mut con, sql), ["[0.707106781187, -0.707106781187, 0.0]", "1.0"]);
}

/// In a window, each row gets the model of its frame, also where that grows from row to row.
#[test]
fn models_of_windows() {
    let mut con = connect();
    let sql = "SELECT count(*), bool_and(w.m = (SELECT pca([a, b], 2) FROM d WHERE n <= w.n)) FROM \
               (SELECT n, pca([a, b], 2) OVER (ORDER BY n) AS m FROM d WHERE n < 40) w";
    assert_eq!(row(&mut con, sql), ["40", "true"]);
    let sql = "SELECT bool_and(w.m = g.m) FROM (SELECT n % 5 AS k, pca([a, b]) OVER (PARTITION BY n % 5) AS m FROM d) w \
               JOIN (SELECT n % 5 AS k, pca([a, b]) AS m FROM d GROUP BY k) g USING (k)";
    assert_eq!(one(&mut con, sql), "true");
}

/// Large inputs give a model as long as its numbers are DOUBLEs, and an error beyond.
#[test]
fn inputs_near_the_largest_double() {
    let mut con = connect();
    let sql =
        "SELECT isfinite(m.variance[1]), m.ratio FROM (SELECT pca([x, 0]) AS m FROM (VALUES (-9e153), (9e153)) t(x))";
    assert_eq!(row(&mut con, sql), ["true", "[1.0, 0.0]"]);
    // the squares fit, their sum over the rows or the inputs does not
    for sql in [
        "SELECT pca([x]) FROM (VALUES (-1.3e154), (1.3e154)) t(x)",
        "SELECT pca([x, x]) FROM (VALUES (-9e153), (9e153)) t(x)",
        "SELECT pca([x]) FROM (VALUES (-1e200), (1e200)) t(x)",
    ] {
        let error = error(&mut con, sql);
        assert!(error.contains("too large to multiply"), "{sql}: {error}");
    }
}

/// Three rows vary along two directions at most, however many inputs they have.
#[test]
fn more_inputs_than_rows() {
    let mut con = connect();
    let sql = "SELECT m.components[1:2], m.variance[1:2], list_transform(m.variance[3:], lambda v: v < 1e-14), \
               len(m.components) FROM (SELECT pca(x) AS m FROM (VALUES ([1, 2, 3, 4]), ([2, 1, 5, 0]), ([4, 4, 1, 3])) t(x))";
    let model = row(&mut con, sql);
    near(&model[0], &FEW_COMPONENTS);
    near(&model[1], &FEW_VARIANCE);
    assert_eq!(model[2..], ["[true, true]", "4"]);
}

/// What the models of many groups take counts: they fit or end with an error, and give back what they took.
#[test]
fn many_groups_keep_to_the_limit() {
    let mut con = connect();
    con.query("SET threads = 4").unwrap();
    con.query("SET memory_limit = '50MB'").unwrap();
    con.query("SET temp_directory = ''").unwrap();
    // 3000 groups of 40 inputs: some 160 MB
    let sql = "SELECT count(m) FROM (SELECT n, pca(list_resize([a, b, c, e], 40, 1), 2) AS m FROM d GROUP BY n)";
    let error = error(&mut con, sql);
    assert!(error.contains("Out of Memory"), "{error}");
    let held = "SELECT memory_usage_bytes FROM pintaildb_memory() WHERE tag = 'HASH_TABLE'";
    assert_eq!(one(&mut con, held), "0");
}

#[test]
fn errors_say_what_is_wrong() {
    let mut con = connect();
    for (sql, part) in [
        ("SELECT pca([]) FROM d", "the list of inputs is empty"),
        (
            "SELECT pca(CASE WHEN n > 9 THEN [a] ELSE [a, b] END) FROM d",
            "the same length, got",
        ),
        ("SELECT pca([a, 'inf'::DOUBLE]) FROM d", "input 2 is inf"),
        (
            "SELECT pca(list_resize([a], 1001, 1)) FROM d",
            "1000 inputs at most, got 1001",
        ),
        ("SELECT pca([a, b], 0) FROM d", "at least 1, got 0"),
        ("SELECT pca([a, b], 3) FROM d", "2 inputs have no 3 components"),
        (
            "SELECT pca([a, b], 5000000000) FROM d",
            "2 inputs have no 5000000000 components",
        ),
        (
            "SELECT pca([a, b], 1 + (n % 2)::INTEGER) FROM d",
            "the same for all rows",
        ),
        (
            "SELECT pca_transform(m, [1]) FROM models",
            "the model has 4 inputs, got 1",
        ),
    ] {
        let error = error(&mut con, sql);
        assert!(error.contains(part), "{sql}: {error}");
    }
}
