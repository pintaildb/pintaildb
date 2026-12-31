//! With no directory to spill to, the work of a window on its rows counts for `memory_limit`: a window that needs more
//! fails instead of passing the limit.

use pintaildb_database::{ClientContext, DatabaseInstance};

fn run(connection: &mut ClientContext, sql: &str) {
    connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
}

#[test]
fn a_window_that_cannot_spill_stays_within_the_limit() {
    let database = DatabaseInstance::new();
    let mut connection = ClientContext::new(database);
    run(&mut connection, "SET threads = 4");
    run(&mut connection, "SET temp_directory = ''");
    run(
        &mut connection,
        "CREATE TABLE t AS SELECT (i % 7919)::INTEGER AS v, i::INTEGER AS i FROM range(1000000) r(i)",
    );
    run(&mut connection, "SET memory_limit = '100MB'");
    let ranked = "SELECT sum(r) FROM (SELECT rank(ORDER BY v) OVER \
                  (ORDER BY i ROWS BETWEEN 3 PRECEDING AND CURRENT ROW) AS r FROM t";
    let error = match connection.query(&format!("{ranked})")) {
        Ok(_) => panic!("the window should need more than the limit"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("Out of Memory"), "{error}");
    // what it took is back
    run(&mut connection, &format!("{ranked} WHERE i < 10000)"));
}

#[test]
fn windows_in_one_query_count_one_after_another() {
    let database = DatabaseInstance::new();
    let mut connection = ClientContext::new(database);
    run(&mut connection, "SET threads = 4");
    run(&mut connection, "SET temp_directory = ''");
    run(
        &mut connection,
        "CREATE TABLE t AS SELECT (i % 7919)::INTEGER AS v, i::INTEGER AS i FROM range(200000) r(i)",
    );
    // room for the arguments of one of the windows, not for those of all of them at once
    run(&mut connection, "SET memory_limit = '100MB'");
    let windows: Vec<String> = (0..12)
        .map(|at| {
            format!("rank(ORDER BY v + {at}) OVER (ORDER BY i ROWS BETWEEN 3 PRECEDING AND CURRENT ROW) AS r{at}")
        })
        .collect();
    // all results are read, or the optimizer would leave windows out
    let results: Vec<String> = (0..12).map(|at| format!("max(r{at})")).collect();
    let sql = format!(
        "SELECT {} FROM (SELECT {} FROM t)",
        results.join(", "),
        windows.join(", ")
    );
    run(&mut connection, &sql);
}
