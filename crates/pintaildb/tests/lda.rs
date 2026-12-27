//! `lda`, `lda_predict`, `lda_proba` and `lda_transform` through SQL. The expected numbers are those of scikit-learn 1.10
//! (`LinearDiscriminantAnalysis`).

use pintaildb::{Connection, Database};

/// 3000 mails of three kinds, with three inputs.
fn connect() -> Connection {
    let mut con = Database::open_in_memory().unwrap().connect().unwrap();
    con.query(
        "CREATE TABLE mails AS SELECT n, ['ham', 'news', 'spam'][1 + c] AS kind, c, \
         c * 1.5::DOUBLE + (n * 37 % 101) / 20.0::DOUBLE AS a, (n * 53 % 89) / 10.0::DOUBLE - c * (n % 2) AS b, \
         c * c * 0.7::DOUBLE + (n * 29 % 97) / 15.0::DOUBLE \
         + 0.3::DOUBLE * (c * 1.5::DOUBLE + (n * 37 % 101) / 20.0::DOUBLE) AS d \
         FROM (SELECT n, (n * 7 + n // 11) % 3 AS c FROM range(3000) r(n))",
    )
    .unwrap();
    con.query("CREATE TABLE models AS SELECT lda(kind, [a, b, d]) AS m FROM mails")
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

fn numbers(got: &str) -> Vec<f64> {
    let parts = got.split(|c: char| "[], ".contains(c)).filter(|part| !part.is_empty());
    parts.map(|part| part.parse().unwrap()).collect()
}

/// Checks a list of numbers, or a list of lists.
fn near(got: &str, expected: &[f64], tolerance: f64) {
    let numbers = numbers(got);
    assert_eq!(numbers.len(), expected.len(), "{got}");
    for (got, expected) in numbers.iter().zip(expected) {
        assert!(
            (got - expected).abs() <= tolerance * expected.abs().max(1e-3),
            "{got}, not {expected}"
        );
    }
}

const MEANS: [f64; 9] = [
    2.4812557286892756,
    4.398900091659028,
    3.9413825236785804,
    4.002887259395049,
    3.89596700274977,
    5.098910785212343,
    5.522371638141808,
    3.4157701711491426,
    7.662008964955176,
];
const CENTER: [f64; 3] = [3.8638333333333326, 3.9479333333333324, 5.376827777777778];
const WEIGHTS: [f64; 9] = [
    -0.5644871307674467,
    0.06886923940945577,
    -0.2951093322781278,
    0.09261134819744808,
    -0.0074312456657216345,
    -0.09149529391304417,
    0.6293599985132867,
    -0.0819423608489168,
    0.5156303755190322,
];
const BIAS: [f64; 3] = [-1.6290767284235323, -1.0308637033430958, -2.4323718333414988];
const COMPONENTS: [f64; 6] = [
    0.45686898257814973,
    -0.05775996879848374,
    0.31193862064405814,
    0.5203869213952494,
    -0.04393069203206247,
    -0.43546328980473653,
];
const RATIO: [f64; 2] = [0.9797552512207671, 0.02024474877923285];
/// of the inputs 2, 3 and 4
const PROBABILITIES: [f64; 3] = [0.6885317569491605, 0.2988789756768228, 0.012589267374016562];
const PLACE: [f64; 2] = [-1.226260796803289, -0.32871316938792977];
const ACCURACY: f64 = 0.6193333333333333;

#[test]
fn the_model_is_that_of_scikit_learn() {
    let mut con = connect();
    let model = row(
        &mut con,
        "SELECT m.classes, m.n, m.mean, m.center, m.weights, m.bias, m.components, m.ratio FROM models",
    );
    assert_eq!(model[..2], ["[ham, news, spam]", "[1091, 1091, 818]"]);
    near(&model[2], &MEANS, 1e-13);
    near(&model[3], &CENTER, 1e-13);
    near(&model[4], &WEIGHTS, 1e-10);
    near(&model[5], &BIAS, 1e-10);
    near(&model[6], &COMPONENTS, 1e-10);
    near(&model[7], &RATIO, 1e-10);
    let sql = "SELECT avg((lda_predict(m, [a, b, d]) = kind)::INTEGER) FROM mails, models";
    near(&one(&mut con, sql), &[ACCURACY], 1e-12);
    let sql = "SELECT lda_predict(m, [2, 3, 4]), map_keys(lda_proba(m, [2, 3, 4])), \
               map_values(lda_proba(m, [2, 3, 4])), lda_transform(m, [2, 3, 4]) FROM models";
    let given = row(&mut con, sql);
    assert_eq!(given[..2], ["ham", "[ham, news, spam]"]);
    near(&given[2], &PROBABILITIES, 1e-10);
    near(&given[3], &PLACE, 1e-10);
}

#[test]
fn any_order_of_the_rows_and_any_number_of_threads() {
    let mut con = connect();
    con.query("CREATE TABLE many AS SELECT mails.* FROM mails, range(100)")
        .unwrap();
    let mut models = Vec::new();
    for (threads, order) in [(1, "n"), (8, "hash(n)")] {
        con.query(&format!("SET threads = {threads}")).unwrap();
        let sql = format!("SELECT lda(kind, [a, b, d]) FROM (SELECT * FROM many ORDER BY {order})");
        models.push(one(&mut con, &sql));
    }
    assert_eq!(models[0], models[1]);
}

/// Every row has another model, the same one, or one of its group's.
#[test]
fn models_of_groups() {
    let mut con = connect();
    con.query("CREATE TABLE by_group AS SELECT n % 5 AS g, lda(kind, [a, b, d]) AS m FROM mails GROUP BY g")
        .unwrap();
    let joined = "SELECT string_agg(lda_predict(m, [a, b, d]) || lda_transform(m, [a, b, d])::VARCHAR, '' ORDER BY n) \
                  FROM mails JOIN by_group ON g = n % 5";
    let alone: Vec<String> = (0..5)
        .map(|g| {
            let model = format!("(SELECT m FROM by_group WHERE g = {g})");
            format!(
                "SELECT n, lda_predict({model}, [a, b, d]) || lda_transform({model}, [a, b, d])::VARCHAR AS p \
                 FROM mails WHERE n % 5 = {g}"
            )
        })
        .collect();
    let alone = format!(
        "SELECT string_agg(p, '' ORDER BY n) FROM ({})",
        alone.join(" UNION ALL ")
    );
    assert_eq!(one(&mut con, joined), one(&mut con, &alone));
}

/// Finite inputs whose sums with the weights are not: an error, not probabilities that are NaN.
#[test]
fn inputs_too_large_for_the_model() {
    let mut con = connect();
    con.query("CREATE TABLE small AS SELECT lda(kind, [a / 1000, b / 1000, d / 1000]) AS m FROM mails")
        .unwrap();
    for function in ["lda_predict", "lda_proba", "lda_transform"] {
        let error = error(
            &mut con,
            &format!("SELECT {function}(m, [1e307, 1e307, 1e307]) FROM small"),
        );
        let message = format!("{function}: the inputs are too large for the model");
        assert!(error.contains(&message), "{error}");
    }
    let sql = "SELECT lda_predict(m, [1e300, 1e300, 1e300]), lda_proba(m, [1e300, 1e300, 1e300])['spam'], \
               isfinite(lda_transform(m, [1e300, 1e300, 1e300])[1]) FROM small";
    assert_eq!(row(&mut con, sql), ["spam", "1.0", "true"]);
}

/// Inputs that add nothing, and inputs far from 0, leave the probabilities as they are.
#[test]
fn inputs_that_add_nothing_and_large_values() {
    let mut con = connect();
    for inputs in ["[a, b, d, 7]", "[a, b, d, a + b]", "[a + 1700000000, b, d]"] {
        let model = format!("(SELECT lda(kind, {inputs}) FROM mails)");
        let sql = format!(
            "SELECT max(abs(lda_proba({model}, {inputs})['ham'] - lda_proba(m, [a, b, d])['ham'])) < 1e-6 \
             FROM mails, models"
        );
        assert_eq!(one(&mut con, &sql), "true", "{inputs}");
    }
}

#[test]
fn labels_of_other_types_and_one_class() {
    let mut con = connect();
    let sql = "SELECT lda_predict(lda(c = 2, [a, b]), [9, 3]), lda_predict(lda(c, [a, b]), [9, 3]), \
               typeof(lda_proba(lda(c, [a, b]), [9, 3])) FROM mails";
    assert_eq!(row(&mut con, sql), ["true", "2", "MAP(BIGINT, DOUBLE)"]);
    let sql = "SELECT lda_predict(lda('x', [a, b]), [9, 3]), len((lda('x', [a, b])).components) FROM mails";
    assert_eq!(row(&mut con, sql), ["x", "0"]);
    let sql = "SELECT lda_predict(lda(c, [n]), [3000]) IN (0, 1, 2) FROM mails WHERE n < 3";
    assert_eq!(one(&mut con, sql), "true");
}

#[test]
fn nulls_and_errors() {
    let mut con = connect();
    let sql = "SELECT lda(kind, [a, b]) IS NULL FROM mails WHERE false";
    assert_eq!(one(&mut con, sql), "true");
    let sql = "SELECT lda_predict(m, [1, NULL, 2]), lda_transform(m, NULL) FROM models";
    assert_eq!(row(&mut con, sql), ["NULL", "NULL"]);
    let sql = "SELECT lda(kind, [a, b]) = lda(CASE WHEN n >= 0 THEN kind END, [a, b]) FROM mails \
               WHERE n % 2 = 0";
    assert_eq!(one(&mut con, sql), "true");
    let cases = [
        (
            "SELECT lda_predict(m, [1, 2]) FROM models",
            "the model has 3 inputs, got 2",
        ),
        (
            "SELECT lda_transform(m, [1, 2, 'nan'::DOUBLE]) FROM models",
            "input 3 is NaN",
        ),
        ("SELECT lda(kind, [a, 'inf'::DOUBLE]) FROM mails", "lda"),
        (
            "SELECT lda(kind, CASE WHEN n % 2 = 0 THEN [a] ELSE [a, b] END) FROM mails",
            "lda",
        ),
        ("SELECT lda(n, [a]) FROM mails", "classes at most"),
    ];
    for (sql, message) in cases {
        let error = error(&mut con, sql);
        assert!(error.contains(message), "{sql}: {error}");
    }
    // a frame that grows finishes the same state again and again
    let sql = "SELECT count(DISTINCT m) > 1 FROM (SELECT lda(kind, [a, b]) OVER (ORDER BY n) AS m FROM mails \
               WHERE n < 50)";
    assert_eq!(one(&mut con, sql), "true");
}
