//! `decision_tree`, `random_forest`, their forms for numbers and the functions that use their models, through SQL. The expected
//! numbers are those of scikit-learn 1.10 (`DecisionTreeClassifier`, `DecisionTreeRegressor` and the forests).

use pintaildb::{Connection, Database};

/// 3000 rows with three inputs, a label of three classes and a number.
fn connect() -> Connection {
    let mut con = Database::open_in_memory().unwrap().connect().unwrap();
    con.query(
        "CREATE TABLE points AS SELECT n, a, b, c, CASE WHEN s < 25 THEN 'low' WHEN s < 55 THEN 'mid' ELSE 'top' END AS label, \
         a * b / 10 + CASE WHEN c > 50 THEN 20 ELSE 0 END + (n * 7919 % 2003) / 100.0::DOUBLE AS y \
         FROM (SELECT *, a * 2 + b / 3 + (n * 7919 % 2003) / 100.0::DOUBLE AS s FROM (SELECT n, \
         (n * 37 % 101) / 4.0::DOUBLE AS a, (n * 53 % 89)::DOUBLE AS b, (n * 71 % 97)::DOUBLE AS c FROM range(3000) r(n)))",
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
fn a_tree_of_classes_is_that_of_scikit_learn() {
    let mut con = connect();
    for (settings, nodes, accuracy, loss, importance) in [
        (
            "3",
            "15",
            0.8143333333333334,
            0.4400482776206792,
            [0.6563213585923104, 0.3436786414076896, 0.0],
        ),
        (
            "8, 5",
            "277",
            0.877,
            0.23794506025786052,
            // (with random_state = 4, which breaks ties between equally good splits as this does)
            [0.6197034223003726, 0.34805445060905726, 0.032242127090570095],
        ),
    ] {
        let sql = format!(
            "WITH models AS (SELECT decision_tree(label, [a, b, c], {settings}) AS m FROM points) \
             SELECT any_value(len(m.trees[1].input)), any_value(m.trees[1].input[1:3]), any_value(m.trees[1].threshold[1:3]), \
             avg((decision_tree_predict(m, [a, b, c]) = label)::INT), \
             avg(-ln(greatest(decision_tree_proba(m, [a, b, c])[label], 1e-15))), any_value(m.importance), \
             any_value(m.classes), any_value(m.n) FROM points, models"
        );
        let model = row(&mut con, &sql);
        assert_eq!(model[0], nodes);
        assert_eq!([&model[1], &model[2]], ["[1, 1, 2]", "[15.875, 9.125, 30.5]"]);
        near(&model[3], &[accuracy], 1e-12);
        near(&model[4], &[loss], 1e-9);
        near(&model[5], &importance, 1e-9);
        assert_eq!([&model[6], &model[7]], ["[low, mid, top]", "3000"]);
    }
}

#[test]
fn a_tree_of_numbers_is_that_of_scikit_learn() {
    let mut con = connect();
    for (settings, nodes, r2, importance, at) in [
        (
            "3",
            "15",
            0.8230290478000568,
            [0.5652620898656058, 0.42382334842517244, 0.010914561709221775],
            42.00826366559482,
        ),
        (
            "8, 5",
            "491",
            0.9860614019829114,
            [0.5163101402906496, 0.4441201329565119, 0.03956972675283843],
            57.05,
        ),
    ] {
        let sql = format!(
            "WITH models AS (SELECT decision_tree_regression(y, [a, b, c], {settings}) AS m FROM points) \
             SELECT any_value(len(m.trees[1].input)), any_value(m.trees[1].threshold[1:2]), \
             r2_score(y, decision_tree_predict(m, [a, b, c])), any_value(m.importance), \
             any_value(decision_tree_predict(m, [10, 30, 60])) FROM points, models"
        );
        let model = row(&mut con, &sql);
        assert_eq!(model[0], nodes);
        assert_eq!(model[1], "[43.5, 11.125]");
        near(&model[2], &[r2], 1e-9);
        near(&model[3], &importance, 1e-9);
        near(&model[4], &[at], 1e-12);
    }
}

/// On rows it has not seen a forest is as good as those of scikit-learn: 0.822 to 0.830 right, and an r2 of 0.983.
#[test]
fn a_forest_is_as_good_as_that_of_scikit_learn() {
    let mut con = connect();
    for seed in [0, 1, 2] {
        let sql = format!(
            "WITH models AS (SELECT random_forest(label, [a, b, c], 100, 12, 1, {seed}) AS m, \
             random_forest_regression(y, [a, b, c], 100, 12, 1, {seed}) AS r FROM points WHERE n % 5 <> 0) \
             SELECT avg((random_forest_predict(m, [a, b, c]) = label)::INT), \
             r2_score(y, random_forest_predict(r, [a, b, c])), any_value(len(m.trees)) \
             FROM points, models WHERE n % 5 = 0"
        );
        let got = row(&mut con, &sql);
        let (right, r2): (f64, f64) = (got[0].parse().unwrap(), got[1].parse().unwrap());
        assert!((0.8..0.86).contains(&right), "{right}");
        assert!((0.98..0.99).contains(&r2), "{r2}");
        assert_eq!(got[2], "100");
    }
}

/// The probabilities of a row add up to 1, and the predicted class has the highest one.
#[test]
fn prediction_and_probabilities_agree() {
    let mut con = connect();
    let sql = "WITH models AS (SELECT n % 5 AS g, random_forest(label, [a, b, c], 20) AS m FROM points GROUP BY g), \
               answers AS (SELECT random_forest_predict(m, [a, b, c]) AS p, random_forest_proba(m, [a, b, c]) AS all_p \
               FROM points JOIN models ON g = n % 5) \
               SELECT count(*), bool_and(abs(list_sum(map_values(all_p)) - 1) < 1e-12), \
               bool_and(all_p[p] = list_max(map_values(all_p))) FROM answers";
    assert_eq!(row(&mut con, sql), ["3000", "true", "true"]);
}

/// The same digits with any number of threads, in any order of the rows, and where rows go to files.
#[test]
fn every_run_gives_the_same_digits() {
    let mut con = connect();
    con.query("CREATE TABLE big AS SELECT n + 3000 * i AS n, a + i / 7.0::DOUBLE AS a, b, c, label, y + i AS y FROM points, range(30) r(i)")
        .unwrap();
    let directory = std::env::temp_dir().join(format!("pintail-forest-{}", std::process::id()));
    con.query(&format!("SET temp_directory = '{}'", directory.display()))
        .unwrap();
    let models = |con: &mut Connection, from: &str, group: &str| {
        let sql = format!(
            "SELECT string_agg(concat(m, r), ' ' ORDER BY k) FROM (SELECT {group} AS k, \
             random_forest(label, [a, b, c], 6, 8) AS m, decision_tree_regression(y, [a, b, c], 9) AS r \
             FROM {from} GROUP BY k)"
        );
        one(con, &sql)
    };
    for group in ["1", "n % 50", "n % 1009"] {
        con.query("SET threads = 1").unwrap();
        let first = models(&mut con, "big", group);
        assert!(first.contains("importance"), "{first:.200}");
        con.query("SET threads = 8").unwrap();
        assert!(models(&mut con, "big", group) == first, "threads, {group}");
        let shuffled = "(SELECT * FROM big ORDER BY hash(n))";
        assert!(models(&mut con, shuffled, group) == first, "order, {group}");
    }
    con.query("RESET threads").unwrap();
    // 90,000 rows of 60 numbers are 43 MB
    let wide = "SELECT concat(m) FROM (SELECT random_forest_regression(y, list_resize([a, b, c, a * b], 60, 1), 3, 7) AS m \
                FROM big)";
    let first = one(&mut con, wide);
    con.query("SET memory_limit = '60MB'").unwrap();
    assert!(one(&mut con, wide) == first, "limit");
    // choosing the bins takes 25 MB, which count
    con.query("SET memory_limit = '30MB'").unwrap();
    let error = error(&mut con, wide);
    assert!(
        error.contains("Out of Memory") && error.contains("to fit a model"),
        "{error}"
    );
    let held = "SELECT memory_usage_bytes FROM pintaildb_memory() WHERE tag = 'HASH_TABLE'";
    assert_eq!(one(&mut con, held), "0");
    let _ = std::fs::remove_dir_all(directory);
}

/// A fit that takes long can be stopped, and leaves no file and no memory taken.
#[test]
fn a_fit_can_be_interrupted() {
    let mut con = connect();
    let directory = std::env::temp_dir().join(format!("pintail-forest-stop-{}", std::process::id()));
    con.query(&format!("SET temp_directory = '{}'", directory.display()))
        .unwrap();
    con.query("SET memory_limit = '40MB'").unwrap();
    let handle = con.interrupt_handle();
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let interrupt = std::thread::spawn(move || {
        // the rows are read in well under a second; the fit takes minutes
        if stopped.recv_timeout(std::time::Duration::from_secs(5)).is_err() {
            handle.interrupt();
        }
        std::time::Instant::now()
    });
    let result = con.query(
        "SELECT random_forest_regression(random(), [random(), random(), random(), random()], 1000, 50) \
         FROM range(1000000) r(i)",
    );
    let ended = std::time::Instant::now();
    let _ = stop.send(());
    let asked = interrupt.join().unwrap();
    let error = result.expect_err("interrupted").to_string();
    assert!(error.contains("Interrupt"), "{error}");
    assert!(ended.saturating_duration_since(asked).as_secs() < 10, "it stopped late");
    let left = std::fs::read_dir(&directory).map_or(0, |files| files.count());
    assert_eq!(left, 0, "files after an interrupt");
    let held = "SELECT memory_usage_bytes FROM pintaildb_memory() WHERE tag = 'HASH_TABLE'";
    assert_eq!(one(&mut con, held), "0");
    let _ = std::fs::remove_dir_all(directory);
}

/// Labels that are numbers or BOOLEANs, and trees of one node.
#[test]
fn labels_and_small_trees() {
    let mut con = connect();
    let sql = "SELECT decision_tree_predict(m, [1]), decision_tree_predict(m, [9]), m.classes, m.trees FROM (SELECT \
               decision_tree(v > 4, [v]) AS m FROM (VALUES (1), (3), (5), (9)) t(v))";
    assert_eq!(
        row(&mut con, sql),
        [
            "false",
            "true",
            "[false, true]",
            "[{'input': [1, 0, 0], 'threshold': [4.0, 0.0, 0.0], 'above': [3, 0, 0], 'value': [0.5, 0.5, 1.0, 0.0, 0.0, 1.0]}]"
        ]
    );
    let sql = "SELECT decision_tree_predict(m, [1]), typeof(decision_tree_predict(m, [1])), decision_tree_proba(m, [7]) FROM \
               (SELECT decision_tree(CASE WHEN v < 4 THEN -7 ELSE 12 END, [v]) AS m FROM (VALUES (1), (3), (5), (9)) t(v))";
    assert_eq!(row(&mut con, sql), ["-7", "BIGINT", "{-7=0.0, 12=1.0}"]);
    // nothing to split: one label, one number, inputs that are all the same, or too few rows
    for sql in [
        "SELECT decision_tree(1, [v]) AS m FROM range(9) t(v)",
        "SELECT decision_tree_regression(0.1, [v]) AS m FROM range(9) t(v)",
        "SELECT decision_tree_regression(v, [5]) AS m FROM range(9) t(v)",
        "SELECT decision_tree_regression(v, [v], 12, 5) AS m FROM range(9) t(v)",
        "SELECT random_forest(v % 2, [5, 6], 1) AS m FROM range(9) t(v)",
    ] {
        let model = row(
            &mut con,
            &format!("SELECT m.trees[1].input, list_sum(m.importance) FROM ({sql})"),
        );
        assert_eq!(model, ["[0]", "0.0"], "{sql}");
    }
    let sql =
        "SELECT decision_tree_predict(m, [1]) FROM (SELECT decision_tree_regression(0.1, [v]) AS m FROM range(9) t(v))";
    assert_eq!(one(&mut con, sql), "0.1");
    // -0.0 is 0.0, and the ends of what a DOUBLE holds
    let sql = "SELECT decision_tree_predict(m, [-1.7e308]), decision_tree_predict(m, [1.7e308]) FROM (SELECT \
               decision_tree_regression(sign(v), [v]) AS m FROM (VALUES (-1.7e308), (1.7e308), (0.0), (-0.0)) t(v))";
    assert_eq!(row(&mut con, sql), ["-1.0", "1.0"]);
}

/// Whole numbers of up to 64 bits are labels as they are; other numbers need a cast, but not as the number to predict.
#[test]
fn labels_that_need_a_cast() {
    let mut con = connect();
    let expected = one(&mut con, "SELECT decision_tree(n % 3, [a, b], 3)::VARCHAR FROM points");
    for ty in ["TINYINT", "SMALLINT", "INTEGER", "UTINYINT", "USMALLINT", "UINTEGER"] {
        let sql = format!("SELECT decision_tree((n % 3)::{ty}, [a, b], 3)::VARCHAR FROM points");
        assert_eq!(one(&mut con, &sql), expected, "{ty}");
    }
    let number = one(
        &mut con,
        "SELECT decision_tree_regression(n % 3, [a, b], 3)::VARCHAR FROM points",
    );
    for ty in ["HUGEINT", "UBIGINT", "FLOAT", "DOUBLE", "DECIMAL(4, 1)"] {
        for name in ["decision_tree", "random_forest"] {
            let error = error(
                &mut con,
                &format!("SELECT {name}((n % 3)::{ty}, [a, b], 3) FROM points"),
            );
            assert!(error.contains("explicit type casts"), "{name}, {ty}: {error}");
        }
        let sql = format!("SELECT decision_tree((n % 3)::{ty}::BIGINT, [a, b], 3)::VARCHAR FROM points");
        assert_eq!(one(&mut con, &sql), expected, "{ty}");
        let sql = format!("SELECT decision_tree_regression((n % 3)::{ty}, [a, b], 3)::VARCHAR FROM points");
        assert_eq!(one(&mut con, &sql), number, "{ty}");
    }
}

/// Of splits that are equally good, the first input and the lowest threshold win.
#[test]
fn ties() {
    let mut con = connect();
    let split = "m.trees[1].input[1], m.trees[1].threshold[1]";
    for (x, expected) in [("[v, v]", ["1", "1.5"]), ("[5, v, -v]", ["2", "1.5"])] {
        // 1 | 0 | 1: each side can be cut off
        let sql =
            format!("SELECT {split} FROM (SELECT decision_tree(v = 2, {x}, 1) AS m FROM (VALUES (3), (1), (2)) t(v))");
        assert_eq!(row(&mut con, &sql), expected, "{x}");
    }
    // classes that are equally likely: the first one
    let sql =
        "SELECT decision_tree_predict(m, [1]) FROM (SELECT decision_tree(l, [1]) AS m FROM (VALUES ('b'), ('a')) t(l))";
    assert_eq!(one(&mut con, sql), "a");
}

/// A macro of the user with the name of one of these functions is used first.
#[test]
fn macros_of_the_user_come_first() {
    let mut con = connect();
    for name in [
        "decision_tree",
        "random_forest",
        "decision_tree_predict",
        "random_forest_proba",
    ] {
        con.query(&format!("CREATE MACRO {name}(a, b) AS a + b")).unwrap();
        assert_eq!(one(&mut con, &format!("SELECT {name}(1, 2)")), "3", "{name}");
    }
}

/// A large forest can be saved, and predicts the same when the file is opened again.
#[test]
fn a_saved_forest() {
    let file = std::env::temp_dir().join(format!("pintail-forest-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let sql = "SELECT sum(random_forest_predict(m, [a, b, c])) FROM points, models";
    let first = {
        let mut con = Database::open(&file, false).unwrap().connect().unwrap();
        con.query("CREATE TABLE points AS SELECT n, n * 37 % 1009 AS a, n * 53 % 89 AS b, n * 71 % 97 AS c FROM range(20000) r(n)")
            .unwrap();
        con.query("CREATE TABLE models AS SELECT random_forest_regression(a * b + c, [a, b, c]) AS m FROM points")
            .unwrap();
        con.query("CHECKPOINT").unwrap();
        row(&mut con, sql)
    };
    let size = std::fs::metadata(&file).unwrap().len();
    let mut con = Database::open(&file, false).unwrap().connect().unwrap();
    assert_eq!(row(&mut con, sql), first);
    let nodes = one(&mut con, "SELECT list_sum([len(t.input) for t in m.trees]) FROM models");
    let nodes: f64 = nodes.parse().unwrap();
    println!("{nodes} nodes, a file of {size} bytes");
    // a node is 24 bytes, less where they compress
    assert!(
        nodes > 100_000.0 && (size as f64) < 24.0 * nodes + 4e6,
        "{nodes} nodes, {size} bytes"
    );
    drop(con);
    let _ = std::fs::remove_file(&file);
}

/// Models can go to another database as a Parquet file, and be fitted again in their table.
#[test]
fn models_in_parquet_and_fitted_again() {
    let file = std::env::temp_dir().join(format!("pintail-models-{}.parquet", std::process::id()));
    let path = file.to_str().unwrap().replace('\'', "''");
    let mut con = connect();
    con.query(
        "CREATE TABLE models AS SELECT n % 2 AS half, random_forest(label, [a, b, c], 5) AS forest, \
         decision_tree_regression(y, [a, b, c]) AS tree, linear_regression(y, [a, b, c]) AS line, \
         kmeans([a, b, c], 3) AS groups FROM points GROUP BY half",
    )
    .unwrap();
    let sql = "SELECT md5(string_agg(concat_ws(' ', random_forest_proba(forest, [a, b, c]), decision_tree_predict(tree, [a, b, c]), \
               linear_predict(line, [a, b, c]), kmeans_predict(groups, [a, b, c])), ',' ORDER BY n)) \
               FROM points JOIN models ON half = n % 2";
    let first = one(&mut con, sql);
    con.query(&format!("COPY models TO '{path}'")).unwrap();

    let mut other = connect();
    other.query(&format!("CREATE TABLE models AS FROM '{path}'")).unwrap();
    assert_eq!(one(&mut other, sql), first);
    let _ = std::fs::remove_file(&file);

    let fit = "SELECT decision_tree_regression(y + 1000, [a, b, c]) FROM points WHERE n % 2 = 0";
    other
        .query(&format!("UPDATE models SET tree = ({fit}) WHERE half = 0"))
        .unwrap();
    let sql = "SELECT min(decision_tree_predict(tree, [a, b, c])) > 900 FROM points JOIN models ON half = n % 2 WHERE half = ";
    assert_eq!(one(&mut other, &format!("{sql}0")), "true");
    assert_eq!(one(&mut other, &format!("{sql}1")), "false");
}

#[test]
fn nulls() {
    let mut con = connect();
    let sql = "SELECT decision_tree(label, [a]), random_forest_regression(y, [a]) FROM points WHERE n < 0";
    assert_eq!(row(&mut con, sql), ["NULL", "NULL"]);
    let sql = "SELECT m.n, decision_tree_predict(m, [4, 4]), decision_tree_predict(m, NULL), \
               decision_tree_predict(m, [1, NULL]), decision_tree_predict(CASE WHEN m IS NULL THEN m END, [1, 2]) \
               FROM (SELECT decision_tree_regression(y, [v, w]) AS m FROM \
               (VALUES (1, 1, 1), (5, 5, 5), (7, NULL, 3), (7, 3, NULL), (NULL, 3, 3)) t(y, v, w))";
    assert_eq!(row(&mut con, sql), ["2", "5.0", "NULL", "NULL", "NULL"]);
}

/// In a window with one frame for a partition, its rows get their group's model. A frame that grows would need a fit for each row.
#[test]
fn models_of_windows() {
    let mut con = connect();
    let sql = "SELECT count(*), bool_and(w.m = g.m) FROM (SELECT n % 5 AS k, random_forest(label, [a, b], 3, 4) \
               OVER (PARTITION BY n % 5) AS m FROM points) w \
               JOIN (SELECT n % 5 AS k, random_forest(label, [a, b], 3, 4) AS m FROM points GROUP BY k) g USING (k)";
    assert_eq!(row(&mut con, sql), ["3000", "true"]);
    for fit in ["decision_tree(label, [a])", "random_forest_regression(y, [a], 2)"] {
        let error = error(&mut con, &format!("SELECT {fit} OVER (ORDER BY n) FROM points"));
        assert!(error.contains("a window whose frame grows"), "{error}");
    }
}

#[test]
fn errors_say_what_is_wrong() {
    let mut con = connect();
    con.query("CREATE TABLE models AS SELECT decision_tree(label, [a, b]) AS m FROM points")
        .unwrap();
    for (sql, part) in [
        (
            "SELECT decision_tree(label, []) FROM points",
            "the list of inputs is empty",
        ),
        (
            "SELECT decision_tree(label, [a], 0) FROM points",
            "max_depth must be at least 1, got 0",
        ),
        (
            "SELECT decision_tree(label, [a], 51) FROM points",
            "max_depth can be 50 at most, got 51",
        ),
        (
            "SELECT random_forest(label, [a], 1001) FROM points",
            "trees can be 1000 at most, got 1001",
        ),
        (
            "SELECT random_forest(label, [a], 5, 5, 0) FROM points",
            "min_rows must be at least 1, got 0",
        ),
        (
            "SELECT decision_tree(label, [a], 1 + n % 9) FROM points",
            "must be the same for all rows",
        ),
        (
            "SELECT decision_tree(label, CASE WHEN n > 9 THEN [a] ELSE [a, b] END) FROM points",
            "same length",
        ),
        (
            "SELECT decision_tree(label, [a, 'inf'::DOUBLE]) FROM points",
            "input 2 is inf",
        ),
        ("SELECT decision_tree_regression('nan'::DOUBLE, [a]) FROM points", "NaN"),
        (
            "SELECT random_forest_regression(-1e300, [a]) FROM points",
            "the numbers to predict are too large",
        ),
        ("SELECT decision_tree(n, [a]) FROM points", "1000 classes at most"),
        (
            "SELECT decision_tree_predict(m, [a]) FROM points, models",
            "the model has 2 inputs, got 1",
        ),
        (
            "SELECT decision_tree_predict(m, [1, 'nan'::DOUBLE]) FROM models",
            "input 2 is NaN",
        ),
        (
            "SELECT decision_tree_predict({'classes': ['a'], 'trees': [{'input': [1], 'threshold': [0.0::DOUBLE], \
             'above': [1], 'value': [1.0::DOUBLE]}], 'importance': [1.0::DOUBLE], 'n': 1}, [5])",
            "this is not a model",
        ),
    ] {
        let error = error(&mut con, sql);
        assert!(error.contains(part), "{sql}: {error}");
    }
}
