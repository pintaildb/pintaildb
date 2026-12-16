//! The bounds of a table's columns are found on all threads, and are the same as on one: of a
//! column of floating point numbers whose bound is a zero, that zero has the sign of the first zero
//! of the rows, whichever thread found it.

use pintaildb::{Connection, Database};

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
}

fn value(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    result
        .collection
        .get_value(0, 0)
        .unwrap()
        .try_to_string()
        .unwrap_or_default()
}

/// The `min` and `max` that `stats` gives a column of table `t`.
fn bounds(connection: &mut Connection, column: &str) -> (String, String) {
    let min = value(connection, &format!("SELECT stats({column})['min'] FROM t LIMIT 1"));
    let max = value(connection, &format!("SELECT stats({column})['max'] FROM t LIMIT 1"));
    (min, max)
}

#[test]
fn a_zero_bound_has_the_sign_of_the_first_zero() {
    // rows over many morsels, the first zero far from the start
    let tables = [
        // -0.0 first, then 0.0 and -0.0 by turns
        (
            "CASE WHEN i < 2000000 THEN i + 1.0 WHEN i % 2 = 0 THEN -0.0::DOUBLE ELSE 0.0::DOUBLE END",
            ("-0.0", "2000000.0"),
        ),
        // 0.0 first
        (
            "CASE WHEN i < 2000000 THEN i + 1.0 WHEN i % 2 = 0 THEN 0.0::DOUBLE ELSE -0.0::DOUBLE END",
            ("0.0", "2000000.0"),
        ),
        // both bounds zeros, of the sign of the first
        (
            "CASE WHEN i % 1000 = 999 THEN -0.0::DOUBLE ELSE 0.0::DOUBLE END",
            ("0.0", "0.0"),
        ),
        (
            "CASE WHEN i % 1000 = 0 THEN -0.0::FLOAT ELSE 0.0::FLOAT END",
            ("-0.0", "-0.0"),
        ),
        // a zero that is only the greatest
        (
            "CASE WHEN i % 1000 = 500 THEN 0.0::DOUBLE WHEN i % 1000 = 999 THEN -0.0::DOUBLE ELSE -i - 1.0 END",
            ("-2999999.0", "0.0"),
        ),
    ];
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    run(&mut connection, "SET threads = 8");
    for (expression, (min, max)) in tables {
        for _ in 0..3 {
            run(
                &mut connection,
                &format!("CREATE OR REPLACE TABLE t AS SELECT {expression} AS z FROM range(3000000) r(i)"),
            );
            assert_eq!(
                bounds(&mut connection, "z"),
                (min.to_string(), max.to_string()),
                "{expression}"
            );
        }
    }
}

#[test]
fn bounds_found_on_threads_are_the_least_and_greatest_values() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    run(&mut connection, "SET threads = 8");
    run(
        &mut connection,
        "CREATE TABLE t AS SELECT i, CASE WHEN i % 1000 = 7 THEN 'NaN'::DOUBLE ELSE i / 7.0 END d, \
         (i % 333)::FLOAT f, i % 3 = 0 b, 'ORD-' || lpad((i * 7919 % 1000003)::VARCHAR, 8, '0') s, \
         CASE WHEN i % 5 = 0 THEN 'é' || i END u, 'k' || (i % 97) || repeat('x', (i % 20)::INTEGER) l \
         FROM range(2000000) r(i)",
    );
    // (`u` has unicode, whose bounds `stats` shows as bytes)
    for column in ["i", "d", "f", "b", "s", "l"] {
        let (min, max) = bounds(&mut connection, column);
        run(&mut connection, "SET disabled_optimizers = 'statistics_propagation'");
        let least = value(&mut connection, &format!("SELECT min({column}) FROM t"));
        let greatest = value(&mut connection, &format!("SELECT max({column}) FROM t"));
        run(&mut connection, "RESET disabled_optimizers");
        // (a string's bounds are its first bytes)
        assert!(
            least.starts_with(&min) && greatest.starts_with(&max),
            "{column}: {min} {max}, {least} {greatest}"
        );
        if !["s", "l"].contains(&column) {
            assert_eq!((min, max), (least, greatest), "{column}");
        }
    }
}
