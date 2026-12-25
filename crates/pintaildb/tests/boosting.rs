//! `gradient_boosting`, its form for numbers and the functions that use their models, through SQL. The expected numbers are
//! those of scikit-learn 1.10 (`GradientBoostingClassifier` and `GradientBoostingRegressor`).

use pintaildb::{Connection, Database};

/// 3000 rows with three inputs, a label of three classes, one of two, and a number.
fn connect() -> Connection {
    let mut con = Database::open_in_memory().unwrap().connect().unwrap();
    con.query(
        "CREATE TABLE points AS SELECT n, a, b, c, CASE WHEN s < 25 THEN 'low' WHEN s < 55 THEN 'mid' ELSE 'top' END AS label, \
         s > 40 AS two, a * b / 10 + CASE WHEN c > 50 THEN 20 ELSE 0 END + (n * 7919 % 2003) / 100.0::DOUBLE AS y \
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
fn models_of_numbers_are_those_of_scikit_learn() {
    let mut con = connect();
    for (settings, trees, r2, at, importance) in [
        (
            "20",
            "20",
            0.9340563760447215,
            53.87447081255699,
            [0.49482596684109553, 0.4749100482639383, 0.03026398489496599],
        ),
        (
            "50, 0.3, 4, 5",
            "50",
            0.98897904321845,
            55.34671211462103,
            [0.5183776890424563, 0.44037359755580097, 0.04124871340174275],
        ),
    ] {
        let sql = format!(
            "WITH models AS (SELECT gradient_boosting_regression(y, [a, b, c], {settings}) AS m FROM points) \
             SELECT any_value(len(m.trees)), r2_score(y, gradient_boosting_predict(m, [a, b, c])), \
             any_value(gradient_boosting_predict(m, [10, 30, 60])), any_value(m.importance), \
             any_value(m.start[1]) = avg(y), any_value(m.n) FROM points, models"
        );
        let model = row(&mut con, &sql);
        assert_eq!(model[0], trees);
        near(&model[1], &[r2], 1e-9);
        near(&model[2], &[at], 1e-9);
        near(&model[3], &importance, 1e-9);
        assert_eq!(model[4..], ["true", "3000"]);
    }
}

#[test]
fn models_of_classes_are_those_of_scikit_learn() {
    let mut con = connect();
    let none = [0.0; 3];
    for (label, settings, trees, accuracy, loss, at, importance) in [
        (
            "two",
            "20",
            "20",
            0.9046666666666666,
            0.24118153559493333,
            &[0.5198322182493378, 0.48016778175066216][..],
            [0.727976520266149, 0.27202347973385094, 0.0],
        ),
        (
            "two",
            "50, 0.3, 4, 5",
            "50",
            0.9476666666666667,
            0.12434166678855185,
            &[0.5835751963263773, 0.4164248036736227],
            [0.6889879961660014, 0.286653357705376, 0.02435864612862267],
        ),
        (
            "label",
            "20",
            "60",
            0.8563333333333333,
            0.36406498230050194,
            &[0.02334379803290831, 0.8805585895515778, 0.09609761241551378],
            [0.6959859882017658, 0.3031176593241251, 0.0008963524741091435],
        ),
        (
            "label",
            "50, 0.3, 4, 5",
            "150",
            0.9323333333333333,
            0.1796091169335447,
            &[0.0008110799585882425, 0.9918340520203418, 0.0073548680210699735],
            // (its own differs in the fifth digit by `random_state`: there are ties)
            none,
        ),
    ] {
        let sql = format!(
            "WITH models AS (SELECT gradient_boosting({label}, [a, b, c], {settings}) AS m FROM points) \
             SELECT any_value(len(m.trees)), avg((gradient_boosting_predict(m, [a, b, c]) = {label})::INT), \
             avg(-ln(gradient_boosting_proba(m, [a, b, c])[{label}])), \
             any_value(map_values(gradient_boosting_proba(m, [10, 30, 60]))), any_value(m.importance) FROM points, models"
        );
        let model = row(&mut con, &sql);
        assert_eq!(model[0], trees);
        near(&model[1], &[accuracy], 1e-12);
        near(&model[2], &[loss], 1e-9);
        near(&model[3], at, 1e-9);
        if importance != none {
            near(&model[4], &importance, 1e-9);
        }
    }
}

/// On rows it has not seen: as many right, about, as with scikit-learn, 0.832 of three classes, 0.895 of two, and an r2 of 0.985.
#[test]
fn rows_it_has_not_seen() {
    let mut con = connect();
    let sql = "WITH models AS (SELECT gradient_boosting(label, [a, b, c]) AS l, gradient_boosting(two, [a, b, c]) AS t, \
               gradient_boosting_regression(y, [a, b, c]) AS r FROM points WHERE n % 5 <> 0) \
               SELECT avg((gradient_boosting_predict(l, [a, b, c]) = label)::INT), \
               avg((gradient_boosting_predict(t, [a, b, c]) = two)::INT), \
               r2_score(y, gradient_boosting_predict(r, [a, b, c])) FROM points, models WHERE n % 5 = 0";
    let got: Vec<f64> = row(&mut con, sql).iter().map(|got| got.parse().unwrap()).collect();
    assert!((got[0] - 0.832).abs() < 0.01, "{got:?}");
    assert!((got[1] - 0.895).abs() < 0.01, "{got:?}");
    assert!((got[2] - 0.985).abs() < 0.002, "{got:?}");
}

/// The probabilities of a row add up to 1, and the predicted class has the highest one.
#[test]
fn prediction_and_probabilities_agree() {
    let mut con = connect();
    for label in ["label", "two", "n % 7"] {
        let sql = format!(
            "WITH models AS (SELECT n % 5 AS g, gradient_boosting({label}, [a, b, c], 5) AS m FROM points GROUP BY g), \
             answers AS (SELECT gradient_boosting_predict(m, [a, b, c]) AS p, gradient_boosting_proba(m, [a, b, c]) AS all_p \
             FROM points JOIN models ON g = n % 5) \
             SELECT count(*), bool_and(abs(list_sum(map_values(all_p)) - 1) < 1e-12), \
             bool_and(all_p[p] = list_max(map_values(all_p))) FROM answers"
        );
        assert_eq!(row(&mut con, &sql), ["3000", "true", "true"], "{label}");
    }
}

/// The same digits with any number of threads, in any order of the rows, and where rows go to files.
#[test]
fn every_run_gives_the_same_digits() {
    let mut con = connect();
    con.query("CREATE TABLE big AS SELECT n + 3000 * i AS n, a + i / 7.0::DOUBLE AS a, b, c, label, two, y + i AS y FROM points, range(30) r(i)")
        .unwrap();
    let directory = std::env::temp_dir().join(format!("pintail-boosting-{}", std::process::id()));
    con.query(&format!("SET temp_directory = '{}'", directory.display()))
        .unwrap();
    let models = |con: &mut Connection, from: &str, group: &str| {
        let sql = format!(
            "SELECT string_agg(concat(l, t, r), ' ' ORDER BY k) FROM (SELECT {group} AS k, \
             gradient_boosting(label, [a, b, c], 3) AS l, gradient_boosting(two, [a, b, c], 4, 0.5) AS t, \
             gradient_boosting_regression(y, [a, b, c], 4, 0.5, 6) AS r FROM {from} GROUP BY k)"
        );
        one(con, &sql)
    };
    for group in ["1", "n % 50"] {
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
    let wide = "SELECT concat(m) FROM (SELECT gradient_boosting(label, list_resize([a, b, c, a * b], 60, 1), 3) AS m FROM big)";
    let first = one(&mut con, wide);
    con.query("SET memory_limit = '60MB'").unwrap();
    assert!(one(&mut con, wide) == first, "limit");
    let held = "SELECT memory_usage_bytes FROM pintaildb_memory() WHERE tag = 'HASH_TABLE'";
    assert_eq!(one(&mut con, held), "0");
    let left = std::fs::read_dir(&directory).map_or(0, |files| files.count());
    assert_eq!(left, 0, "files after a fit");
    let _ = std::fs::remove_dir_all(directory);
}

/// A fit that takes long can be stopped, and leaves no file and no memory taken.
#[test]
fn a_fit_can_be_interrupted() {
    let mut con = connect();
    let directory = std::env::temp_dir().join(format!("pintail-boosting-stop-{}", std::process::id()));
    con.query(&format!("SET temp_directory = '{}'", directory.display()))
        .unwrap();
    con.query("SET memory_limit = '40MB'").unwrap();
    let handle = con.interrupt_handle();
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let interrupt = std::thread::spawn(move || {
        // the rows are read in about a second; the fit takes many minutes
        if stopped.recv_timeout(std::time::Duration::from_secs(5)).is_err() {
            handle.interrupt();
        }
        std::time::Instant::now()
    });
    let result = con.query(
        "SELECT gradient_boosting_regression(random(), [random(), random(), random(), random()], 10000, 0.1, 6) \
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

#[test]
fn small_models() {
    let mut con = connect();
    // one round that takes all of what its tree says: the means of the two sides
    let sql = "SELECT m, gradient_boosting_predict(m, [1]) FROM (SELECT \
               gradient_boosting_regression(v, [v], 1, 1, 1) AS m FROM (VALUES (1), (3), (8), (10)) t(v))";
    assert_eq!(
        row(&mut con, sql),
        [
            "{'start': [5.5], 'trees': [{'input': [1, 0, 0], 'threshold': [5.5, 0.0, 0.0], 'above': [3, 0, 0], \
             'value': [0.0, -3.5, 3.5]}], 'importance': [1.0], 'n': 4}",
            "2.0"
        ]
    );
    // from 1/2 each a step of Newton's method is 2 to either side
    let sql = "SELECT m, round(gradient_boosting_proba(m, [9])['b'], 12) FROM (SELECT \
               gradient_boosting(CASE WHEN v < 5 THEN 'a' ELSE 'b' END, [v], 1, 1) AS m FROM (VALUES (1), (3), (8), (10)) t(v))";
    assert_eq!(
        row(&mut con, sql),
        [
            "{'classes': [a, b], 'start': [0.0], 'trees': [{'input': [1, 0, 0], 'threshold': [5.5, 0.0, 0.0], \
             'above': [3, 0, 0], 'value': [0.0, -2.0, 2.0]}], 'importance': [1.0], 'n': 4}",
            "0.880797077978"
        ]
    );
    // nothing to split: one number, inputs that are all the same, or too few rows
    for (sql, start) in [
        (
            "SELECT gradient_boosting_regression(0.1, [v]) AS m FROM range(9) t(v)",
            "[0.1]",
        ),
        (
            "SELECT gradient_boosting_regression(v, [5]) AS m FROM range(9) t(v)",
            "[4.0]",
        ),
        (
            "SELECT gradient_boosting_regression(v, [v], 9, 0.1, 3, 5) AS m FROM range(9) t(v)",
            "[4.0]",
        ),
        ("SELECT gradient_boosting(v < 5, [7]) AS m FROM range(10) t(v)", "[0.0]"),
        // one class: always that
        ("SELECT gradient_boosting(1, [v]) AS m FROM range(9) t(v)", "[0.0]"),
    ] {
        let model = row(
            &mut con,
            &format!("SELECT len(m.trees), m.start, list_sum(m.importance) FROM ({sql})"),
        );
        assert_eq!(model, ["0", start, "0.0"], "{sql}");
    }
    let sql = "SELECT gradient_boosting_predict(m, [1]), gradient_boosting_proba(m, [1]) FROM \
               (SELECT gradient_boosting(-7, [v]) AS m FROM range(9) t(v))";
    assert_eq!(row(&mut con, sql), ["-7", "{-7=1.0}"]);
    let sql = "SELECT gradient_boosting_predict(m, [1]) FROM (SELECT gradient_boosting_regression(0.1, [v]) AS m FROM range(9) t(v))";
    assert_eq!(one(&mut con, sql), "0.1");
}

/// The largest numbers that can be predicted, whose sums are far from the largest DOUBLE.
#[test]
fn large_numbers() {
    let mut con = connect();
    let sql = "SELECT bool_and(abs(gradient_boosting_predict(m, [v]) / y - 1) < 1e-9) FROM \
               (SELECT v, CASE WHEN v < 5 THEN -1e280 ELSE 1e280 END AS y FROM range(10) t(v)), \
               (SELECT gradient_boosting_regression(CASE WHEN v < 5 THEN -1e280 ELSE 1e280 END, [v], 2, 1) AS m \
               FROM range(10) t(v))";
    assert_eq!(one(&mut con, sql), "true");
}

/// Models without a tree differ only in where they start.
#[test]
fn many_models_of_nothing() {
    let mut con = connect();
    let sql = "SELECT count(*), bool_and(gradient_boosting_predict(m, [1]) = g) FROM \
               (SELECT v % 9 AS g, gradient_boosting_regression(v % 9, [v]) AS m FROM range(90) t(v) GROUP BY g)";
    assert_eq!(row(&mut con, sql), ["9", "true"]);
}

/// Classes that the inputs tell apart fully: the probabilities come close to 0 and 1 and stay numbers.
#[test]
fn sure_answers() {
    let mut con = connect();
    for label in ["v < 50", "v // 25"] {
        let sql = format!(
            "WITH data AS (SELECT v, {label} AS label FROM range(100) t(v)), \
             models AS (SELECT gradient_boosting(label, [v], 1000, 1) AS m FROM data) \
             SELECT bool_and(gradient_boosting_predict(m, [v]) = label), \
             min(gradient_boosting_proba(m, [v])[label]) > 0.999999, \
             bool_and(isfinite(list_sum(map_values(gradient_boosting_proba(m, [v]))))) FROM data, models"
        );
        assert_eq!(row(&mut con, &sql), ["true", "true", "true"], "{label}");
    }
}

/// A saved model predicts the same when the file is opened again.
#[test]
fn a_saved_model() {
    let file = std::env::temp_dir().join(format!("pintail-boosting-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let sql = "SELECT sum(gradient_boosting_predict(m, [a, b])), max(gradient_boosting_proba(c, [a, b])[true]) FROM points, models";
    let first = {
        let mut con = Database::open(&file, false).unwrap().connect().unwrap();
        con.query("CREATE TABLE points AS SELECT n * 37 % 1009 AS a, n * 53 % 89 AS b FROM range(5000) r(n)")
            .unwrap();
        con.query(
            "CREATE TABLE models AS SELECT gradient_boosting_regression(a * b, [a, b]) AS m, \
             gradient_boosting(a > b, [a, b]) AS c FROM points",
        )
        .unwrap();
        con.query("CHECKPOINT").unwrap();
        row(&mut con, sql)
    };
    let mut con = Database::open(&file, false).unwrap().connect().unwrap();
    assert_eq!(row(&mut con, sql), first);
    drop(con);
    let _ = std::fs::remove_file(&file);
}

/// A macro of the user with the name of one of these functions is used first.
#[test]
fn macros_of_the_user_come_first() {
    let mut con = connect();
    for name in ["gradient_boosting", "gradient_boosting_predict"] {
        con.query(&format!("CREATE MACRO {name}(a, b) AS a + b")).unwrap();
        assert_eq!(one(&mut con, &format!("SELECT {name}(1, 2)")), "3", "{name}");
    }
}

#[test]
fn nulls() {
    let mut con = connect();
    let sql = "SELECT gradient_boosting(label, [a]), gradient_boosting_regression(y, [a]) FROM points WHERE n < 0";
    assert_eq!(row(&mut con, sql), ["NULL", "NULL"]);
    let sql = "SELECT m.n, gradient_boosting_predict(m, [4, 4]), gradient_boosting_predict(m, NULL), \
               gradient_boosting_predict(m, [1, NULL]), gradient_boosting_predict(CASE WHEN m IS NULL THEN m END, [1, 2]) \
               FROM (SELECT gradient_boosting_regression(y, [v, w], 1, 1) AS m FROM \
               (VALUES (1, 1, 1), (5, 5, 5), (7, NULL, 3), (7, 3, NULL), (NULL, 3, 3)) t(y, v, w))";
    assert_eq!(row(&mut con, sql), ["2", "5.0", "NULL", "NULL", "NULL"]);
}

/// In a window with one frame for a partition, its rows get their group's model. A frame that grows would need a fit for each row.
#[test]
fn models_of_windows() {
    let mut con = connect();
    let sql = "SELECT count(*), bool_and(w.m = g.m) FROM (SELECT n % 5 AS k, gradient_boosting(label, [a, b], 3) \
               OVER (PARTITION BY n % 5) AS m FROM points) w \
               JOIN (SELECT n % 5 AS k, gradient_boosting(label, [a, b], 3) AS m FROM points GROUP BY k) g USING (k)";
    assert_eq!(row(&mut con, sql), ["3000", "true"]);
    let sql = "SELECT gradient_boosting_regression(y, [a], 2) OVER (ORDER BY n) FROM points";
    let error = error(&mut con, sql);
    assert!(error.contains("a window whose frame grows"), "{error}");
}

#[test]
fn errors_say_what_is_wrong() {
    let mut con = connect();
    con.query("CREATE TABLE models AS SELECT gradient_boosting(two, [a, b], 2) AS m, decision_tree(two, [a, b]) AS t FROM points")
        .unwrap();
    let tree = "{'input': [0], 'threshold': [0.0::DOUBLE], 'above': [0], 'value': [1.0::DOUBLE]}";
    let model = |classes: &str, start: &str| {
        format!(
            "SELECT gradient_boosting_predict({{'classes': {classes}, 'start': {start}::DOUBLE[], 'trees': [{tree}], \
             'importance': [1.0::DOUBLE], 'n': 1}}, [5])"
        )
    };
    let (two_starts, no_start) = (model("['a', 'b']", "[0, 0]"), model("['a', 'b']", "[]"));
    let trees_left_over = model("['a', 'b', 'c']", "[0, 0, 0]");
    for (sql, part) in [
        (
            "SELECT gradient_boosting(label, [a], 0) FROM points",
            "rounds must be at least 1, got 0",
        ),
        (
            "SELECT gradient_boosting(label, [a], 9, 0) FROM points",
            "learning_rate must be at least 0.000001, got 0",
        ),
        (
            "SELECT gradient_boosting(label, [a], 9, 1.5) FROM points",
            "learning_rate can be 1 at most, got 1.5",
        ),
        (
            "SELECT gradient_boosting(label, [a], 9, 'nan'::DOUBLE) FROM points",
            "learning_rate must be at least 0.000001, got NaN",
        ),
        (
            "SELECT gradient_boosting(label, [a], 9, 0.1 + n) FROM points",
            "learning_rate",
        ),
        (
            "SELECT gradient_boosting(label, [a], 9, 0.1, 1 + n % 9) FROM points",
            "gradient_boosting: rounds, learning_rate, max_depth, min_rows must be the same for all rows",
        ),
        (
            "SELECT gradient_boosting_regression('inf'::DOUBLE, [a]) FROM points",
            "inf",
        ),
        (
            "SELECT gradient_boosting_regression(1e300, [a]) FROM points",
            "the numbers to predict are too large",
        ),
        ("SELECT gradient_boosting(a, [b]) FROM points", "explicit type casts"),
        (
            "SELECT gradient_boosting_predict(m, [a]) FROM points, models",
            "the model has 2 inputs, got 1",
        ),
        (&two_starts, "this is not a model of gradient_boosting"),
        (&no_start, "this is not a model of gradient_boosting"),
        (&trees_left_over, "this is not a model of gradient_boosting"),
    ] {
        let error = error(&mut con, sql);
        assert!(error.contains(part), "{sql}: {error}");
    }
    // a model of another kind is not taken for one
    for sql in [
        "SELECT gradient_boosting_predict(t, [1, 2]) FROM models",
        "SELECT decision_tree_predict(m, [1, 2]) FROM models",
    ] {
        let error = error(&mut con, sql);
        assert!(error.contains("No function matches"), "{sql}: {error}");
    }
}
