//! What a window keeps in memory counts against the memory limit, as C++'s does: `pintaildb_memory()` shows it as
//! `WINDOW` while the rows leave, and nothing once the query is done.

use pintaildb::{Connection, Database};

const ROWS: usize = 500_000;

/// The bytes of windows in memory, and in temporary files or as if they were.
fn memory_and_files(connection: &mut Connection) -> (usize, usize) {
    let sql = "SELECT memory_usage_bytes, temporary_storage_bytes FROM pintaildb_memory() WHERE tag = 'WINDOW'";
    let result = connection.query(sql).unwrap();
    let bytes = |column| result.value(column, 0).try_to_string().unwrap().parse().unwrap();
    (bytes(0), bytes(1))
}

/// Both together.
fn held(connection: &mut Connection) -> usize {
    let (memory, files) = memory_and_files(connection);
    memory + files
}

#[test]
fn the_rows_of_a_window_count_while_they_leave() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    let mut other = db.connect().unwrap();
    for (threads, limit) in [(1, "4GB"), (4, "4GB"), (4, "5MB"), (16, "5MB")] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        connection.query(&format!("SET memory_limit = '{limit}'")).unwrap();
        assert_eq!(held(&mut other), 0);
        let (mut most, mut in_files, mut calls) = (0, 0, 0);
        connection
            .query_stream(
                &format!(
                    "SELECT i, row_number() OVER (PARTITION BY i % 1000 ORDER BY i DESC) AS r FROM range({ROWS}) t(i)"
                ),
                |_| {
                    calls += 1;
                    if calls % 50 == 1 {
                        let (memory, files) = memory_and_files(&mut other);
                        most = most.max(memory);
                        in_files = in_files.max(files);
                    }
                    Ok(())
                },
            )
            .unwrap();
        // the number, its place in the order and the result
        let least = ROWS * 24;
        let fits = match limit {
            "4GB" => (least..3 * least).contains(&most) && in_files == 0,
            // the rows are in files, but for those that are worked on, which may be none when the memory is looked at
            _ => most <= 5_000_000 && in_files >= ROWS * 8,
        };
        assert!(fits, "{threads} threads, {limit}: {most} bytes, {in_files} in files");
        assert_eq!(held(&mut other), 0, "{threads} threads, {limit}");
    }
}

/// A query that ends while its window gathers rows, on an error or because it is interrupted, gives its memory back,
/// also what its threads had counted ahead.
#[test]
fn a_window_that_ends_early_leaves_nothing_counted() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    let mut other = db.connect().unwrap();
    for sql in ["SET threads = 16", "SET memory_limit = '5MB'"] {
        connection.query(sql).unwrap();
    }
    let window = |value: &str, rows: usize| {
        format!("SELECT max(r) FROM (SELECT row_number() OVER (PARTITION BY {value}) AS r FROM range({rows}) t(i))")
    };
    let wrong = window("CAST(CASE WHEN i = 900000 THEN 'x' ELSE '1' END AS INTEGER)", 1_000_000);
    let error = connection.query(&wrong).expect_err("not a number").to_string();
    assert!(error.contains("Conversion Error"), "{error}");
    assert_eq!(held(&mut other), 0, "an error");

    let handle = connection.interrupt_handle();
    let interrupt = std::thread::spawn(move || {
        // once the window holds rows, or after a while in any case
        let mut seen = 0;
        for _ in 0..3000 {
            seen = held(&mut other);
            if seen > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        handle.interrupt();
        (other, seen)
    });
    let error = connection
        .query(&window("i % 1000", 30_000_000))
        .expect_err("interrupted")
        .to_string();
    let (mut other, seen) = interrupt.join().unwrap();
    assert!(error.contains("Interrupt"), "{error}");
    assert!(seen > 0);
    assert_eq!(held(&mut other), 0, "an interrupt");
}

/// Rows of a window that are far more than the limit don't stop the query, nor what runs beside it: a join, groups
/// and a sort then write to files earlier, and give what they give without a limit.
#[test]
fn queries_with_a_window_past_the_limit_still_work() {
    let directory = std::env::temp_dir().join(format!("pintail-window-memory-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    for sql in [
        &format!("SET temp_directory = '{}'", directory.display()),
        "CREATE TABLE t AS SELECT i, i * 7919 % 50021 AS k, 'a text that is not short, ' || i % 3001 AS s FROM range(300000) r(i)",
    ] {
        connection.query(sql).unwrap();
    }
    let window = "SELECT i, k, s, row_number() OVER (PARTITION BY k ORDER BY i) AS r, sum(i) OVER (PARTITION BY s ORDER BY i) AS q FROM t";
    for sql in [
        format!("SELECT count(*), sum(r), sum(q), max(s) FROM ({window})"),
        format!(
            "SELECT count(*), sum(c), max(m) FROM (SELECT k, count(*) AS c, max(s || r) AS m FROM ({window}) GROUP BY k)"
        ),
        format!("SELECT count(*), sum(w.r * t.k), max(w.s) FROM ({window}) w JOIN t ON w.i = t.i"),
        format!("SELECT i, r, q FROM ({window}) ORDER BY s, i DESC LIMIT 5 OFFSET 200000"),
    ] {
        let mut answers = Vec::new();
        for (threads, limit) in [(4, "4GB"), (1, "30MB"), (4, "30MB")] {
            connection.query(&format!("SET threads = {threads}")).unwrap();
            connection.query(&format!("SET memory_limit = '{limit}'")).unwrap();
            let result = connection
                .query(&sql)
                .unwrap_or_else(|e| panic!("{threads} threads, {limit}: {sql}: {e}"));
            let rows: Vec<Vec<String>> = (0..result.row_count())
                .map(|row| {
                    (0..result.column_count())
                        .map(|column| format!("{:?}", result.value(column, row)))
                        .collect()
                })
                .collect();
            answers.push(rows);
        }
        assert!(
            !answers[0].is_empty() && answers.iter().all(|answer| *answer == answers[0]),
            "{sql}"
        );
    }
    drop(connection);
    std::fs::remove_dir_all(&directory).unwrap();
}
