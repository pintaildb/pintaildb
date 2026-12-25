//! `naive_bayes`, `naive_bayes_predict` and `naive_bayes_proba` through SQL. The expected numbers are those of
//! scikit-learn 1.10 (`GaussianNB`).

use pintaildb::{Connection, Database};

/// 3000 mails of three kinds, with two inputs.
fn connect() -> Connection {
    let mut con = Database::open_in_memory().unwrap().connect().unwrap();
    con.query(
        "CREATE TABLE mails AS SELECT n, ['ham', 'news', 'spam'][1 + c] AS kind, c, \
         c * 1.5::DOUBLE + (n * 37 % 101) / 20.0::DOUBLE AS a, (n * 53 % 89) / 10.0::DOUBLE - c * (n % 2) AS b \
         FROM (SELECT n, (n * 7 + n // 11) % 3 AS c FROM range(3000) r(n))",
    )
    .unwrap();
    con.query("CREATE TABLE models AS SELECT naive_bayes(kind, [a, b]) AS m FROM mails")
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

const COUNTS: &str = "[1091, 1091, 818]";
const MEANS: [f64; 6] = [
    2.4812557286892756,
    4.398900091659028,
    4.002887259395049,
    3.89596700274977,
    5.522371638141808,
    3.4157701711491426,
];
const VARIANCES: [f64; 6] = [
    2.134485964637382,
    6.597322353691714,
    2.102716235472588,
    6.862990158184942,
    2.14135770763569,
    7.601083827159131,
];
const ACCURACY: f64 = 0.54;
const AUC: f64 = 0.8429423108384;
/// of the inputs 2 and 3
const PROBABILITIES: [f64; 3] = [0.6728923361511614, 0.2957532887910122, 0.03135437505782654];

/// Checks a list of numbers, or a list of lists.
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
    let model = row(&mut con, "SELECT m.classes, m.n, m.mean, m.var FROM models");
    assert_eq!(model[..2], ["[ham, news, spam]", COUNTS]);
    near(&model[2], &MEANS, 1e-14);
    // (what is added to the variances differs a little)
    near(&model[3], &VARIANCES, 1e-8);
    let sql = "SELECT avg((naive_bayes_predict(m, [a, b]) = kind)::INTEGER) FROM mails, models";
    near(&one(&mut con, sql), &[ACCURACY], 1e-12);
    let sql = "SELECT roc_auc(kind = 'spam', naive_bayes_proba(m, [a, b])['spam']) FROM mails, models";
    near(&one(&mut con, sql), &[AUC], 1e-12);
    let sql = "SELECT map_keys(p), map_values(p) FROM (SELECT naive_bayes_proba(m, [2, 3]) AS p FROM models)";
    let given = row(&mut con, sql);
    assert_eq!(given[0], "[ham, news, spam]");
    near(&given[1], &PROBABILITIES, 1e-7);
}

/// Every row has another model, the same one, or one of its group's.
#[test]
fn models_of_groups() {
    let mut con = connect();
    con.query("CREATE TABLE by_group AS SELECT n % 5 AS g, naive_bayes(kind, [a, b]) AS m FROM mails GROUP BY g")
        .unwrap();
    let joined =
        "SELECT string_agg(naive_bayes_predict(m, [a, b]), '' ORDER BY n) FROM mails JOIN by_group ON g = n % 5";
    let alone: Vec<String> = (0..5)
        .map(|g| {
            format!(
                "SELECT n, naive_bayes_predict((SELECT m FROM by_group WHERE g = {g}), [a, b]) AS p FROM mails WHERE n % 5 = {g}"
            )
        })
        .collect();
    let alone = format!(
        "SELECT string_agg(p, '' ORDER BY n) FROM ({})",
        alone.join(" UNION ALL ")
    );
    assert_eq!(one(&mut con, joined), one(&mut con, &alone));
}

#[test]
fn labels_of_other_types() {
    let mut con = connect();
    let types = "SELECT typeof(naive_bayes_predict(naive_bayes(l, [a, b]), [2, 3])), \
                 naive_bayes_predict(naive_bayes(l, [a, b]), [2, 3]) = v, \
                 typeof(naive_bayes_proba(naive_bayes(l, [a, b]), [2, 3])) FROM (SELECT *, ";
    let kind = one(&mut con, "SELECT naive_bayes_predict(m, [2, 3]) FROM models");
    let c = ["ham", "news", "spam"].iter().position(|name| *name == kind).unwrap();
    for (label, value, ty) in [
        ("c", c.to_string(), "BIGINT"),
        ("c::TINYINT", c.to_string(), "BIGINT"),
        ("kind::ENUM ('spam', 'news', 'ham')", format!("'{kind}'"), "VARCHAR"),
    ] {
        let given = row(
            &mut con,
            &format!("{types} {label} AS l, {value} AS v FROM mails) GROUP BY v"),
        );
        assert_eq!(given, [ty, "true", &format!("MAP({ty}, DOUBLE)")], "{label}");
    }
    let sql = "SELECT m.classes, naive_bayes_predict(m, [9, 0]), naive_bayes_predict(m, [0, 9]) \
               FROM (SELECT naive_bayes(kind = 'spam', [a, b]) AS m FROM mails)";
    assert_eq!(row(&mut con, sql), ["[false, true]", "true", "false"]);
    // a text that is longer than one kept in place
    let sql =
        "SELECT naive_bayes_predict(naive_bayes('a label that is rather long: ' || kind, [a, b]), [9, 0]) FROM mails";
    assert_eq!(one(&mut con, sql), "a label that is rather long: spam");
}

/// The others have no implicit cast to these, and the query says how to read them.
#[test]
fn labels_that_need_a_cast() {
    let mut con = connect();
    let expected = one(&mut con, "SELECT naive_bayes(c, [a, b])::VARCHAR FROM mails");
    for ty in ["TINYINT", "SMALLINT", "INTEGER", "UTINYINT", "USMALLINT", "UINTEGER"] {
        let sql = format!("SELECT naive_bayes(c::{ty}, [a, b])::VARCHAR FROM mails");
        assert_eq!(one(&mut con, &sql), expected, "{ty}");
    }
    for ty in ["HUGEINT", "UBIGINT", "FLOAT", "DOUBLE", "DECIMAL(4, 1)"] {
        let error = error(&mut con, &format!("SELECT naive_bayes(c::{ty}, [a, b]) FROM mails"));
        assert!(error.contains("explicit type casts"), "{ty}: {error}");
        let sql = format!("SELECT naive_bayes(c::{ty}::BIGINT, [a, b])::VARCHAR FROM mails");
        assert_eq!(one(&mut con, &sql), expected, "{ty}");
    }
}

/// The unit of an input does not matter, not even beside one in much larger units.
#[test]
fn units_do_not_matter() {
    let mut con = connect();
    let sql = "SELECT count(*) FILTER (naive_bayes_predict(m, [a, b]) <> naive_bayes_predict(s, [a / 1024, 1e9 * b])), \
               max(abs(naive_bayes_proba(m, [a, b])['ham'] - naive_bayes_proba(s, [a / 1024, 1e9 * b])['ham'])) < 1e-9 \
               FROM mails, models, (SELECT naive_bayes(kind, [a / 1024, 1e9 * b]) AS s FROM mails)";
    assert_eq!(row(&mut con, sql), ["0", "true"]);
}

/// The same digits with any number of threads, in any order of the rows, and where groups spill.
#[test]
fn every_run_gives_the_same_digits() {
    let mut con = connect();
    con.query(
        "CREATE TABLE big AS SELECT n + 3000 * i AS n, kind, a + i / 7.0::DOUBLE AS a, b FROM mails, range(60) r(i)",
    )
    .unwrap();
    let directory = std::env::temp_dir().join(format!("pintail-naive-bayes-{}", std::process::id()));
    con.query(&format!("SET temp_directory = '{}'", directory.display()))
        .unwrap();
    let models = |con: &mut Connection, from: &str, group: &str| {
        let sql = format!(
            "SELECT string_agg(m::VARCHAR, ' ' ORDER BY k) FROM (SELECT {group} AS k, naive_bayes(kind, [a, b, a * b]) \
             AS m FROM {from} GROUP BY k)"
        );
        one(con, &sql)
    };
    for group in ["1", "n % 50", "n % 20011"] {
        con.query("SET threads = 1").unwrap();
        let first = models(&mut con, "big", group);
        assert!(first.contains("classes"), "{first:.200}");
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

#[test]
fn nulls_constants_and_few_rows() {
    let mut con = connect();
    let nothing = "SELECT naive_bayes(kind, [a, b]) FROM mails WHERE n < 0";
    assert_eq!(one(&mut con, nothing), "NULL");
    // rows with a NULL are left out, also those that would be a class of their own
    let sql = "SELECT m.classes, m.n FROM (SELECT naive_bayes(l, [x, 1]) AS m FROM (VALUES ('a', 1), ('a', 2), \
               ('b', 5), (NULL, 3), ('c', NULL)) t(l, x))";
    assert_eq!(row(&mut con, sql), ["[a, b]", "[2, 1]"]);
    let sql = "SELECT naive_bayes_predict(m, NULL), naive_bayes_predict(m, [1, NULL]), naive_bayes_proba(m, [NULL, 1]), \
               naive_bayes_predict(CASE WHEN m IS NULL THEN m END, [1, 2]) FROM models";
    assert_eq!(row(&mut con, sql), ["NULL"; 4]);
    // the second input is always 1 and says nothing, whatever it is later; the first is constant in b
    let sql = "SELECT list_transform(m.var, lambda v: v[2]), naive_bayes_predict(m, [1.4, 1]), \
               naive_bayes_predict(m, [5, 77]), naive_bayes_predict(m, [1e200, 1]) IN ('a', 'b') \
               FROM (SELECT naive_bayes(l, [x, 1]) AS m FROM (VALUES ('a', 1), ('a', 2), ('b', 5)) t(l, x))";
    assert_eq!(row(&mut con, sql), ["[0.0, 0.0]", "a", "b", "true"]);
    // an input whose variance is all but 0 gives no NaN
    let sql = "SELECT p['a'] + p['b'] FROM (SELECT naive_bayes_proba(naive_bayes(l, [x, y]), [1.4, 1e-157]) AS p FROM \
               (VALUES ('a', 1, 1e-157::DOUBLE), ('a', 2, 2e-157), ('b', 5, 3e-157)) t(l, x, y))";
    assert_eq!(one(&mut con, sql), "1.0");
    // one row
    let sql = "SELECT naive_bayes_predict(m, [8]), naive_bayes_proba(m, [8]) FROM (SELECT naive_bayes('a', [3]) AS m)";
    assert_eq!(row(&mut con, sql), ["a", "{a=1.0}"]);
}

/// In a window, each row gets the model of its frame, also where that grows from row to row.
#[test]
fn models_of_windows() {
    let mut con = connect();
    let sql = "SELECT count(*), bool_and(w.m = (SELECT naive_bayes(kind, [a, b]) FROM mails WHERE n <= w.n)) FROM \
               (SELECT n, naive_bayes(kind, [a, b]) OVER (ORDER BY n) AS m FROM mails WHERE n < 40) w";
    assert_eq!(row(&mut con, sql), ["40", "true"]);
    let sql = "SELECT bool_and(w.m = g.m) FROM (SELECT n % 5 AS k, naive_bayes(kind, [a, b]) OVER (PARTITION BY n % 5) AS m \
               FROM mails) w JOIN (SELECT n % 5 AS k, naive_bayes(kind, [a, b]) AS m FROM mails GROUP BY k) g USING (k)";
    assert_eq!(one(&mut con, sql), "true");
}

/// What the models of many groups take counts: they fit or end with an error, and give back what they took.
#[test]
fn many_groups_keep_to_the_limit() {
    let mut con = connect();
    con.query("SET threads = 4").unwrap();
    con.query("SET memory_limit = '50MB'").unwrap();
    con.query("SET temp_directory = ''").unwrap();
    // 3000 groups of 200 inputs: some 100 MB
    let sql =
        "SELECT count(m) FROM (SELECT n, naive_bayes(kind, list_resize([a, b], 200, 1)) AS m FROM mails GROUP BY n)";
    let error = error(&mut con, sql);
    assert!(error.contains("Out of Memory"), "{error}");
    let held = "SELECT memory_usage_bytes FROM pintaildb_memory() WHERE tag = 'HASH_TABLE'";
    assert_eq!(one(&mut con, held), "0");
}

#[test]
fn errors_say_what_is_wrong() {
    let mut con = connect();
    for (sql, part) in [
        ("SELECT naive_bayes(kind, []) FROM mails", "the list of inputs is empty"),
        (
            "SELECT naive_bayes(kind, CASE WHEN n > 9 THEN [a] ELSE [a, b] END) FROM mails",
            "same length",
        ),
        (
            "SELECT naive_bayes(kind, CASE WHEN c = 1 THEN [a] ELSE [a, b] END) FROM mails",
            "same length",
        ),
        (
            "SELECT naive_bayes(kind, [a, 'nan'::DOUBLE]) FROM mails",
            "input 2 is NaN",
        ),
        ("SELECT naive_bayes(n, [a, b]) FROM mails", "is the label an id?"),
        (
            "SELECT naive_bayes(kind, list_resize([a], 1001, 1)) FROM mails",
            "1000 inputs at most, got 1001",
        ),
        (
            "SELECT naive_bayes_predict(m, [a]) FROM mails, models",
            "the model has 2 inputs, got 1",
        ),
        (
            "SELECT naive_bayes_predict(m, [1, 'inf'::DOUBLE]) FROM models",
            "input 2 is inf",
        ),
        (
            "SELECT naive_bayes_predict({'classes': ['a'], 'n': [1::BIGINT], 'mean': [[1::DOUBLE]], \
             'var': [[1::DOUBLE], [2]]}, [1])",
            "not a model of naive_bayes",
        ),
    ] {
        let error = error(&mut con, sql);
        assert!(error.contains(part), "{sql}: {error}");
    }
}
