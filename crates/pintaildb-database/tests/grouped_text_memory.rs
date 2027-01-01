//! The long texts that `min`, `max`, `first` and the like keep for each group count for `memory_limit`.

use pintaildb_database::{ClientContext, DatabaseInstance};

const AGGREGATES: [&str; 9] = [
    "min(x)",
    "max(x)",
    "first(x)",
    "any_value(x)",
    "arg_min(x, i)",
    "arg_max(x, i)",
    // (the long text is what they compare)
    "arg_min(i, x)",
    "arg_max(i, x)",
    "max({'a': x})",
];

fn run(connection: &mut ClientContext, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    match result.row_count() {
        0 => String::new(),
        _ => result.value(0, 0).try_to_string().unwrap(),
    }
}

/// The length of all results of `aggregate` over 60,000 texts of 2,000 characters and more, in groups of `group`.
fn query(aggregate: &str, group: &str) -> String {
    format!(
        "SELECT sum(length(v::VARCHAR)) FROM (SELECT {group} AS g, {aggregate} AS v \
         FROM (SELECT i, repeat('x', 2000) || (100000 + i) AS x FROM range(60000) r(i)) GROUP BY g)"
    )
}

fn connect(threads: usize) -> ClientContext {
    let mut connection = ClientContext::new(DatabaseInstance::new());
    run(&mut connection, &format!("SET threads = {threads}"));
    connection
}

#[test]
fn a_text_for_each_group_does_not_pass_the_limit() {
    for threads in [1, 4] {
        let mut connection = connect(threads);
        run(&mut connection, "SET temp_directory = ''");
        for aggregate in AGGREGATES {
            run(&mut connection, "SET memory_limit = '48MB'");
            let sql = query(aggregate, "i");
            match connection.query(&sql) {
                Ok(_) => panic!("{aggregate} on {threads} threads should need more than the limit"),
                Err(error) => assert!(error.to_string().contains("Out of Memory"), "{aggregate}: {error}"),
            }
            // what it took is back, and texts that no group keeps take nothing
            let expected = match aggregate {
                "max({'a': x})" => 20 * 2013,
                // 0 to 19, and 59,980 to 59,999
                "arg_min(i, x)" => 10 + 10 * 2,
                "arg_max(i, x)" => 20 * 5,
                _ => 20 * 2006,
            };
            assert_eq!(
                run(&mut connection, &query(aggregate, "i % 20")),
                expected.to_string(),
                "{aggregate}"
            );
        }
    }
}

#[test]
fn long_texts_among_short_ones_count() {
    for threads in [1, 4] {
        let mut connection = connect(threads);
        run(&mut connection, "SET temp_directory = ''");
        run(&mut connection, "SET memory_limit = '48MB'");
        // every second text, those of the last rows, and few, but very long ones: 120 MB each time
        for (long, length) in [
            ("i % 2 = 1", 4000),
            ("i >= 30000", 4000),
            ("i % 1000 = 7", 2_000_000),
            ("i % 5000 = 4321", 10_000_000),
        ] {
            let sql = format!(
                "SELECT count(v) FROM (SELECT i AS g, \
                 max(CASE WHEN {long} THEN repeat('x', {length}) || i ELSE 'a' END) AS v FROM range(60000) r(i) GROUP BY g)"
            );
            match connection.query(&sql) {
                Ok(_) => panic!("{long} on {threads} threads should need more than the limit"),
                Err(error) => assert!(error.to_string().contains("Out of Memory"), "{long}: {error}"),
            }
        }
    }
}

#[test]
fn the_groups_go_to_files_where_they_can() {
    for threads in [1, 4] {
        let mut connection = connect(threads);
        for aggregate in AGGREGATES {
            run(&mut connection, "RESET memory_limit");
            let sql = query(aggregate, "i // 2");
            let expected = run(&mut connection, &sql);
            run(&mut connection, "SET memory_limit = '64MB'");
            assert_eq!(run(&mut connection, &sql), expected, "{aggregate} on {threads} threads");
        }
    }
}

/// What operators hold for groups now, in bytes.
fn held(connection: &mut ClientContext) -> String {
    run(
        connection,
        "SELECT memory_usage_bytes FROM pintaildb_memory() WHERE tag = 'HASH_TABLE'",
    )
}

#[test]
fn a_text_that_another_one_replaces_is_given_back() {
    let mut connection = connect(1);
    run(&mut connection, "SET temp_directory = ''");
    run(&mut connection, "SET memory_limit = '64MB'");
    // six times 20 MB of texts, each replaced by a short one before the next come
    let sql = "SELECT sum(length(v)) FROM (SELECT (i // 20000) * 10000 + i % 10000 AS g, \
               min(CASE WHEN i % 20000 < 10000 THEN repeat('x', 2000) || i ELSE 'a' END) AS v \
               FROM range(120000) r(i) GROUP BY g)";
    assert_eq!(run(&mut connection, sql), "60000");
}

#[test]
fn the_memory_is_given_back_at_the_end() {
    for threads in [1, 4] {
        let mut connection = connect(threads);
        run(&mut connection, "SET temp_directory = ''");
        let before = held(&mut connection);
        for aggregate in AGGREGATES {
            run(&mut connection, "SET memory_limit = '48MB'");
            assert!(connection.query(&query(aggregate, "i")).is_err(), "{aggregate}");
            assert_eq!(
                held(&mut connection),
                before,
                "{aggregate} on {threads} threads, after the error"
            );
            run(&mut connection, "RESET memory_limit");
            run(&mut connection, &query(aggregate, "i"));
            assert_eq!(
                held(&mut connection),
                before,
                "{aggregate} on {threads} threads, after its end"
            );
        }
    }
}

/// Groups of integers with a small range have their states in slots, which can't go to files: a state that gets too large
/// for the limit gives them up, on one thread or on some of several, and no row is lost for it.
#[test]
fn groups_in_slots_give_the_same_where_they_go_to_files() {
    const AGGREGATES: [&str; 21] = [
        "min(x)",
        "max(x)",
        "min([a])",
        "max([a])",
        "max({'i': a, 'x': x})",
        "min(b)",
        "max(d)",
        "arg_min(x, a)",
        "arg_max(x, a)",
        "arg_min(a, x)",
        "arg_max([a], x)",
        "min(x, 3)",
        "arg_max(x, a, 2)",
        "first(x ORDER BY a)",
        "last(x ORDER BY a)",
        "max(x) FILTER (a % 3 = 1)",
        "mode(a % 7 = 1)",
        "count(DISTINCT x)",
        "sum(a)",
        "min(x), sum(a), max([a])",
        "median(a)",
    ];
    let of = |aggregate: &str, group: &str, settings: &[&str]| {
        let mut connection = connect(1);
        run(
            &mut connection,
            "CREATE TABLE t AS SELECT i AS a, 'a long text of this row ' || i AS x, encode('bytes of a row ' || i) AS b, \
             [i, i + 1] AS d FROM range(30000) r(i)",
        );
        for setting in settings {
            run(&mut connection, setting);
        }
        run(
            &mut connection,
            &format!(
                "SELECT concat_ws(' ', count(*), sum(n), md5(string_agg(v, '|' ORDER BY g))) FROM (SELECT {group} AS g, \
                 count(*) AS n, concat_ws(',', {aggregate}) AS v FROM t GROUP BY g)"
            ),
        )
    };
    for group in ["a % 2", "a % 500", "a // 20", "a % 5000"] {
        for aggregate in AGGREGATES {
            let expected = of(aggregate, group, &[]);
            for settings in [
                &["SET debug_force_external = true"][..],
                &["SET debug_force_external = true", "SET threads = 4"],
                &["SET memory_limit = '24MB'", "SET threads = 4"],
            ] {
                let found = of(aggregate, group, settings);
                assert_eq!(found, expected, "{aggregate} by {group}, {settings:?}");
            }
        }
    }
}

/// Many groups of integers, whose states threads have in slots as well: those take all their memory from the start, so
/// they don't get too large later.
#[test]
fn many_groups_in_slots_give_the_same_within_the_limit() {
    let of = |aggregate: &str, settings: &[&str]| {
        let mut connection = connect(1);
        run(
            &mut connection,
            "CREATE TABLE t AS SELECT i AS a, hash(i) % 200000 AS g FROM range(1000000) r(i)",
        );
        for setting in settings {
            run(&mut connection, setting);
        }
        run(
            &mut connection,
            &format!(
                "SELECT concat_ws(' ', count(*), sum(n), sum(hash(g, v))) FROM \
                 (SELECT g, count(*) AS n, {aggregate} AS v FROM t GROUP BY g)"
            ),
        )
    };
    for aggregate in ["sum(a)", "max(a)", "max('a long text of this row ' || a)"] {
        let expected = of(aggregate, &[]);
        for settings in [
            &["SET debug_force_external = true"][..],
            &["SET debug_force_external = true", "SET threads = 4"],
            &["SET memory_limit = '60MB'", "SET threads = 4"],
            &["SET memory_limit = '150MB'", "SET threads = 4"],
        ] {
            assert_eq!(of(aggregate, settings), expected, "{aggregate}, {settings:?}");
        }
    }
}
