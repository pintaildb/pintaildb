//! `dynamic_or_filter_threshold` is a setting of a connection: two connections that plan the same join at the same
//! time on two threads each get the join filter of their own threshold, an IN list of the build's keys under it and
//! only the filter of their hashes over it. And `disabled_optimizers` is a setting of a database: one that turns off
//! `join_filter_pushdown` doesn't turn it off for another database of the same process.

use pintaildb::{Connection, Database};
use std::sync::{Arc, Barrier};

/// What the plan of a connection must show.
type Check = fn(&str) -> bool;

fn text(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut out = String::new();
    for row in 0..result.row_count() {
        for column in 0..result.column_count() {
            out.push_str(&result.value(column, row).try_to_string().unwrap_or_default());
            out.push('\t');
        }
        out.push('\n');
    }
    out
}

#[test]
fn join_filter_settings_belong_to_their_connection() {
    let database = Arc::new(Database::open_in_memory().unwrap());
    let mut setup = database.connect().unwrap();
    text(&mut setup, "CREATE TABLE p AS SELECT i AS a FROM range(1000000) t(i)");
    text(
        &mut setup,
        "CREATE TABLE b AS SELECT * FROM (VALUES (42::BIGINT), (44::BIGINT)) t(b)",
    );
    let query = "EXPLAIN ANALYZE SELECT count(*) FROM p JOIN b ON p.a = b.b";
    // as the corpus's null_safe_runtime_filter_plan.test: without these the scan gets the build's range as a
    // filter of its own when the plan is made
    const PLAIN: &str = "statistics_propagation,join_order,build_side_probe_side,compressed_materialization";
    // `disabled_optimizers` is a setting of the whole database
    text(&mut setup, &format!("SET disabled_optimizers = '{PLAIN}'"));
    // the IN list of the build's keys under threshold 50, only the filter of their hashes (`PRF`) at 0
    let cases: [(&str, Check); 2] = [
        ("SET dynamic_or_filter_threshold = 50", |plan| {
            plan.contains("a IN (42, 44)")
        }),
        ("SET dynamic_or_filter_threshold = 0", |plan| {
            plan.contains("a IN PRF(b)") && !plan.contains("a IN (42, 44)")
        }),
    ];
    let start = Arc::new(Barrier::new(cases.len()));
    let threads: Vec<_> = cases
        .into_iter()
        .map(|(setting, expected)| {
            let database = database.clone();
            let start = start.clone();
            std::thread::spawn(move || {
                let mut connection = database.connect().unwrap();
                text(&mut connection, "SET threads = 1");
                text(&mut connection, setting);
                start.wait();
                // each plan applies the connection's settings: the quick queries keep doing so while the other
                // connection plans its join
                for round in 0..2000 {
                    if round % 50 == 0 {
                        let plan = text(&mut connection, query);
                        assert!(expected(&plan), "{setting}:\n{plan}");
                    } else {
                        text(&mut connection, "SELECT 1");
                    }
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
}

#[test]
fn join_filter_pushdown_belongs_to_its_database() {
    let tables = |database: &Database, disabled: &str| {
        let mut connection = database.connect().unwrap();
        text(&mut connection, "SET threads = 1");
        text(
            &mut connection,
            "CREATE TABLE p AS SELECT i AS a FROM range(1000000) t(i)",
        );
        text(
            &mut connection,
            "CREATE TABLE b AS SELECT * FROM (VALUES (42::BIGINT), (44::BIGINT)) t(b)",
        );
        text(
            &mut connection,
            &format!(
                "SET disabled_optimizers = 'statistics_propagation,join_order,build_side_probe_side,\
                 compressed_materialization{disabled}'"
            ),
        );
        connection
    };
    let query = "EXPLAIN ANALYZE SELECT count(*) FROM p JOIN b ON p.a = b.b";
    let (with, without) = (Database::open_in_memory().unwrap(), Database::open_in_memory().unwrap());
    let (mut with, mut without) = (tables(&with, ""), tables(&without, ",join_filter_pushdown"));
    let start = Arc::new(Barrier::new(2));
    let other = start.clone();
    // the database without the filters plans all the time while the other plans its joins
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = done.clone();
    let planner = std::thread::spawn(move || {
        other.wait();
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            text(&mut without, "SELECT 1");
        }
        let plan = text(&mut without, query);
        assert!(!plan.contains("Dynamic Filters"), "{plan}");
    });
    start.wait();
    for _ in 0..40 {
        let plan = text(&mut with, query);
        assert!(plan.contains("a IN (42, 44)"), "{plan}");
    }
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    planner.join().unwrap();
}
