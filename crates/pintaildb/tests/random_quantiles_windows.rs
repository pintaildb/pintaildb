//! Filters with `random()`, quantiles and window functions give the rows they have to.

mod common;

use pintaildb::{Connection, Database};

/// Runs `test` on a database in memory and on one in a file, each with and without the optimizer.
fn each_way(test: impl Fn(&mut Connection)) {
    for (at, optimizer) in ["enable_optimizer", "disable_optimizer"].iter().enumerate() {
        let mut memory = Database::open_in_memory().unwrap().connect().unwrap();
        run(&mut memory, &format!("PRAGMA {optimizer}"));
        test(&mut memory);
        let name = std::thread::current().name().unwrap_or("test").to_string();
        let path = common::directory("random_quantiles_windows_").join(format!("{name}_{at}.db"));
        let mut file = Database::open(&path, Default::default()).unwrap().connect().unwrap();
        run(&mut file, &format!("PRAGMA {optimizer}"));
        test(&mut file);
    }
}

fn run(conn: &mut Connection, sql: &str) {
    conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// The first value of the result as text.
fn one(conn: &mut Connection, sql: &str) -> String {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

#[test]
fn equal_volatile_filters_are_evaluated_each() {
    each_way(|conn| {
        // the bounds are at least 12 standard deviations from the expected count
        for (condition, low, high) in [
            ("random() < 0.5 AND random() < 0.5", 23000, 27000),
            ("random() > 0.25 AND random() < 0.75", 54000, 58500),
            ("random() < 0.3 AND random() > 0.7", 7900, 10100),
            ("random() BETWEEN 0.25 AND 0.75", 48000, 52000),
            ("random() < 0.5 OR random() < 0.5", 73000, 77000),
        ] {
            let sql = format!("SELECT count(*) BETWEEN {low} AND {high} FROM range(100000) WHERE {condition}");
            assert_eq!(one(conn, &sql), "true", "{sql}");
        }
        for join in ["JOIN", "SEMI JOIN"] {
            let sql = format!(
                "SELECT count(*) BETWEEN 23000 AND 27000 FROM range(100000) a(x) {join} range(100000) b(y)
             ON x = y AND x + random() < y + 0.5 AND x + random() < y + 0.5"
            );
            assert_eq!(one(conn, &sql), "true", "{sql}");
        }
    });
}

#[test]
fn quantiles_of_other_orders_and_of_negative_values() {
    each_way(|conn| {
        run(
            conn,
            "CREATE TABLE q AS SELECT * FROM (VALUES (1, 100), (2, 200), (3, 300), (4, 400)) t(x, y)",
        );
        for (call, value) in [
            ("quantile_disc(x, 0.25 ORDER BY y DESC)", "1"),
            ("quantile_disc(x, 0.25 ORDER BY x DESC)", "4"),
            ("quantile_disc(0.25 ORDER BY x DESC)", "4"),
            ("quantile_disc(x, 0.25 ORDER BY q.x DESC)", "4"),
            ("quantile_disc(x, 0.25 ORDER BY x::INTEGER DESC)", "4"),
            ("quantile_disc(x, 0.25 ORDER BY x::BIGINT DESC)", "1"),
            ("quantile_cont(x, 0.25 ORDER BY y DESC)", "1.75"),
            ("quantile_cont(x, 0.25 ORDER BY x DESC)", "3.25"),
            ("percentile_disc(0.25) WITHIN GROUP (ORDER BY x DESC)", "4"),
            ("approx_quantile(-x, 1.0)", "-1"),
            ("approx_quantile(-x::DOUBLE, 0.99)", "-1.0"),
        ] {
            assert_eq!(one(conn, &format!("SELECT {call} FROM q")), value, "{call}");
        }
    });
}

#[test]
fn lag_and_lead_with_an_order_that_skip_nulls() {
    each_way(|conn| {
        run(
            conn,
            "CREATE TABLE t AS SELECT * FROM (VALUES (1, NULL), (2, 2), (3, NULL), (4, 4)) v(id, val)",
        );
        for (function, frame, expected) in [
            (
                "lag",
                "ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING",
                "[2, 4, 4, NULL]",
            ),
            (
                "lead",
                "ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING",
                "[NULL, NULL, 2, 2]",
            ),
            ("lag", "", "[NULL, NULL, NULL, NULL]"),
            ("lead", "", "[NULL, NULL, 2, 2]"),
        ] {
            let sql = format!(
            "SELECT list(w ORDER BY id)::VARCHAR FROM (SELECT id, {function}(val, 1, NULL ORDER BY id DESC IGNORE NULLS)
             OVER (ORDER BY id {frame}) AS w FROM t)"
        );
            assert_eq!(one(conn, &sql), expected, "{sql}");
        }
    });
}

#[test]
fn a_range_frame_over_the_key_of_its_partition() {
    each_way(|conn| {
        let sql = "SELECT list(s ORDER BY s)::VARCHAR FROM (SELECT sum(x) OVER (PARTITION BY x ORDER BY x
               RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS s FROM range(3) t(x))";
        assert_eq!(one(conn, sql), "[0, 1, 2]");
    });
}

/// Saved states of the largest value, of nothing, of values below zero and of others, on their own and combined.
#[test]
fn states_of_approx_quantile_keep_the_largest_value() {
    each_way(|conn| {
        run(
            conn,
            "CREATE TABLE s AS
             SELECT 'none' AS k, approx_quantile(x::DOUBLE, 1.0) EXPORT_STATE AS st FROM range(0) t(x)
             UNION ALL SELECT 'negative', approx_quantile(-x::DOUBLE, 1.0) EXPORT_STATE FROM range(1, 100) t(x)
             UNION ALL SELECT 'positive', approx_quantile(x::DOUBLE, 1.0) EXPORT_STATE FROM range(1, 100) t(x)",
        );
        let sql = "SELECT string_agg(coalesce(f::VARCHAR, '-'), ' ' ORDER BY a, b) FROM (
                   SELECT a.k AS a, b.k AS b, finalize(combine(a.st, b.st)) AS f FROM s a, s b WHERE a.k <= b.k)";
        assert_eq!(one(conn, sql), "-1.0 -1.0 99.0 - 99.0 99.0");
        let sql = "SELECT string_agg(coalesce(finalize(st)::VARCHAR, '-'), ' ' ORDER BY k) FROM s";
        assert_eq!(one(conn, sql), "-1.0 - 99.0");
    });
}
