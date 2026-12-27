//! `import_model` and `predict`, `predict_class` and `predict_proba`, through SQL. The models in `fixtures/xgboost`, and what they
//! predict, are of XGBoost itself (`make.py` there).

use std::collections::BTreeSet;

use pintaildb::{Connection, Database};

const FILES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/xgboost");

fn connect() -> Connection {
    Database::open_in_memory().unwrap().connect().unwrap()
}

fn rows(con: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = con.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let value = |c, r| result.value(c, r).try_to_string().unwrap_or("NULL".into());
    (0..result.row_count())
        .map(|r| (0..result.column_count()).map(|c| value(c, r)).collect())
        .collect()
}

fn one(con: &mut Connection, sql: &str) -> String {
    let mut rows = rows(con, sql);
    assert_eq!(rows.len(), 1, "{sql}");
    rows.remove(0).remove(0)
}

fn error(con: &mut Connection, sql: &str) -> String {
    match con.query(sql) {
        Ok(_) => panic!("no error: {sql}"),
        Err(error) => error.to_string(),
    }
}

fn versions() -> Vec<String> {
    let files = std::fs::read_dir(FILES).unwrap();
    let names = files.map(|file| file.unwrap().file_name().into_string().unwrap());
    let versions: BTreeSet<String> = names
        .filter_map(|name| Some(name.strip_suffix(".csv")?.to_string()))
        .collect();
    assert!(versions.len() >= 4, "{versions:?}");
    versions.into_iter().collect()
}

/// A table `m` of the model in `file`.
fn load(con: &mut Connection, file: &str, classes: &str) {
    con.query(&format!(
        "CREATE OR REPLACE TABLE m AS SELECT import_model(content{classes}) AS model FROM read_blob('{FILES}/{file}')"
    ))
    .unwrap_or_else(|e| panic!("{file}: {e}"));
}

#[test]
fn every_version_predicts_what_xgboost_does() {
    let mut con = connect();
    for version in versions() {
        con.query(&format!(
            "CREATE OR REPLACE TABLE expected AS SELECT model AS name, x::DOUBLE[] AS x, answer::DOUBLE[] AS answer \
             FROM read_csv('{FILES}/{version}.csv', header = true, all_varchar = true)"
        ))
        .unwrap();
        let names = rows(&mut con, "SELECT DISTINCT name FROM expected ORDER BY name");
        assert_eq!(names.len(), 12, "{version}");
        for name in names.iter().map(|row| &row[0]) {
            let mut json = Vec::new();
            for ending in ["json", "ubj"] {
                load(&mut con, &format!("{version}_{name}.{ending}"), "");
                let got = match name.as_str() {
                    "softprob" | "forest" => "map_values(predict_proba(model, x))",
                    "softmax" => "[predict_class(model, x)::DOUBLE]",
                    _ => "[predict(model, x)]",
                };
                // (41 rows of the data, and others at thresholds)
                let sql = format!(
                    "SELECT max(list_max(list_transform(list_zip(got, answer), lambda p: abs(p[1] - p[2]) / \
                     greatest(abs(p[2]), 0.01)))) < 2e-5, count(*) >= 41, bool_and(len(got) = len(answer)) \
                     FROM (SELECT {got} AS got, answer FROM expected, m WHERE name = '{name}')"
                );
                let checked = rows(&mut con, &sql);
                assert_eq!(checked, [["true", "true", "true"]], "{version} {name}.{ending}");
                json.push(one(&mut con, "SELECT md5(model::VARCHAR) FROM m"));
            }
            assert_eq!(json[0], json[1], "{version} {name}: JSON and UBJSON");
        }
    }
}

#[test]
fn what_a_model_says_of_itself() {
    let mut con = connect();
    load(&mut con, "3.4.1_logistic.ubj", ", ['stays', 'leaves']");
    let sql = "SELECT model.source, model.inputs, model.classes, model.link, len(model.start), len(model.trees) FROM m";
    let expected = [
        "XGBoost 3.4.1, binary:logistic, 4 rounds",
        "[a, b, the c]",
        "[stays, leaves]",
        "sigmoid",
        "1",
        "4",
    ];
    assert_eq!(rows(&mut con, sql), [expected]);
    // the class and the probabilities belong together
    let sql = "SELECT bool_and(predict_class(model, x) = CASE WHEN p > 0.5 THEN 'leaves' ELSE 'stays' END \
               AND predict_proba(model, x)['leaves'] = p AND abs(predict_proba(model, x)['stays'] + p - 1) < 1e-15), \
               count(DISTINCT predict_class(model, x)) \
               FROM (SELECT model, x, predict(model, x) AS p FROM m, \
               (SELECT [i / 10 - 2, i % 7, i % 10]::DOUBLE[] AS x FROM range(100) r(i)))";
    assert_eq!(rows(&mut con, sql), [["true", "2"]]);
    // only the rounds up to the best one
    load(&mut con, "3.4.1_stopped.json", "");
    let source = one(&mut con, "SELECT model.source FROM m");
    let (used, all) = source.rsplit_once(", ").unwrap().1.split_once(" of ").unwrap();
    let all = all.strip_suffix(" rounds").unwrap();
    assert!(
        used.parse::<usize>().unwrap() < all.parse::<usize>().unwrap(),
        "{source}"
    );
    assert_eq!(one(&mut con, "SELECT len(model.trees) FROM m"), used);
    // inputs without names
    assert_eq!(one(&mut con, "SELECT model.inputs FROM m"), "[f0, f1, f2]");
}

#[test]
fn missing_values_and_several_models() {
    let mut con = connect();
    load(&mut con, "3.4.1_squarederror.json", "");
    let sql = "SELECT predict(model, [1, NULL, 2]) = predict(model, [1, 'nan'::DOUBLE, 2]), predict(model, NULL), \
               predict(NULL, [1, 2, 3]), predict(model, [NULL, NULL, NULL]) IS NULL, import_model(NULL) IS NULL FROM m";
    assert_eq!(rows(&mut con, sql), [["true", "NULL", "NULL", "false", "true"]]);
    // several models in one chunk give what each gives alone
    con.query(&format!(
        "CREATE TABLE many AS SELECT parse_filename(filename) AS name, import_model(content) AS model FROM read_blob(\
         ['{FILES}/3.4.1_squarederror.json', '{FILES}/3.4.1_poisson.ubj', '{FILES}/3.4.1_logistic.ubj'])"
    ))
    .unwrap();
    con.query(
        "CREATE TABLE points AS SELECT i, [i / 100 - 2, CASE WHEN i % 5 > 0 THEN i % 8 END, i % 3]::DOUBLE[] AS x \
         FROM range(1000) r(i)",
    )
    .unwrap();
    con.query("CREATE TABLE mixed AS SELECT name, i, predict(model, x) AS p FROM points, many ORDER BY i, name")
        .unwrap();
    let names = rows(&mut con, "SELECT name FROM many");
    assert_eq!(names.len(), 3);
    for name in names.iter().map(|row| &row[0]) {
        let sql = format!(
            "SELECT count(*), bool_and(p = predict((SELECT model FROM many WHERE name = '{name}'), x)) \
             FROM mixed JOIN points USING (i) WHERE name = '{name}'"
        );
        assert_eq!(rows(&mut con, &sql), [["1000", "true"]], "{name}");
    }
}

#[test]
fn models_stay_in_a_file() {
    let path = std::env::temp_dir().join(format!("pintaildb_import_model_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let sql = "SELECT predict_proba(model, [1, NULL, 2])::VARCHAR FROM m";
    let before = {
        let mut con = Database::open(&path, false).unwrap().connect().unwrap();
        load(&mut con, "3.4.1_softprob.ubj", ", ['x', 'y', 'z']");
        one(&mut con, sql)
    };
    let mut con = Database::open(&path, false).unwrap().connect().unwrap();
    assert_eq!(one(&mut con, sql), before);
    drop(con);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn what_is_not_supported_is_an_error() {
    let mut con = connect();
    for (file, expected) in [
        ("linear", "the booster 'gblinear'"),
        ("dart", "weights of trees (the booster 'dart')"),
        ("hinge", "the objective 'binary:hinge'"),
        ("vectors", "several numbers in a leaf"),
        ("categories", "splits by category"),
    ] {
        let sql = format!("SELECT import_model(content) FROM read_blob('{FILES}/refused_{file}.json')");
        let got = error(&mut con, &sql);
        assert!(
            got.contains(&format!("XGBoost models with {expected} are not supported")),
            "{file}: {got}"
        );
    }
    load(&mut con, "3.4.1_softprob.json", "");
    con.query("CREATE TABLE number AS SELECT * FROM m").unwrap();
    load(&mut con, "3.4.1_squarederror.json", "");
    con.query("ALTER TABLE number RENAME TO classes").unwrap();
    let from = |file: &str| format!("FROM read_blob('{FILES}/3.4.1_{file}.json')");
    for (sql, expected) in [
        (
            "SELECT predict(model, [1, 2, 3]) FROM classes".to_string(),
            "the model tells 3 classes apart",
        ),
        (
            "SELECT predict_class(model, [1, 2, 3]) FROM m".to_string(),
            "the model predicts a number; use predict",
        ),
        (
            "SELECT predict_proba(model, [1, 2, 3]) FROM m".to_string(),
            "the model predicts a number; use predict",
        ),
        (
            "SELECT predict(model, [1, 2]) FROM m".to_string(),
            "the model has 3 inputs, got 2",
        ),
        (
            "SELECT predict(model, [1, 'inf'::DOUBLE, 2]) FROM m".to_string(),
            "input 2 is inf",
        ),
        (
            "SELECT import_model('what'::BLOB)".to_string(),
            "not a model that XGBoost saved as JSON or UBJSON",
        ),
        ("SELECT import_model('{}'::BLOB)".to_string(), "it has no 'learner'"),
        (
            format!("SELECT import_model(content, ['a', 'b']) {}", from("softprob")),
            "the model has 3 classes, got 2 names",
        ),
        (
            format!("SELECT import_model(content, ['a', 'b', 'a']) {}", from("softprob")),
            "two classes have the same name",
        ),
        (
            format!("SELECT import_model(content, ['a', NULL, 'b']) {}", from("softprob")),
            "the name of a class is NULL",
        ),
        (
            format!("SELECT import_model(content, ['a']) {}", from("squarederror")),
            "so it has no classes to name",
        ),
    ] {
        let got = error(&mut con, &sql);
        assert!(got.contains(expected), "{sql}: {got}");
    }
}

/// Values of the type of a model that `import_model` can't have made.
#[test]
fn made_up_models_are_errors() {
    let mut con = connect();
    load(&mut con, "3.4.1_logistic.json", "");
    let tree = |fields: &str| format!("struct_update(model, trees := [struct_update(model.trees[1], {fields})])");
    for model in [
        "struct_update(model, trees := NULL)".to_string(),
        "struct_update(model, link := 'other')".to_string(),
        "struct_update(model, link := 'softmax')".to_string(),
        "struct_update(model, start := []::DOUBLE[])".to_string(),
        "struct_update(model, classes := ['a', NULL])".to_string(),
        "struct_update(model, trees := [NULL])".to_string(),
        tree("\"input\" := []::INTEGER[]"),
        tree("\"input\" := list_transform(model.trees[1].\"input\", lambda i: 9::INTEGER)"),
        tree("\"input\" := list_transform(model.trees[1].\"input\", lambda i: (-1)::INTEGER)"),
        tree("above := list_transform(model.trees[1].above, lambda i: 1::INTEGER)"),
        tree("above := list_transform(model.trees[1].above, lambda i: 99::INTEGER)"),
        tree("threshold := [1.0]::DOUBLE[]"),
    ] {
        let sql = format!("SELECT predict({model}, [5, 5, 5]) FROM m");
        let got = error(&mut con, &sql);
        assert!(got.contains("this is not a model of import_model"), "{model}: {got}");
    }
}

/// Files that are cut or changed give a model or an error, and a model never fails in another way.
#[test]
fn damaged_files_are_errors() {
    let mut con = connect();
    let mut models = 0;
    for file in ["3.4.1_softprob.ubj", "3.4.1_softprob.json"] {
        let content = std::fs::read(format!("{FILES}/{file}")).unwrap();
        let hex = |bytes: &[u8]| bytes.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        let mut import = |bytes: &[u8]| {
            let sql = format!(
                "SELECT predict_class(import_model(unhex('{}')), [1, 2, NULL])",
                hex(bytes)
            );
            match con.query(&sql) {
                Ok(_) => true,
                Err(error) => {
                    let error = error.to_string();
                    assert!(
                        error.contains("import_model") || error.contains("predict_class"),
                        "{error}"
                    );
                    false
                }
            }
        };
        assert!(import(&content));
        for part in 0..100 {
            assert!(!import(&content[..(content.len() - 3) * part / 100]), "{file} {part}");
        }
        let mut random = 1u64;
        for _ in 0..300 {
            let mut changed = content.clone();
            for _ in 0..3 {
                random = random
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let at = (random >> 32) as usize % changed.len();
                changed[at] = (random >> 24) as u8;
            }
            models += usize::from(import(&changed));
        }
    }
    assert!(models > 0);
}
