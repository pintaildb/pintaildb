//! `kmeans` and `kmeans_predict` through SQL. The expected numbers are those of scikit-learn 1.10 (`KMeans`).

use pintaildb::{Connection, Database};

/// 3000 points: x and y around four places, and a and b with no gaps between them.
fn connect() -> Connection {
    let mut con = Database::open_in_memory().unwrap().connect().unwrap();
    con.query(
        "CREATE TABLE points AS SELECT n, c, c % 2 * 20 + (n * 37 % 101) / 20.0::DOUBLE AS x, \
         c // 2 * 30 + (n * 53 % 89) / 10.0::DOUBLE AS y, n % 3 * 1.5::DOUBLE + (n * 37 % 101) / 20.0::DOUBLE AS a, \
         (n * 53 % 89) / 10.0::DOUBLE AS b FROM (SELECT n, (n * 7 + n // 11) % 4 AS c FROM range(3000) r(n))",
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
fn the_model_is_that_of_scikit_learn() {
    let mut con = connect();
    let expected = [
        2.484718826405869,
        4.3854523227383915,
        2.5122860635696806,
        34.41136919315404,
        22.49325513196481,
        34.41246334310851,
        22.511803519061584,
        4.402785923753671,
    ];
    for seed in ["", ", 1", ", -7"] {
        let sql = format!(
            "SELECT m.centers, m.n, m.inertia, m.converged FROM (SELECT kmeans([x, y], 4{seed}) AS m FROM points)"
        );
        let model = row(&mut con, &sql);
        near(&model[0], &expected, 1e-13);
        assert_eq!([&model[1], &model[3]], ["[818, 818, 682, 682]", "true"]);
        near(&model[2], &[26186.4493831425], 1e-12);
    }
    // the best of 20 runs of scikit-learn has 11689.07
    let sql = "SELECT m.inertia BETWEEN 11689 AND 12000, m.converged FROM (SELECT kmeans([a, b], 3) AS m FROM points)";
    assert_eq!(row(&mut con, sql), ["true", "true"]);
}

/// The model says of its own rows what `kmeans_predict` says of them.
#[test]
fn prediction_and_model_agree() {
    let mut con = connect();
    con.query("CREATE TABLE models AS SELECT n % 5 AS g, kmeans([a, b], 6) AS m FROM points GROUP BY g")
        .unwrap();
    let sql = "SELECT count(*), bool_and(rows = m.n[cluster]), \
               max(abs(distances - inertia)) < 1e-6 FROM (SELECT g, any_value(m) AS m, cluster, count(*) AS rows, \
               any_value(m.inertia) AS inertia, sum(sum((a - m.centers[cluster][1]) ** 2 + (b - m.centers[cluster][2]) ** 2)) \
               OVER (PARTITION BY g) AS distances FROM (SELECT g, m, a, b, kmeans_predict(m, [a, b]) AS cluster \
               FROM points JOIN models ON g = n % 5) GROUP BY g, cluster)";
    assert_eq!(row(&mut con, sql), ["30", "true", "true"]);
}

/// The same digits with any number of threads, in any order of the rows, and where rows go to files.
#[test]
fn every_run_gives_the_same_digits() {
    let mut con = connect();
    con.query("CREATE TABLE big AS SELECT n + 3000 * i AS n, a + i / 7.0::DOUBLE AS a, b FROM points, range(60) r(i)")
        .unwrap();
    let directory = std::env::temp_dir().join(format!("pintail-kmeans-{}", std::process::id()));
    con.query(&format!("SET temp_directory = '{}'", directory.display()))
        .unwrap();
    let models = |con: &mut Connection, from: &str, group: &str| {
        let sql = format!(
            "SELECT string_agg(m::VARCHAR, ' ' ORDER BY k) FROM (SELECT {group} AS k, kmeans([a, b, a * b], 5) AS m \
             FROM {from} GROUP BY k)"
        );
        one(con, &sql)
    };
    for group in ["1", "n % 50", "n % 2003"] {
        con.query("SET threads = 1").unwrap();
        let first = models(&mut con, "big", group);
        assert!(first.contains("centers"), "{first:.200}");
        con.query("SET threads = 8").unwrap();
        assert!(models(&mut con, "big", group) == first, "threads, {group}");
        let shuffled = "(SELECT * FROM big ORDER BY hash(n))";
        assert!(models(&mut con, shuffled, group) == first, "order, {group}");
    }
    con.query("RESET threads").unwrap();
    // 180,000 rows of 40 numbers are 58 MB
    let wide = "SELECT m::VARCHAR FROM (SELECT kmeans(list_resize([a, b, a * b], 40, 1), 3) AS m FROM big)";
    let first = one(&mut con, wide);
    con.query("SET memory_limit = '80MB'").unwrap();
    assert!(one(&mut con, wide) == first, "limit");
    let held = "SELECT memory_usage_bytes FROM pintaildb_memory() WHERE tag = 'HASH_TABLE'";
    assert_eq!(one(&mut con, held), "0");
    let _ = std::fs::remove_dir_all(directory);
}

/// A fit that takes long can be stopped, and leaves no file and no memory taken.
#[test]
fn a_fit_can_be_interrupted() {
    let mut con = connect();
    let directory = std::env::temp_dir().join(format!("pintail-kmeans-stop-{}", std::process::id()));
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
        "SELECT kmeans([random(), random(), random(), random(), random(), random()], 700) FROM range(1000000) r(i)",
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

/// Rows that are often the same, and fewer different ones than clusters.
#[test]
fn few_different_rows() {
    let mut con = connect();
    let model = |con: &mut Connection, k: usize, from: &str| {
        row(
            con,
            &format!("SELECT m.centers, m.n, m.inertia, m.converged FROM (SELECT kmeans([v], {k}) AS m FROM {from})"),
        )
    };
    assert_eq!(
        model(&mut con, 5, "(VALUES (1), (1), (7), (3)) t(v)"),
        ["[[1.0], [3.0], [7.0]]", "[2, 1, 1]", "0.0", "true"]
    );
    assert_eq!(
        model(&mut con, 1, "(VALUES (1), (3)) t(v)"),
        ["[[2.0]]", "[2]", "2.0", "true"]
    );
    assert_eq!(
        model(&mut con, 2, "(VALUES (0.0), (-0.0)) t(v)"),
        ["[[0.0]]", "[2]", "0.0", "true"]
    );
    // the first centers are chosen among 32,768 of the rows, which may not have the rare ones
    let rare = "(SELECT CASE WHEN i < 4 THEN 10 * i + 10 ELSE 0 END AS v FROM range(200000) r(i))";
    assert_eq!(
        model(&mut con, 5, rare),
        [
            "[[0.0], [10.0], [20.0], [30.0], [40.0]]",
            "[199996, 1, 1, 1, 1]",
            "0.0",
            "true"
        ]
    );
}

#[test]
fn nulls() {
    let mut con = connect();
    assert_eq!(one(&mut con, "SELECT kmeans([x], 2) FROM points WHERE n < 0"), "NULL");
    let sql = "SELECT m.centers, m.n FROM (SELECT kmeans([v, w], 2) AS m FROM \
               (VALUES (1, 1), (5, 5), (NULL, 3), (3, NULL)) t(v, w))";
    assert_eq!(row(&mut con, sql), ["[[1.0, 1.0], [5.0, 5.0]]", "[1, 1]"]);
    let sql = "SELECT kmeans_predict(m, [4, 4]), kmeans_predict(m, [3, 3]), kmeans_predict(m, NULL), \
               kmeans_predict(m, [1, NULL]), kmeans_predict(CASE WHEN m IS NULL THEN m END, [1, 2]) \
               FROM (SELECT kmeans([v, v], 2) AS m FROM (VALUES (1), (5)) t(v))";
    assert_eq!(row(&mut con, sql), ["2", "1", "NULL", "NULL", "NULL"]);
}

/// In a window with one frame for a partition, its rows get their group's model. A frame that grows would need a fit for each row.
#[test]
fn models_of_windows() {
    let mut con = connect();
    let sql = "SELECT count(*), bool_and(w.m = g.m) FROM (SELECT n % 5 AS k, kmeans([a, b], 3) OVER (PARTITION BY n % 5) AS m \
               FROM points) w JOIN (SELECT n % 5 AS k, kmeans([a, b], 3) AS m FROM points GROUP BY k) g USING (k)";
    assert_eq!(row(&mut con, sql), ["3000", "true"]);
    let error = error(&mut con, "SELECT kmeans([a, b], 3) OVER (ORDER BY n) FROM points");
    assert!(error.contains("a window whose frame grows"), "{error}");
}

#[test]
fn errors_say_what_is_wrong() {
    let mut con = connect();
    con.query("CREATE TABLE models AS SELECT kmeans([x, y], 4) AS m FROM points")
        .unwrap();
    for (sql, part) in [
        ("SELECT kmeans([], 2) FROM points", "the list of inputs is empty"),
        ("SELECT kmeans([x], 0) FROM points", "k must be from 1 to 10000, got 0"),
        ("SELECT kmeans([x], 1 + n) FROM points", "must be the same for all rows"),
        ("SELECT kmeans([x], 2, n) FROM points", "must be the same for all rows"),
        (
            "SELECT kmeans(CASE WHEN n > 9 THEN [x] ELSE [x, y] END, 2) FROM points",
            "same length",
        ),
        ("SELECT kmeans([x, 'inf'::DOUBLE], 2) FROM points", "input 2 is inf"),
        ("SELECT kmeans([1e200 * x], 2) FROM points", "too large"),
        (
            "SELECT kmeans_predict(m, [x]) FROM points, models",
            "the model has 2 inputs, got 1",
        ),
        (
            "SELECT kmeans_predict(m, [1, 'nan'::DOUBLE]) FROM models",
            "input 2 is NaN",
        ),
    ] {
        let error = error(&mut con, sql);
        assert!(error.contains(part), "{sql}: {error}");
    }
}
