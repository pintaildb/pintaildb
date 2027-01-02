//! `import_model` with files of LightGBM. The models in `fixtures/lightgbm`, and what they predict, are of LightGBM itself
//! (`make.py` there). What is the same for all libraries is in `import_model.rs`.

use std::collections::BTreeSet;

use pintaildb::{Connection, Database};

const FILES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/lightgbm");
const NEWEST: &str = "4.7.0";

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

fn error(con: &mut Connection, sql: &str) -> String {
    match con.query(sql) {
        Ok(_) => panic!("no error: {sql}"),
        Err(error) => error.to_string(),
    }
}

/// A table `m` of the model in `file`.
fn load(con: &mut Connection, file: &str, classes: &str) {
    con.query(&format!(
        "CREATE OR REPLACE TABLE m AS SELECT import_model(content{classes}) AS model FROM read_blob('{FILES}/{file}')"
    ))
    .unwrap_or_else(|e| panic!("{file}: {e}"));
}

#[test]
fn every_version_predicts_what_lightgbm_does() {
    let files = std::fs::read_dir(FILES).unwrap();
    let names = files.map(|file| file.unwrap().file_name().into_string().unwrap());
    let versions: BTreeSet<String> = names
        .filter_map(|name| Some(name.strip_suffix(".csv")?.to_string()))
        .collect();
    assert!(versions.len() >= 4 && versions.contains(NEWEST), "{versions:?}");
    let mut con = connect();
    for version in versions {
        con.query(&format!(
            "CREATE OR REPLACE TABLE expected AS SELECT model AS name, x::DOUBLE[] AS x, answer::DOUBLE[] AS answer \
             FROM read_csv('{FILES}/{version}.csv', header = true, all_varchar = true)"
        ))
        .unwrap();
        let names = rows(&mut con, "SELECT DISTINCT name FROM expected ORDER BY name");
        assert_eq!(names.len(), 16, "{version}");
        for name in names.iter().map(|row| row[0].as_str()) {
            load(&mut con, &format!("{version}_{name}.txt"), "");
            let (got, most) = match name {
                "multiclass" | "forest_classes" => ("map_values(predict_proba(model, x))", "1e-14"),
                // both add up the same DOUBLEs in the same order
                "regression" | "l1" | "huber" | "quantile" | "dart" | "constant" | "stopped" => {
                    ("[predict(model, x)]", "0")
                }
                _ => ("[predict(model, x)]", "1e-14"),
            };
            // (44 rows of the data and with missing values, and others at thresholds)
            let sql = format!(
                "SELECT max(list_max(list_transform(list_zip(got, answer), lambda p: abs(p[1] - p[2]) / \
                 greatest(abs(p[2]), 0.01)))) <= {most}, count(*) >= 44, bool_and(len(got) = len(answer)) \
                 FROM (SELECT {got} AS got, answer FROM expected, m WHERE name = '{name}')"
            );
            assert_eq!(rows(&mut con, &sql), [["true", "true", "true"]], "{version} {name}");
        }
    }
}

#[test]
fn what_a_model_says_of_itself() {
    let mut con = connect();
    load(&mut con, &format!("{NEWEST}_binary.txt"), ", ['stays', 'leaves']");
    let sql = "SELECT model.source, model.inputs, model.classes, model.link, model.start, len(model.trees) FROM m";
    let expected = [
        "LightGBM v4, binary, 4 rounds",
        "[a, b, the_c]",
        "[stays, leaves]",
        "sigmoid",
        "[0.0]",
        "4",
    ];
    assert_eq!(rows(&mut con, sql), [expected]);
    let sql = "SELECT count(DISTINCT predict_class(model, x)), \
               bool_and((predict_class(model, x) = 'leaves') = (predict(model, x) > 0.5)) \
               FROM m, (SELECT [i / 10 - 2, i % 7, i % 10]::DOUBLE[] AS x FROM range(100) r(i))";
    assert_eq!(rows(&mut con, sql), [["2", "true"]]);
    // inputs without names
    load(&mut con, &format!("{NEWEST}_regression.txt"), "");
    let sql = "SELECT model.inputs FROM m";
    assert_eq!(rows(&mut con, sql), [["[Column_0, Column_1, Column_2]"]]);
}

#[test]
fn what_is_not_supported_is_an_error() {
    let mut con = connect();
    for (file, expected) in [
        ("linear.txt", "LightGBM models with linear trees are not supported"),
        (
            "zeros.txt",
            "zeros as missing values ('zero_as_missing') are not supported",
        ),
        ("sqrt.txt", "the objective 'regression sqrt' are not supported"),
        ("ova.txt", "the objective 'multiclassova' are not supported"),
        ("lambda.txt", "the objective 'cross_entropy_lambda' are not supported"),
        ("categories.txt", "splits by category are not supported"),
        ("dump.json", "save the model with save_model('model.txt')"),
    ] {
        let sql = format!("SELECT import_model(content) FROM read_blob('{FILES}/refused_{file}')");
        let got = error(&mut con, &sql);
        assert!(got.contains(expected), "{file}: {got}");
    }
}

/// Files that are cut or changed give a model or an error, and a model never fails in another way.
#[test]
fn damaged_files_are_errors() {
    let mut con = connect();
    let content = std::fs::read(format!("{FILES}/{NEWEST}_multiclass.txt")).unwrap();
    let text = String::from_utf8(content.clone()).unwrap();
    let end = text.find("end of trees").unwrap();
    let mut import = |bytes: &[u8]| {
        let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let sql = format!("SELECT predict_class(import_model(unhex('{hex}')), [1, 2, NULL])");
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
        // (without the end of the last line, whose number nobody needs)
        assert!(!import(&content[..(end - 20) * part / 100]), "{part}");
    }
    let mut random = 1u64;
    let mut models = 0;
    for _ in 0..300 {
        let mut changed = content.clone();
        for _ in 0..3 {
            random = random
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let at = (random >> 32) as usize % end;
            changed[at] = (random >> 24) as u8 & 0x7f;
        }
        models += usize::from(import(&changed));
    }
    assert!(models > 0);
}
