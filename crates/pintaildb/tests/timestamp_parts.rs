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
             5:-/-/- 6:-/-/- 7:-/-/- \
             8:-9223286400000/-9223286400000000/-9223286400000000000",
        ),
        (
            "TIMESTAMP_MS",
            "1:1/1000/1000000 2:-1/-1000/-1000000 3:0/0/0 4:1231037520000/1231037520000000/1231037520000000000 \
             5:-/-/- 6:-/-/- 7:-/-/- \
             8:-9223286399877/-9223286399877000/-9223286399877000000",
        ),
        (
            "TIMESTAMP_NS",
            "1:1/500/500000 2:-1/-500/-500000 3:0/-499/-499000 4:1231037520000/1231037520000000/1231037520000000000 \
             5:-/-/- 6:-/-/- 7:-/-/- \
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

/// The infinities of the timestamps in seconds, milliseconds and nanoseconds are infinities, not numbers of that unit:
/// they have no parts, no names and no differences, and stay as they are when truncated, formatted or moved.
#[test]
fn infinities_of_every_precision() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    conn.query("LOAD icu").unwrap();
    conn.query("SET TimeZone = 'UTC'").unwrap();
    for ty in [
        "TIMESTAMP",
        "TIMESTAMP_S",
        "TIMESTAMP_MS",
        "TIMESTAMP_NS",
        "TIMESTAMPTZ",
        "TIMESTAMPTZ_NS",
    ] {
        let finite = "2024-02-29 13:47:16";
        conn.query(&format!(
            "CREATE OR REPLACE TABLE t AS SELECT i, CAST(s AS {ty}) AS ts, \
             CAST('2024-01-01 00:00:00' AS {ty}) AS other FROM (VALUES (1, 'infinity'), (2, '-infinity'), \
             (3, NULL), (4, '{finite}')) v(i, s)"
        ))
        .unwrap();
        // what each expression over the timestamp `X` gives for the infinities, `None` for the infinity itself, and for
        // the finite one
        let mut checks: Vec<(String, Option<&str>, &str)> = Vec::new();
        for (part, finite) in [
            ("year", "2024"),
            ("month", "2"),
            ("quarter", "1"),
            ("dow", "4"),
            ("week", "9"),
            ("era", "1"),
            ("hour", "13"),
            ("minute", "47"),
            ("second", "16"),
            ("milliseconds", "16000"),
            ("microseconds", "16000000"),
            ("timezone", "0"),
        ] {
            checks.push((format!("date_part('{part}', X)"), Some("-"), finite));
            // a part name that is not constant
            checks.push((
                format!("date_part(['{part}'][1 + i % 1], X)::BIGINT"),
                Some("-"),
                finite,
            ));
        }
        checks.push((
            "date_part(['year', 'second'], X)".to_string(),
            Some("{'year': NULL, 'second': NULL}"),
            "{'year': 2024, 'second': 16}",
        ));
        for (part, finite) in [
            ("year", "2024-01-01 00:00:00"),
            ("month", "2024-02-01 00:00:00"),
            ("week", "2024-02-26 00:00:00"),
            ("day", "2024-02-29 00:00:00"),
            ("hour", "2024-02-29 13:00:00"),
            ("second", "2024-02-29 13:47:16"),
        ] {
            checks.push((format!("date_trunc('{part}', X)::TIMESTAMP"), None, finite));
            checks.push((format!("date_trunc(['{part}'][1 + i % 1], X)::TIMESTAMP"), None, finite));
        }
        checks.push(("strftime(X, '%Y %H')".to_string(), None, "2024 13"));
        checks.push(("strftime('%n', X)".to_string(), None, "000000000"));
        // not every function takes a TIMESTAMPTZ_NS
        if ty != "TIMESTAMPTZ_NS" {
            for (function, finite) in [
                ("hour(X)", "13"),
                ("minute(X)", "47"),
                ("second(X)", "16"),
                ("millisecond(X)", "16000"),
                ("microsecond(X)", "16000000"),
                ("nanosecond(X)", "16000000000"),
                ("epoch(X)::BIGINT", "1709214436"),
                ("epoch_ms(X)", "1709214436000"),
                ("epoch_us(X)", "1709214436000000"),
                ("dayname(X)", "Thursday"),
                ("monthname(X)", "February"),
                ("last_day(X)", "2024-02-29"),
                ("date_diff('day', X, other)", "-59"),
                ("date_diff('hour', other, X)", "1429"),
                ("date_sub('month', other, X)", "1"),
            ] {
                checks.push((function.to_string(), Some("-"), finite));
            }
            for (moved, finite) in [
                ("X + INTERVAL 1 DAY", "2024-03-01 13:47:16"),
                ("INTERVAL 1 HOUR + X", "2024-02-29 14:47:16"),
                ("X - INTERVAL 1 MONTH", "2024-01-29 13:47:16"),
            ] {
                checks.push((format!("({moved})::TIMESTAMP"), None, finite));
            }
        }
        checks.push(("epoch_ns(X)".to_string(), Some("-"), "1709214436000000000"));
        for (expression, infinite, of_finite) in checks {
            let text = |x: &str| format!("coalesce(({})::VARCHAR, '-')", expression.replace('X', x));
            let null = if expression.contains("['year', 'second']") {
                "-"
            } else {
                infinite.unwrap_or("-")
            };
            let expected = [
                infinite.unwrap_or("infinity"),
                infinite.unwrap_or("-infinity"),
                null,
                of_finite,
            ];
            let sql = format!("SELECT string_agg({}, '|' ORDER BY i) FROM t", text("ts"));
            assert_eq!(
                one(&mut conn, &sql),
                expected.join("|"),
                "{expression} of a {ty} column"
            );
            for (value, expected) in ["'infinity'", "'-infinity'", "NULL", &format!("'{finite}'")]
                .iter()
                .zip(expected)
            {
                let constant = expression
                    .replace("i % 1", "0")
                    .replace("other", &format!("CAST('2024-01-01' AS {ty})"));
                let sql = format!(
                    "SELECT coalesce(({})::VARCHAR, '-')",
                    constant.replace('X', &format!("CAST({value} AS {ty})"))
                );
                assert_eq!(one(&mut conn, &sql), expected, "{sql}");
            }
        }
    }
}

/// A filter on a part takes no infinity, whose rows have none, from a table with NULLs and ordinary values too.
#[test]
fn filters_on_parts_leave_out_infinities() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    for ty in ["TIMESTAMP", "TIMESTAMP_S", "TIMESTAMP_MS", "TIMESTAMP_NS"] {
        conn.query(&format!(
            "CREATE OR REPLACE TABLE t AS SELECT i, CAST(CASE i % 5 WHEN 0 THEN 'infinity' WHEN 1 THEN '-infinity' \
             WHEN 2 THEN NULL WHEN 3 THEN '2024-01-01 03:04:05' ELSE '2024-01-01 23:47:16' END AS {ty}) AS ts \
             FROM range(10000) r(i)"
        ))
        .unwrap();
        for (filter, expected) in [
            ("hour(ts) = 3", "2000"),
            ("hour(ts) = 23", "2000"),
            ("hour(ts) = 0", "0"),
            ("minute(ts) = 47", "2000"),
            ("date_part('year', ts) > 2024", "0"),
            ("date_part('year', ts) < 2024", "0"),
            ("hour(ts) IS NULL", "6000"),
            ("epoch_ms(ts) IS NOT NULL", "4000"),
            ("date_trunc('day', ts) = 'infinity'", "2000"),
            ("date_trunc('day', ts) = '-infinity'", "2000"),
        ] {
            let sql = format!("SELECT count(*) FROM t WHERE {filter}");
            assert_eq!(one(&mut conn, &sql), expected, "{ty}: {filter}");
        }
    }
}

/// The largest and the smallest finite value of each precision are no infinities, and what is out of the range of the
/// type a function works in fails.
#[test]
fn ends_of_the_range_of_every_precision() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    const PRECISION: &str = "Could not convert Timestamp to higher precision";
    const RANGE: &str = "Date and time not in timestamp range";
    const NANOS: &str = "Cannot add interval to timestamp_ns";
    // the hour by way of nanoseconds, the hour truncated to, the day's name, an hour later and an hour earlier
    for (ty, value, expected) in [
        (
            "TIMESTAMP_S",
            "294247-01-10 04:00:54",
            [
                Err(PRECISION),
                Ok("294247-01-10 04:00:00"),
                Ok("Sunday"),
                Err(RANGE),
                Ok("294247-01-10 03:00:54"),
            ],
        ),
        (
            "TIMESTAMP_S",
            "290309-12-21 (BC) 19:59:06",
            [
                Err(PRECISION),
                Err("Date out of range"),
                Ok("Sunday"),
                Ok("290309-12-21 (BC) 20:59:06"),
                Err(RANGE),
            ],
        ),
        (
            "TIMESTAMP_MS",
            "294247-01-10 04:00:54.775",
            [
                Err(PRECISION),
                Ok("294247-01-10 04:00:00"),
                Ok("Sunday"),
                Err(RANGE),
                Ok("294247-01-10 03:00:54.775"),
            ],
        ),
        (
            "TIMESTAMP_MS",
            "290309-12-22 (BC) 00:00:00",
            [
                Err(PRECISION),
                Ok("290309-12-22 (BC) 00:00:00"),
                Ok("Monday"),
                Ok("290309-12-22 (BC) 01:00:00"),
                Ok("290309-12-21 (BC) 23:00:00"),
            ],
        ),
        (
            "TIMESTAMP_NS",
            "2262-04-11 23:47:16.854775806",
            [
                Ok("23"),
                Ok("2262-04-11 23:00:00"),
                Ok("Friday"),
                Err(NANOS),
                Ok("2262-04-11 22:47:16.854775806"),
            ],
        ),
        (
            "TIMESTAMP_NS",
            "1677-09-21 00:12:43.145224194",
            [
                Ok("0"),
                Ok("1677-09-21 00:00:00"),
                Ok("Tuesday"),
                Ok("1677-09-21 01:12:43.145224194"),
                Err(NANOS),
            ],
        ),
    ] {
        for (expression, expected) in [
            "hour(x)",
            "date_trunc('hour', x)",
            "dayname(x)",
            "x + INTERVAL 1 HOUR",
            "x - INTERVAL 1 HOUR",
        ]
        .iter()
        .zip(expected)
        {
            for source in [
                format!("(SELECT CAST('{value}' AS {ty}) AS x)"),
                format!("(VALUES (CAST('{value}' AS {ty})), (NULL), ('infinity')) v(x) WHERE isfinite(x)"),
            ] {
                let sql = format!("SELECT CAST({expression} AS VARCHAR) FROM {source}");
                match expected {
                    Ok(expected) => assert_eq!(one(&mut conn, &sql), expected, "{sql}"),
                    Err(message) => {
                        let error = conn.query(&sql).err().unwrap_or_else(|| panic!("{sql} gave a result"));
                        assert!(error.to_string().contains(message), "{sql}: {error}");
                    }
                }
            }
        }
    }
}

/// `time_bucket` takes the other precisions as the TIMESTAMP they round to; the expected values are DuckDB 2.0.1's.
#[test]
fn buckets_of_every_precision() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    for ty in ["TIMESTAMP", "TIMESTAMP_S", "TIMESTAMP_MS", "TIMESTAMP_NS"] {
        conn.query(&format!(
            "CREATE OR REPLACE TABLE t AS SELECT i, CAST(x AS {ty}) AS x FROM (VALUES (1, '2024-02-29 13:00:01'),
             (2, NULL), (3, 'infinity'), (4, '-infinity'), (5, '1969-12-31 23:59:59')) v(i, x)"
        ))
        .unwrap();
        for (call, expected) in [
            (
                "time_bucket(INTERVAL 1 DAY, x)",
                [
                    "2024-02-29 00:00:00",
                    "NULL",
                    "infinity",
                    "-infinity",
                    "1969-12-31 00:00:00",
                ],
            ),
            (
                "time_bucket(INTERVAL 1 MONTH, x)",
                [
                    "2024-02-01 00:00:00",
                    "NULL",
                    "infinity",
                    "-infinity",
                    "1969-12-01 00:00:00",
                ],
            ),
            (
                "time_bucket(INTERVAL 1 DAY, x, INTERVAL 1 HOUR)",
                [
                    "2024-02-29 01:00:00",
                    "NULL",
                    "infinity",
                    "-infinity",
                    "1969-12-31 01:00:00",
                ],
            ),
            // as the origin, where an infinity has no buckets
            (
                "time_bucket(INTERVAL 1 DAY, TIMESTAMP '2024-02-29', x)",
                ["2024-02-28 13:00:01", "NULL", "NULL", "NULL", "2024-02-28 23:59:59"],
            ),
            (
                "time_bucket(INTERVAL 1 DAY, DATE '2024-02-29', x)",
                ["2024-02-28 13:00:01", "NULL", "NULL", "NULL", "2024-02-28 23:59:59"],
            ),
        ] {
            for (i, expected) in (1..).zip(expected) {
                let column = format!("SELECT coalesce(CAST({call} AS VARCHAR), 'NULL') FROM t WHERE i = {i}");
                assert_eq!(one(&mut conn, &column), expected, "{ty}: {column}");
                let value = one(
                    &mut conn,
                    &format!("SELECT coalesce(CAST(x AS VARCHAR), 'NULL') FROM t WHERE i = {i}"),
                );
                let constant = match value.as_str() {
                    "NULL" => format!("CAST(NULL AS {ty})"),
                    text => format!("CAST('{text}' AS {ty})"),
                };
                let sql = format!(
                    "SELECT coalesce(CAST({} AS VARCHAR), 'NULL')",
                    call.replace('x', &constant)
                );
                assert_eq!(one(&mut conn, &sql), expected, "{sql}");
            }
            let sql = format!("SELECT DISTINCT typeof({call}) FROM t");
            assert_eq!(one(&mut conn, &sql), "TIMESTAMP", "{ty}: {sql}");
        }
    }
    // a text is a time zone, which needs ICU, and not an origin
    let zoned = "SELECT concat_ws('|', typeof(b), b) FROM
        (SELECT time_bucket(INTERVAL 1 DAY, CAST('2024-02-29 13:00:01' AS TIMESTAMP_S), 'Asia/Tokyo') AS b)";
    let error = conn
        .query(zoned)
        .err()
        .unwrap_or_else(|| panic!("{zoned} gave a result"))
        .to_string();
    assert!(error.contains("Could not choose a best candidate function"), "{error}");
    conn.query("LOAD icu").unwrap();
    conn.query("SET TimeZone = 'UTC'").unwrap();
    assert_eq!(one(&mut conn, zoned), "TIMESTAMP WITH TIME ZONE|2024-02-28 15:00:00+00");
    // half a microsecond rounds up
    for (nanos, expected) in [("9999994", "2024-02-29 00:00:00"), ("9999995", "2024-03-01 00:00:00")] {
        let sql = format!(
            "SELECT CAST(time_bucket(INTERVAL 1 DAY, CAST('2024-02-29 23:59:59.{nanos}' AS TIMESTAMP_NS)) AS VARCHAR)"
        );
        assert_eq!(one(&mut conn, &sql), expected, "{sql}");
    }
}

/// `time_bucket` of a mix of types is of the type that both cast to, and a text is a time zone or refused; the expected
/// results are DuckDB 2.0.1's, which always has ICU.
#[test]
fn buckets_of_mixed_types() {
    const DAY: &str = "DATE '2024-02-29'";
    const TS: &str = "TIMESTAMP '2024-01-01 05:00:00'";
    const NS: &str = "TIMESTAMP_NS '2024-01-01 05:00:00'";
    const TZ: &str = "TIMESTAMPTZ '2024-01-01 05:00:00+00'";
    const AMBIGUOUS: &str = "Could not choose a best candidate function";
    const NONE: &str = "No function matches";
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    // the calls with constants and with columns
    let check = |conn: &mut Connection, value: &str, third: &str, constant: &str, column: &str| {
        let calls = [
            (
                format!("SELECT time_bucket(INTERVAL 1 DAY, {value}, {third}) AS b"),
                constant,
            ),
            (
                format!(
                    "SELECT time_bucket(INTERVAL 1 DAY, x, y) AS b FROM (SELECT {value} AS x, {third} AS y FROM range(1))"
                ),
                column,
            ),
        ];
        for (call, expected) in calls {
            let sql = format!("SELECT concat_ws('|', typeof(b), b) FROM ({call})");
            if expected == AMBIGUOUS || expected == NONE {
                let error = conn
                    .query(&sql)
                    .err()
                    .unwrap_or_else(|| panic!("{sql} runs"))
                    .to_string();
                assert!(error.contains(expected), "{sql}: {error}");
            } else {
                assert_eq!(one(conn, &sql), expected, "{sql}");
            }
        }
    };
    for icu in [false, true] {
        if icu {
            conn.query("LOAD icu").unwrap();
            conn.query("SET TimeZone = 'UTC'").unwrap();
        }
        for (value, origin, expected) in [
            (DAY, DAY, "DATE|2024-02-29"),
            (DAY, TS, "TIMESTAMP|2024-02-28 05:00:00"),
            (DAY, NS, "TIMESTAMP|2024-02-28 05:00:00"),
            (DAY, TZ, "TIMESTAMP WITH TIME ZONE|2024-02-28 05:00:00+00"),
            (DAY, "INTERVAL 1 HOUR", "DATE|2024-02-28"),
            (TS, DAY, "TIMESTAMP|2024-01-01 00:00:00"),
            (TS, TS, "TIMESTAMP|2024-01-01 05:00:00"),
            (TS, TZ, "TIMESTAMP WITH TIME ZONE|2024-01-01 05:00:00+00"),
            (TZ, DAY, "TIMESTAMP WITH TIME ZONE|2024-01-01 00:00:00+00"),
            (TZ, TS, "TIMESTAMP WITH TIME ZONE|2024-01-01 05:00:00+00"),
            (TZ, TZ, "TIMESTAMP WITH TIME ZONE|2024-01-01 05:00:00+00"),
            (TZ, NS, NONE),
            (NS, TZ, NONE),
        ] {
            check(&mut conn, value, origin, expected, expected);
        }
        // a column of texts is one of time zones, which need ICU
        let zoned = |bucket| if icu { bucket } else { NONE };
        let day = zoned("TIMESTAMP WITH TIME ZONE|2024-02-29 00:00:00+00");
        let first = zoned("TIMESTAMP WITH TIME ZONE|2024-01-01 00:00:00+00");
        check(&mut conn, DAY, "'UTC'", AMBIGUOUS, day);
        check(&mut conn, TS, "'UTC'", AMBIGUOUS, first);
        check(&mut conn, NS, "'UTC'", AMBIGUOUS, NONE);
        check(&mut conn, TZ, "'UTC'", if icu { first } else { AMBIGUOUS }, first);
    }
    // a DATE is midnight in the session's zone
    conn.query("SET TimeZone = 'Asia/Tokyo'").unwrap();
    let expected = "TIMESTAMP WITH TIME ZONE|2024-02-28 14:00:00+09";
    check(&mut conn, DAY, TZ, expected, expected);
    // infinities, a text as the width, and a NULL
    for (call, expected) in [
        ("DATE 'infinity', TIMESTAMP '2024-01-01'", "TIMESTAMP|infinity"),
        ("DATE '2024-02-29', TIMESTAMP 'infinity'", "TIMESTAMP"),
        ("DATE 'infinity', TIMESTAMP 'infinity'", "TIMESTAMP"),
        ("TIMESTAMP '2024-02-29', NULL", "TIMESTAMP"),
        ("NULL, DATE '2024-02-29'", "DATE"),
    ] {
        let sql = format!("SELECT concat_ws('|', typeof(b), b) FROM (SELECT time_bucket('1 day', {call}) AS b)");
        assert_eq!(one(&mut conn, &sql), expected, "{sql}");
    }
}

/// `range` and `generate_series` take the other precisions as TIMESTAMPs; the expected values are DuckDB 2.0.1's.
#[test]
fn series_of_every_precision() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    for ty in ["TIMESTAMP", "TIMESTAMP_S", "TIMESTAMP_MS", "TIMESTAMP_NS"] {
        conn.query(&format!(
            "CREATE OR REPLACE TABLE t AS SELECT i, CAST(x AS {ty}) AS x FROM (VALUES (1, '2024-02-29 13:00:01'),
             (2, NULL), (3, 'infinity'), (4, '-infinity')) v(i, x)"
        ))
        .unwrap();
        for (x, source) in [
            ("x", " FROM t WHERE i = 1".to_string()),
            (&*format!("CAST('2024-02-29 13:00:01' AS {ty})"), String::new()),
        ] {
            for (call, expected) in [
                (
                    format!("generate_series({x}, {x}, INTERVAL 1 DAY)"),
                    "[2024-02-29 13:00:01]",
                ),
                (format!("range({x}, {x}, INTERVAL 1 DAY)"), "[]"),
                (
                    format!("generate_series({x}, DATE '2024-03-02', INTERVAL 1 DAY)"),
                    "[2024-02-29 13:00:01, 2024-03-01 13:00:01]",
                ),
                (
                    format!("generate_series({x}, TIMESTAMP '2024-02-28 13:00:01', INTERVAL (-1) DAY)"),
                    "[2024-02-29 13:00:01, 2024-02-28 13:00:01]",
                ),
            ] {
                let text = one(&mut conn, &format!("SELECT CAST({call} AS VARCHAR){source}"));
                assert_eq!(text.replace('\'', ""), expected, "{ty}: {call}");
                let sql = format!("SELECT typeof({call}){source}");
                assert_eq!(one(&mut conn, &sql), "TIMESTAMP[]", "{ty}: {sql}");
            }
        }
        let null = "SELECT generate_series(x, x, INTERVAL 1 DAY) IS NULL FROM t WHERE i = 2";
        assert_eq!(one(&mut conn, null), "true", "{ty}");
        for sql in [
            "SELECT generate_series(x, x, INTERVAL 1 DAY) FROM t WHERE i = 3".to_string(),
            "SELECT range(x, x, INTERVAL 1 DAY) FROM t WHERE i = 4".to_string(),
            format!("SELECT generate_series(CAST('infinity' AS {ty}), CAST('infinity' AS {ty}), INTERVAL 1 DAY)"),
        ] {
            let error = conn
                .query(&sql)
                .err()
                .unwrap_or_else(|| panic!("{ty}: {sql} gave a result"));
            let expected = "Interval infinite bounds not supported";
            assert!(error.to_string().contains(expected), "{ty}: {sql}: {error}");
        }
        let table = format!(
            "SELECT string_agg(CAST(g AS VARCHAR), ', ' ORDER BY g) FROM generate_series(CAST('2024-02-29' AS {ty}),
             CAST('2024-03-01' AS {ty}), INTERVAL 1 DAY) r(g)"
        );
        assert_eq!(
            one(&mut conn, &table),
            "2024-02-29 00:00:00, 2024-03-01 00:00:00",
            "{ty}"
        );
    }
}

/// `date_trunc` of a TIMESTAMP_NS truncates the microseconds it rounds to, so it can be later than its input; the
/// expected values are DuckDB 2.0.1's.
#[test]
fn truncating_nanoseconds_rounds_them_first() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    let values = [
        (
            "2024-02-29 23:59:59.9999994",
            "2024-02-29 00:00:00",
            "2024-02-29 23:00:00",
        ),
        (
            "2024-02-29 23:59:59.9999995",
            "2024-03-01 00:00:00",
            "2024-03-01 00:00:00",
        ),
        (
            "1969-12-31 23:59:59.9999994",
            "1969-12-31 00:00:00",
            "1969-12-31 23:00:00",
        ),
        (
            "1969-12-31 23:59:59.9999996",
            "1970-01-01 00:00:00",
            "1970-01-01 00:00:00",
        ),
        (
            "1960-02-28 22:59:59.9999996",
            "1960-02-28 00:00:00",
            "1960-02-28 23:00:00",
        ),
        ("infinity", "infinity", "infinity"),
        ("-infinity", "-infinity", "-infinity"),
    ];
    conn.query("CREATE TABLE t (day_part VARCHAR, hour_part VARCHAR, x TIMESTAMP_NS)")
        .unwrap();
    for (value, day, hour) in values {
        conn.query(&format!("INSERT INTO t VALUES ('day', 'hour', '{value}')"))
            .unwrap();
        for name in ["date_trunc", "datetrunc"] {
            let sql = format!(
                "SELECT concat_ws('|', {name}('day', x), {name}('hour', x)) FROM (SELECT '{value}'::TIMESTAMP_NS AS x)"
            );
            assert_eq!(one(&mut conn, &sql), format!("{day}|{hour}"), "{sql}");
            // a column, with a part name that is constant and one that is not
            let sql = format!(
                "SELECT concat_ws('|', {name}('day', x), {name}('hour', x), {name}(day_part, x), {name}(hour_part, x))
                 FROM t WHERE x = '{value}'::TIMESTAMP_NS"
            );
            assert_eq!(one(&mut conn, &sql), format!("{day}|{hour}|{day}|{hour}"), "{sql}");
        }
        // a filter keeps the rows whose result it names
        for comparison in ["=", ">=", "<="] {
            let filter = format!("date_trunc('day', x) {comparison} '{day}'::TIMESTAMP");
            let sql = format!("SELECT count(*) FROM t WHERE {filter} AND x = '{value}'::TIMESTAMP_NS");
            assert_eq!(one(&mut conn, &sql), "1", "{sql}");
        }
        for comparison in ["<>", ">", "<"] {
            let filter = format!("date_trunc('day', x) {comparison} '{day}'::TIMESTAMP");
            let sql = format!("SELECT count(*) FROM t WHERE {filter} AND x = '{value}'::TIMESTAMP_NS");
            assert_eq!(one(&mut conn, &sql), "0", "{sql}");
        }
    }
    conn.query("INSERT INTO t VALUES ('day', 'hour', NULL)").unwrap();
    for part in ["'day'", "day_part"] {
        let sql = format!("SELECT date_trunc({part}, x) IS NULL FROM t WHERE x IS NULL");
        assert_eq!(one(&mut conn, &sql), "true", "{sql}");
    }
    assert_eq!(
        one(&mut conn, "SELECT date_trunc('day', NULL::TIMESTAMP_NS) IS NULL"),
        "true"
    );
    // date_part does not round
    let sql = "SELECT date_part('day', '2024-02-29 23:59:59.9999996'::TIMESTAMP_NS)";
    assert_eq!(one(&mut conn, sql), "29");
    // many row groups, so that filters go by their smallest and largest values
    conn.query(
        "CREATE TABLE many AS SELECT make_timestamp_ns(1709251199999999600 + (i // 100000) * 86400000000000) AS x
         FROM range(400000) r(i)",
    )
    .unwrap();
    for (filter, expected) in [
        ("date_trunc('day', x) = '2024-03-01'", "100000"),
        ("date_trunc('day', x) = '2024-02-29'", "0"),
        ("date_trunc('day', x) >= '2024-03-04'", "100000"),
        ("date_trunc('day', x) < '2024-03-02'", "100000"),
    ] {
        let sql = format!("SELECT count(*) FROM many WHERE {filter}");
        assert_eq!(one(&mut conn, &sql), expected, "{sql}");
    }
}
