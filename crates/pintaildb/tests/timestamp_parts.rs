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

/// `epoch_ms`, `epoch_us` and `epoch_ns` of every type that has them, on a column and on each row as a constant.
#[test]
fn epochs_of_dates_and_timestamps() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    conn.query(
        "CREATE TABLE e AS SELECT * FROM (VALUES (1, TIMESTAMP '1970-01-01 00:00:00.0005'),
         (2, TIMESTAMP '1969-12-31 23:59:59.9995'), (3, TIMESTAMP '1969-12-31 23:59:59.999501'),
         (4, TIMESTAMP '2009-01-04 02:52:00'), (5, TIMESTAMP 'infinity'), (6, TIMESTAMP '-infinity'), (7, NULL),
         (8, TIMESTAMP '1677-09-22 00:00:00.123456')) v(i, ts)",
    )
    .unwrap();
    let micros = "1:1/500/500000 2:-1/-500/-500000 3:0/-499/-499000 \
                  4:1231037520000/1231037520000000/1231037520000000000 5:-/-/- 6:-/-/- 7:-/-/- \
                  8:-9223286399877/-9223286399876544/-9223286399876544000";
    for (ty, expected) in [
        ("TIMESTAMP", micros),
        ("TIMESTAMPTZ", micros),
        (
            "TIMESTAMP_S",
            "1:0/0/0 2:0/0/0 3:0/0/0 4:1231037520000/1231037520000000/1231037520000000000 \
             5:9223372036855/9223372036854775/- 6:-9223372036855/-9223372036854776/- 7:-/-/- \
             8:-9223286400000/-9223286400000000/-9223286400000000000",
        ),
        (
            "TIMESTAMP_MS",
            "1:1/1000/1000000 2:-1/-1000/-1000000 3:0/0/0 4:1231037520000/1231037520000000/1231037520000000000 \
             5:9223372036855/9223372036854775/- 6:-9223372036855/-9223372036854776/- 7:-/-/- \
             8:-9223286399877/-9223286399877000/-9223286399877000000",
        ),
        (
            "TIMESTAMP_NS",
            "1:1/500/500000 2:-1/-500/-500000 3:0/-499/-499000 4:1231037520000/1231037520000000/1231037520000000000 \
             5:9223372036855/9223372036854775/- 6:-9223372036855/-9223372036854776/- 7:-/-/- \
             8:-9223286399877/-9223286399876544/-9223286399876544000",
        ),
        (
            "DATE",
            "1:0/0/0 2:-86400000/-86400000000/-86400000000000 3:-86400000/-86400000000/-86400000000000 \
             4:1231027200000/1231027200000000/1231027200000000000 5:-/-/- 6:-/-/- 7:-/-/- \
             8:-9223286400000/-9223286400000000/-9223286400000000000",
        ),
    ] {
        let shown = "i || ':' || coalesce(epoch_ms(v)::VARCHAR, '-') || '/' || coalesce(epoch_us(v)::VARCHAR, '-') \
                     || '/' || coalesce(epoch_ns(v)::VARCHAR, '-')";
        let sql = format!("SELECT string_agg({shown}, ' ' ORDER BY i) FROM (SELECT i, ts::{ty} AS v FROM e)");
        assert_eq!(one(&mut conn, &sql), expected, "{ty}");
        // one row at a time: the values are constants
        for (i, row) in (1..).zip(expected.split(' ')) {
            let value = one(
                &mut conn,
                &format!("SELECT coalesce(ts::VARCHAR, '') FROM e WHERE i = {i}"),
            );
            let value = if value.is_empty() {
                "NULL".to_string()
            } else {
                format!("'{value}'")
            };
            let sql = format!("SELECT {shown} FROM (SELECT {i} AS i, {value}::TIMESTAMP::{ty} AS v)");
            assert_eq!(one(&mut conn, &sql), row, "{ty} {value}");
        }
    }
    for (sql, message) in [
        (
            "SELECT epoch_ns(v) FROM (VALUES (TIMESTAMP '2400-01-01')) t(v)",
            "Could not convert Timestamp(US) to Timestamp(NS)",
        ),
        (
            "SELECT epoch_ns(v) FROM (VALUES (DATE '2400-01-01')) t(v)",
            "Could not convert DATE (2400-01-01) to nanoseconds",
        ),
        (
            "SELECT epoch_us(v) FROM (VALUES (DATE '300000-01-01')) t(v)",
            "Could not convert DATE (300000-01-01) to microseconds",
        ),
    ] {
        let error = conn.query(sql).err().unwrap_or_else(|| panic!("{sql} gave a result"));
        assert!(error.to_string().contains(message), "{sql}: {error}");
    }
}

/// Texts of the form most files have are read by their positions; they give the timestamps they were written from, and
/// the others fail with the text in the error.
#[test]
fn texts_cast_to_the_timestamps_they_were_written_from() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    rows(&mut conn);
    conn.query(
        "CREATE TABLE texts AS SELECT ts, ts::VARCHAR AS plain, date_trunc('second', ts)::VARCHAR AS whole FROM t",
    )
    .unwrap();
    for ty in ["TIMESTAMP", "TIMESTAMP_S", "TIMESTAMP_MS"] {
        let sql = format!(
            "SELECT count(*) FILTER (WHERE whole::{ty} IS DISTINCT FROM date_trunc('second', ts)::{ty}) || ' ' || \
             count(*) FILTER (WHERE plain::{ty} IS DISTINCT FROM ts::{ty}) FROM texts"
        );
        assert_eq!(one(&mut conn, &sql), "0 0", "{ty}");
    }
    let sql = "SELECT string_agg(coalesce(try_cast(s AS TIMESTAMP)::VARCHAR, '-'), ',' ORDER BY i) FROM (VALUES \
               (1, '2009-02-28T23:59:59'), (2, '2009-02-29 00:00:00'), (3, '2009-01-04 24:00:00'), \
               (4, '2009-01-04 02:60:00'), (5, '2009/01/04 02:52:00'), (6, '2009-1-4 02:52:00.50'), (7, NULL)) v(i, s)";
    assert_eq!(
        one(&mut conn, sql),
        "2009-02-28 23:59:59,-,2009-01-05 00:00:00,-,2009-01-04 02:52:00,2009-01-04 02:52:00.5,-"
    );
    let error = conn
        .query("SELECT CAST(s AS TIMESTAMP) FROM (VALUES ('2009-02-29 00:00:00')) v(s)")
        .expect_err("no such day");
    assert!(error.to_string().contains("\"2009-02-29 00:00:00\""), "{error}");
}

/// The time of day at the ends of the range, of filtered rows and of the other timestamp types: again what one row at a
/// time gives.
#[test]
fn times_of_day_at_the_ends_of_the_range_filtered_and_of_other_types() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    conn.query("LOAD icu").unwrap();
    conn.query("SET TimeZone = 'Asia/Kolkata'").unwrap();
    conn.query(
        "CREATE TABLE t AS
         SELECT i, make_timestamp(-9223372022400000000 + i * 1800000001) AS ts FROM range(1000) r(i)
         UNION ALL SELECT i, make_timestamp(9223372036854775806 - i * 1800000001) FROM range(1000) r(i)
         UNION ALL SELECT i, make_timestamp(i * 900000001) FROM range(-3000, 3000) r(i)
         UNION ALL SELECT i, CASE i % 3 WHEN 0 THEN 'infinity'::TIMESTAMP WHEN 1 THEN '-infinity'::TIMESTAMP END
         FROM range(300) r(i)",
    )
    .unwrap();
    for ty in [
        "TIMESTAMP",
        "TIMESTAMP_S",
        "TIMESTAMP_MS",
        "TIMESTAMP_NS",
        "TIMESTAMPTZ",
    ] {
        // only microseconds are taken as they are at the ends of the range: `hour` takes the other types by way of
        // nanoseconds, which reach about 292 years from 1970, and a time zone needs room
        let of_type = if ty == "TIMESTAMP" {
            "true"
        } else {
            "ts BETWEEN '1900-01-01' AND '2100-01-01'"
        };
        conn.query(&format!(
            "CREATE OR REPLACE TABLE x AS SELECT i, CAST(ts AS {ty}) AS ts FROM t WHERE ({of_type}) OR ts IS NULL"
        ))
        .unwrap();
        for part in ["hour", "minute", "second", "milliseconds", "microseconds"] {
            // all rows, and every third one by a filter
            for filter in ["true", "i % 3 = 1"] {
                let sql = format!(
                    "SELECT count(*) FILTER (WHERE CAST(date_part('{part}', ts) AS DOUBLE) IS DISTINCT FROM \
                     date_part(['{part}'][1 + i % 1], ts)) FROM x WHERE {filter}"
                );
                assert_eq!(one(&mut conn, &sql), "0", "'{part}' of {ty} where {filter}");
            }
        }
        // whole seconds are on the quarters of an hour
        let sql =
            "SELECT min(hour(ts)) || ' ' || max(hour(ts)) || ' ' || min(minute(ts)) || ' ' || max(minute(ts)) FROM x";
        let expected = if ty == "TIMESTAMP_S" { "0 23 0 45" } else { "0 23 0 59" };
        assert_eq!(one(&mut conn, sql), expected, "{ty}");
    }
    let sql = "SELECT count(hour(ts)) FROM t WHERE NOT isfinite(ts) OR ts IS NULL";
    assert_eq!(one(&mut conn, sql), "0");
}
