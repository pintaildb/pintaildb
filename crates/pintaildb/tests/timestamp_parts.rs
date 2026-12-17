//! The parts and truncations of TIMESTAMP columns: the typed path a constant part name takes gives what the path of
//! one row at a time gives, which a part name that is not constant still takes.

use pintaildb::{Connection, Database};

fn one(conn: &mut Connection, sql: &str) -> String {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

const PARTS: &[&str] = &[
    "year",
    "month",
    "day",
    "decade",
    "century",
    "millennium",
    "quarter",
    "dow",
    "isodow",
    "doy",
    "week",
    "isoyear",
    "yearweek",
    "era",
    "hour",
    "minute",
    "second",
    "milliseconds",
    "microseconds",
    "epoch",
    "julian",
];

const TRUNCATIONS: &[&str] = &[
    "millennium",
    "century",
    "decade",
    "year",
    "quarter",
    "month",
    "week",
    "isoyear",
    "day",
    "hour",
    "minute",
    "second",
    "milliseconds",
    "microseconds",
];

fn rows(conn: &mut Connection) {
    // about 3 years apart over 6000 years (before the common era too), an hour and a bit apart around 1970, the
    // infinities and NULL
    conn.query(
        "CREATE OR REPLACE TABLE t AS
         SELECT i, make_timestamp(i * 98765432101234) AS ts FROM range(-1000, 1000) r(i)
         UNION ALL SELECT i, make_timestamp(i * 3600000123) FROM range(-5000, 5000) r(i)
         UNION ALL SELECT 0, 'infinity'::TIMESTAMP UNION ALL SELECT 0, '-infinity'::TIMESTAMP
         UNION ALL SELECT 0, NULL",
    )
    .unwrap();
}

#[test]
fn parts_of_timestamps_are_those_of_each_row() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    rows(&mut conn);
    for threads in [1, 4] {
        conn.query(&format!("SET threads = {threads}")).unwrap();
        for part in PARTS {
            // `['x'][1 + i % 1]` is 'x', but not a constant
            let sql = format!(
                "SELECT count(*) FILTER (WHERE CAST(date_part('{part}', ts) AS DOUBLE) IS DISTINCT FROM \
                 date_part(['{part}'][1 + i % 1], ts)) FROM t"
            );
            assert_eq!(one(&mut conn, &sql), "0", "date_part '{part}'");
            let sql =
                format!("SELECT count(*) FILTER (WHERE date_part('{part}', ts) IS NOT NULL) FROM t WHERE isfinite(ts)");
            assert_eq!(one(&mut conn, &sql), "12000", "date_part '{part}' of finite rows");
        }
        for function in [
            "year",
            "month",
            "day",
            "hour",
            "minute",
            "second",
            "dayofweek",
            "isodow",
            "dayofyear",
            "week",
            "yearweek",
            "quarter",
            "epoch",
            "millisecond",
            "microsecond",
        ] {
            let part = match function {
                "dayofweek" => "dow",
                "dayofyear" => "doy",
                "millisecond" => "milliseconds",
                "microsecond" => "microseconds",
                other => other,
            };
            let sql = format!(
                "SELECT count(*) FILTER (WHERE CAST({function}(ts) AS DOUBLE) IS DISTINCT FROM \
                 date_part(['{part}'][1 + i % 1], ts)) FROM t"
            );
            assert_eq!(one(&mut conn, &sql), "0", "{function}");
        }
        for part in TRUNCATIONS {
            let sql = format!(
                "SELECT count(*) FILTER (WHERE date_trunc('{part}', ts) IS DISTINCT FROM \
                 date_trunc(['{part}'][1 + i % 1], ts)), count(date_trunc('{part}', ts)) FROM t"
            );
            assert_eq!(one(&mut conn, &sql), "0", "date_trunc '{part}'");
        }
        // the infinities stay as they are, NULL stays NULL
        assert_eq!(
            one(
                &mut conn,
                "SELECT string_agg(CAST(date_trunc('month', ts) AS VARCHAR), ',' ORDER BY ts) FROM t \
                 WHERE NOT isfinite(ts) OR ts IS NULL"
            ),
            "-infinity,infinity"
        );
    }
}

#[test]
fn a_part_name_that_is_no_part_fails_only_on_rows() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    rows(&mut conn);
    let p = "(SELECT 'nopart')";
    assert!(conn.query(&format!("SELECT date_part({p}, ts) FROM t")).is_err());
    assert!(conn.query(&format!("SELECT date_trunc({p}, ts) FROM t")).is_err());
    assert_eq!(
        one(
            &mut conn,
            &format!("SELECT count(date_part({p}, ts)) FROM t WHERE ts IS NULL")
        ),
        "0"
    );
}

#[test]
fn differences_of_timestamps_are_those_of_each_row() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    rows(&mut conn);
    // each row against the next ones, both ways round
    conn.query(
        "CREATE TABLE pairs AS SELECT a.i, a.ts AS a, b.ts AS b FROM t a, t b \
         WHERE a.i BETWEEN b.i - 2 AND b.i + 2 AND (a.i % 37 = 0 OR abs(a.i) < 40)",
    )
    .unwrap();
    for threads in [1, 4] {
        conn.query(&format!("SET threads = {threads}")).unwrap();
        for part in TRUNCATIONS
            .iter()
            .chain(&["dow", "isodow", "doy", "yearweek", "era", "epoch", "julian"])
        {
            let sql = format!(
                "SELECT count(*) FILTER (WHERE date_diff('{part}', a, b) IS DISTINCT FROM \
                 date_diff(['{part}'][1 + i % 1], a, b)), count(date_diff('{part}', a, b)) FROM pairs"
            );
            let counts = one(&mut conn, &sql);
            assert_eq!(counts, "0", "date_diff '{part}'");
        }
        // NULL and the infinities give NULL
        assert_eq!(
            one(
                &mut conn,
                "SELECT count(date_diff('second', a, b)) FROM pairs WHERE NOT isfinite(a) OR b IS NULL"
            ),
            "0"
        );
        // the difference is the microseconds between them, as days and the time of day
        assert_eq!(
            one(
                &mut conn,
                "SELECT count(*) FILTER (WHERE a - b IS DISTINCT FROM to_microseconds(epoch_us(a) - epoch_us(b)) \
                 OR a - b IS DISTINCT FROM CAST(a AS TIMESTAMPTZ) - CAST(b AS TIMESTAMPTZ)) FROM pairs \
                 WHERE isfinite(a) AND isfinite(b)"
            ),
            "0"
        );
        assert_eq!(
            one(
                &mut conn,
                "SELECT string_agg(CAST(b - a AS VARCHAR), ',' ORDER BY b) FROM (VALUES \
                 (TIMESTAMP '2020-01-01 00:00:00', TIMESTAMP '2020-03-02 01:02:03.5'), \
                 (TIMESTAMP '2020-01-01 00:00:00', TIMESTAMP '2019-12-31 23:00:00'), \
                 (TIMESTAMP '2020-01-01 00:00:00', NULL)) v(a, b)"
            ),
            "-01:00:00,61 days 01:02:03.5"
        );
    }
    let infinite = conn.query("SELECT a - b FROM pairs WHERE NOT isfinite(a) AND b IS NOT NULL");
    assert!(
        infinite.is_err_and(|e| e.to_string().contains("Cannot subtract infinite timestamps")),
        "an infinite timestamp in a difference"
    );
}

#[test]
fn parts_across_month_and_year_ends_in_any_order() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    // minutes around the ends of months and years (one a leap year, one before the common era), rising, falling and
    // shuffled, so that a row's month or year differs from the row's before it
    conn.query(
        "CREATE TABLE t AS SELECT row_number() OVER () AS i, ts FROM (
           SELECT e + INTERVAL (m) MINUTE AS ts FROM (VALUES
             (TIMESTAMP '2024-02-29 23:00:00'), (TIMESTAMP '2023-12-31 23:00:00'), (TIMESTAMP '2025-06-30 23:30:00'),
             (TIMESTAMP '0001-12-31 23:00:00'), (TIMESTAMP '1999-12-31 23:59:00')) v(e), range(-200, 200) r(m)
           ORDER BY ts)
         UNION ALL SELECT 100000 + row_number() OVER (), ts FROM (
           SELECT TIMESTAMP '2024-12-31 22:00:00' + INTERVAL (m) MINUTE AS ts FROM range(300) r(m) ORDER BY ts DESC)
         UNION ALL SELECT 200000 + row_number() OVER (), ts FROM (
           SELECT TIMESTAMP '2024-03-31 23:00:00' + INTERVAL (m * 7) MINUTE AS ts FROM range(300) r(m)
           ORDER BY hash(m))",
    )
    .unwrap();
    for part in PARTS {
        let sql = format!(
            "SELECT count(*) FILTER (WHERE CAST(date_part('{part}', ts) AS DOUBLE) IS DISTINCT FROM \
             date_part(['{part}'][1 + i % 1], ts)) FROM t"
        );
        assert_eq!(one(&mut conn, &sql), "0", "date_part '{part}'");
    }
    for part in TRUNCATIONS {
        let sql = format!(
            "SELECT count(*) FILTER (WHERE date_trunc('{part}', ts) IS DISTINCT FROM \
             date_trunc(['{part}'][1 + i % 1], ts)) FROM t"
        );
        assert_eq!(one(&mut conn, &sql), "0", "date_trunc '{part}'");
    }
    assert_eq!(
        one(
            &mut conn,
            "SELECT string_agg(DISTINCT year(ts)::VARCHAR || '-' || month(ts)::VARCHAR, ',' ORDER BY \
             year(ts)::VARCHAR || '-' || month(ts)::VARCHAR) FROM t WHERE i > 100000 AND i < 200000"
        ),
        "2024-12,2025-1"
    );
}
