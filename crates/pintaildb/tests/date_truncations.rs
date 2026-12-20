//! `date_trunc` of DATE columns: the typed path a constant part name takes gives what the path of one row at a time
//! gives, which a part name that is not constant still takes.

use pintaildb::{Connection, Database};

const PARTS: &[&str] = &[
    "millennium",
    "century",
    "decade",
    "year",
    "quarter",
    "month",
    "week",
    "yearweek",
    "isoyear",
    "day",
    "dow",
    "isodow",
    "doy",
    "julian",
    "hour",
    "minute",
    "second",
    "epoch",
    "milliseconds",
    "microseconds",
];

/// Parts that `date_trunc` does not take.
const REFUSED: &[&str] = &["era", "timezone", "timezone_hour", "timezone_minute"];

/// The last day (and minus it, the first) whose microseconds fit in 64 bits.
const LAST_DAY: i32 = 106_751_991;

fn one(conn: &mut Connection, sql: &str) -> String {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

/// The value as text, or the error.
fn outcome(conn: &mut Connection, sql: &str) -> Result<String, String> {
    match conn.query(sql) {
        Ok(result) => Ok(result.try_value(0, 0).unwrap().try_to_string().unwrap()),
        Err(e) => Err(e.to_string()),
    }
}

#[test]
fn truncations_of_dates_are_those_of_each_row() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    // every day of 1950 to 2049, in order, falling and shuffled; days around the year 1; days 4987 apart over almost
    // all of the range, before the common era too; the infinities and NULL among them
    conn.query(
        "CREATE TABLE t AS SELECT i, DATE '1970-01-01' + i AS d FROM (
           SELECT i::INTEGER AS i FROM range(-7305, 29220) r(i)
           UNION ALL SELECT i FROM (SELECT (29220 - i)::INTEGER AS i FROM range(36000) r(i))
           UNION ALL SELECT i FROM (SELECT i::INTEGER AS i FROM range(-7305, 29220) r(i) ORDER BY hash(i))
           UNION ALL SELECT (i - 719162)::INTEGER FROM range(-3000, 3000) r(i)
           UNION ALL SELECT (i * 4987)::INTEGER FROM range(-21400, 21400) r(i))",
    )
    .unwrap();
    conn.query(
        "CREATE TABLE mixed AS SELECT i, CASE WHEN i % 7 = 0 THEN NULL WHEN i % 11 = 0 THEN 'infinity'::DATE \
         WHEN i % 13 = 0 THEN '-infinity'::DATE ELSE d END AS d FROM t",
    )
    .unwrap();
    for (threads, table) in [(1, "t"), (4, "mixed")] {
        conn.query(&format!("SET threads = {threads}")).unwrap();
        let rows = one(&mut conn, &format!("SELECT count(d) FROM {table}"));
        for part in PARTS {
            // `['x'][1 + i % 1]` is 'x', but not a constant
            let sql = format!(
                "SELECT count(*) FILTER (WHERE date_trunc('{part}', d) IS DISTINCT FROM \
                 date_trunc(['{part}'][1 + i % 1], d)) FROM {table}"
            );
            assert_eq!(one(&mut conn, &sql), "0", "date_trunc '{part}' of {table}");
            let sql = format!("SELECT count(date_trunc('{part}', d)) FROM {table}");
            assert_eq!(one(&mut conn, &sql), rows, "date_trunc '{part}' of {table}, not NULL");
        }
    }
    assert_eq!(
        one(
            &mut conn,
            "SELECT string_agg(DISTINCT date_trunc('month', d)::VARCHAR, ',' ORDER BY date_trunc('month', d)::VARCHAR) \
             FROM mixed WHERE NOT isfinite(d)"
        ),
        "-infinity,infinity"
    );
    // the parts of the clock give the start of the day
    for part in ["hour", "minute", "second", "milliseconds", "microseconds"] {
        let sql = format!("SELECT count(*) FILTER (WHERE date_trunc('{part}', d) <> d::TIMESTAMP) FROM t");
        assert_eq!(one(&mut conn, &sql), "0", "date_trunc '{part}'");
    }
}

#[test]
fn dates_at_the_ends_of_the_range_give_the_same_value_or_error() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    let mut errors = 0;
    for sign in [1, -1] {
        for near in [-400, -40, -31, -30, -8, -7, -6, -5, -4, -3, -2, -1, 0, 1, 2, 8, 40] {
            let day = sign * (LAST_DAY + near);
            conn.query(&format!(
                "CREATE OR REPLACE TABLE t AS SELECT 0 AS i, DATE '1970-01-01' + {day} AS d"
            ))
            .unwrap();
            for part in PARTS.iter().chain(REFUSED) {
                let typed = outcome(&mut conn, &format!("SELECT date_trunc('{part}', d) FROM t"));
                let by_row = outcome(&mut conn, &format!("SELECT date_trunc(['{part}'][1 + i], d) FROM t"));
                assert_eq!(typed, by_row, "date_trunc '{part}' of day {day}");
                errors += usize::from(typed.is_err());
            }
        }
    }
    assert!(errors > 0);
}

#[test]
fn a_day_out_of_range_fails_after_a_day_of_its_month_that_is_not() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    for (first, second) in [(LAST_DAY, LAST_DAY + 1), (-LAST_DAY, -LAST_DAY - 1)] {
        conn.query(&format!(
            "CREATE OR REPLACE TABLE t AS SELECT i, DATE '1970-01-01' + d AS d FROM (VALUES (0, {first}), (0, {second})) v(i, d)"
        ))
        .unwrap();
        for part in PARTS {
            let typed = outcome(&mut conn, &format!("SELECT max(date_trunc('{part}', d)) FROM t"));
            let by_row = outcome(
                &mut conn,
                &format!("SELECT max(date_trunc(['{part}'][1 + i], d)) FROM t"),
            );
            assert_eq!(typed, by_row, "date_trunc '{part}' of days {first} and {second}");
            let error = typed.expect_err("a day out of range");
            let expected = match *part {
                "hour" | "minute" | "second" | "epoch" | "milliseconds" | "microseconds" if second > 0 => {
                    format!("Date {second} not in timestamp range")
                }
                _ if second > 0 => "Date out of range".to_string(),
                _ => continue,
            };
            assert!(error.contains(&expected), "date_trunc '{part}': {error}");
        }
    }
}

#[test]
fn refused_parts_fail_only_on_rows_and_constants_stay() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    conn.query("CREATE TABLE t AS SELECT 0 AS i, DATE '2024-02-29' AS d UNION ALL SELECT 0, NULL")
        .unwrap();
    for part in REFUSED {
        let typed = outcome(&mut conn, &format!("SELECT max(date_trunc('{part}', d)) FROM t"));
        let by_row = outcome(
            &mut conn,
            &format!("SELECT max(date_trunc(['{part}'][1 + i], d)) FROM t"),
        );
        assert!(typed.is_err(), "date_trunc '{part}'");
        assert_eq!(typed, by_row, "date_trunc '{part}'");
        let sql = format!("SELECT count(date_trunc('{part}', d)) FROM t WHERE d IS NULL");
        assert_eq!(one(&mut conn, &sql), "0", "date_trunc '{part}' of NULL");
    }
    // a constant date over several rows, and a NULL one
    conn.query("SET disabled_optimizers = 'expression_rewriter'").unwrap();
    assert_eq!(
        one(
            &mut conn,
            "SELECT count(*) FROM range(5000) WHERE date_trunc('week', DATE '2024-02-29') = TIMESTAMP '2024-02-26'"
        ),
        "5000"
    );
    assert_eq!(
        one(
            &mut conn,
            "SELECT count(date_trunc('week', NULL::DATE)) FROM range(5000)"
        ),
        "0"
    );
}
