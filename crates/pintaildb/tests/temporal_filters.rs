//! Filters on casts and `date_trunc` of dates and timestamps: what the optimizer makes of them, for the statistics of
//! row groups too, keeps the same rows as the filter as written.

mod common;

use pintaildb::{Connection, Database};

fn connect() -> Connection {
    Database::open_in_memory().unwrap().connect().unwrap()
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
fn casts_that_read_the_time_zone_keep_the_rows_of_the_day_the_clocks_change() {
    let mut conn = connect();
    run(&mut conn, "LOAD icu");
    run(&mut conn, "SET TimeZone = 'America/New_York'");
    // each value fills at least a row group
    run(
        &mut conn,
        "CREATE TABLE z AS SELECT * FROM (
           SELECT TIMESTAMPTZ '2021-11-01 12:00:00-04' AS col FROM range(200000)
           UNION ALL SELECT TIMESTAMPTZ '2021-11-07 23:30:00-05' FROM range(200000)
           UNION ALL SELECT TIMESTAMPTZ '2021-11-07 01:30:00-04' FROM range(200000)
           UNION ALL SELECT TIMESTAMPTZ '2021-11-07 01:30:00-05' FROM range(200000)) ORDER BY col",
    );
    run(
        &mut conn,
        "CREATE TABLE ns AS SELECT col::TIMESTAMPTZ_NS AS col FROM z ORDER BY col",
    );
    for (table, filter, count) in [
        ("z", "col::DATE = DATE '2021-11-07'", "600000"),
        ("ns", "col::DATE = DATE '2021-11-07'", "600000"),
        ("z", "col::TIMESTAMP_S = TIMESTAMP_S '2021-11-07 01:30:00'", "400000"),
        ("ns", "col::TIMESTAMP = TIMESTAMP '2021-11-07 01:30:00'", "400000"),
    ] {
        let sql = format!("SELECT count(*) FROM {table} WHERE {filter}");
        assert_eq!(one(&mut conn, &sql), count, "{sql}");
    }
    // a day that Apia skipped
    run(&mut conn, "SET TimeZone = 'Pacific/Apia'");
    run(
        &mut conn,
        "CREATE TABLE apia AS SELECT * FROM (
           SELECT TIMESTAMP '2011-01-01 00:00:00' AS col FROM range(200000)
           UNION ALL SELECT TIMESTAMP '2011-12-30 12:00:00' FROM range(200000)) ORDER BY col",
    );
    let sql = "SELECT count(*) FROM apia WHERE col::TIMESTAMPTZ = TIMESTAMPTZ '2011-12-31 12:00:00+14'";
    assert_eq!(one(&mut conn, sql), "200000");
}

#[test]
fn filters_on_date_trunc_keep_their_rows() {
    let mut conn = connect();
    run(&mut conn, "CREATE TABLE d AS SELECT DATE '2025-01-06' AS d");
    for filter in [
        "date_trunc('hour', d) = TIMESTAMP '2025-01-06'",
        "date_trunc('minute', d) <= TIMESTAMP '2025-01-06'",
        "date_trunc('epoch', d) < TIMESTAMP '2025-01-06 05:00'",
    ] {
        let sql = format!("SELECT count(*) FROM d WHERE {filter}");
        assert_eq!(one(&mut conn, &sql), "1", "{sql}");
    }
    // a bound past the last timestamp
    run(
        &mut conn,
        "CREATE TABLE m AS SELECT unnest([TIMESTAMP '294247-01-01', TIMESTAMP '2025-01-01']) AS d",
    );
    for (op, count) in [("=", "1"), ("<=", "2"), (">", "0")] {
        let sql = format!("SELECT count(*) FROM m WHERE date_trunc('month', d) {op} TIMESTAMP '294247-01-01'");
        assert_eq!(one(&mut conn, &sql), count, "{sql}");
    }
    run(&mut conn, "LOAD icu");
    run(&mut conn, "SET TimeZone = 'America/New_York'");
    run(
        &mut conn,
        "CREATE TABLE ny AS SELECT TIMESTAMPTZ '2021-11-07 04:00:00+00' + INTERVAL (i) MINUTE AS d FROM range(240) r(i)",
    );
    // the hour from 01:00 that comes twice starts at its later occurrence, 06:00 UTC, for the times of both
    let sql = "SELECT count(*) FROM ny WHERE date_trunc('hour', d) >= TIMESTAMPTZ '2021-11-07 06:00:00+00'
               AND date_trunc('hour', d) <= TIMESTAMPTZ '2021-11-07 07:00:00+00'";
    assert_eq!(one(&mut conn, sql), "180");
    // the clocks went back two hours
    run(&mut conn, "SET TimeZone = 'Asia/Magadan'");
    run(
        &mut conn,
        "CREATE TABLE magadan AS SELECT unnest([TIMESTAMPTZ '2014-10-25 13:30:00+00',
           TIMESTAMPTZ '2014-10-25 14:30:00+00', TIMESTAMPTZ '2014-10-25 16:00:00+00']) AS d",
    );
    let sql = "SELECT count(*) FROM magadan WHERE date_trunc('hour', d) = TIMESTAMPTZ '2014-10-25 14:00:00+00'";
    assert_eq!(one(&mut conn, sql), "1");
}

/// The columns of the table `t`, with the constants each is compared with after a cast or `date_trunc`.
const FILTERS: [(&str, &[&str]); 27] = [
    ("tz::DATE", &["DATE '{day}'", "DATE '{next}'", "'infinity'::DATE"]),
    (
        "tz::TIMESTAMP",
        &[
            "TIMESTAMP '{day} 01:30:00'",
            "TIMESTAMP '{day} 02:30:00'",
            "'-infinity'::TIMESTAMP",
        ],
    ),
    (
        "tz::TIMESTAMP_S",
        &["TIMESTAMP_S '{day} 01:30:00'", "TIMESTAMP_S '{day} 23:00:00'"],
    ),
    (
        "ts::TIMESTAMPTZ",
        &[
            "TIMESTAMPTZ '{day} 01:30:00'",
            "TIMESTAMPTZ '{day} 03:00:00'",
            "'infinity'::TIMESTAMPTZ",
        ],
    ),
    ("ts::DATE", &["DATE '{day}'", "'infinity'::DATE"]),
    (
        "d::TIMESTAMPTZ",
        &["TIMESTAMPTZ '{day}'", "TIMESTAMPTZ '{next} 01:00:00'"],
    ),
    (
        "date_trunc('hour', tz)",
        &["TIMESTAMPTZ '{day} 01:00:00'", "TIMESTAMPTZ '{day} 02:30:00'"],
    ),
    (
        "date_trunc('day', tz)",
        &["TIMESTAMPTZ '{day}'", "TIMESTAMPTZ '{next}'", "'infinity'::TIMESTAMPTZ"],
    ),
    ("date_trunc('second', tz)", &["TIMESTAMPTZ '{day} 01:30:00'"]),
    (
        "date_trunc('hour', ts)",
        &["TIMESTAMP '{day} 01:00:00'", "TIMESTAMP '{day} 01:10:00'"],
    ),
    ("date_trunc('month', ts)", &["DATE '{day}'", "TIMESTAMP '294247-01-01'"]),
    (
        "date_trunc('hour', d)",
        &["TIMESTAMP '{day}'", "TIMESTAMP '{day} 05:00:00'"],
    ),
    ("date_diff('day', TIMESTAMPTZ '{day} 12:00:00', tz)", &["-1", "0", "1"]),
    ("date_diff('day', tz, TIMESTAMPTZ '{day} 12:00:00')", &["-1", "0", "1"]),
    ("date_diff('hour', TIMESTAMPTZ '{day} 00:10:00', tz)", &["0", "1", "2"]),
    ("date_diff('month', TIMESTAMPTZ '{day} 12:00:00', tz)", &["0", "1"]),
    ("date_sub('day', TIMESTAMPTZ '{day} 00:00:10', tz)", &["-1", "0", "1"]),
    ("date_sub('hour', tz, TIMESTAMPTZ '{day} 12:00:00')", &["9", "10", "11"]),
    ("time_bucket(INTERVAL 1 HOUR, tz)", &["TIMESTAMPTZ '{day} 01:00:00'"]),
    (
        "time_bucket(INTERVAL 1 DAY, tz)",
        &["TIMESTAMPTZ '{day}'", "TIMESTAMPTZ '{next}'"],
    ),
    (
        "last_day(tz)",
        &["last_day(DATE '{day}')", "last_day(DATE '{day}' - 1)"],
    ),
    ("hour(tz)", &["0", "1", "23"]),
    ("minute(tz)", &["0", "30"]),
    ("day(tz)", &["day(DATE '{day}')", "day(DATE '{next}')"]),
    ("month(tz)", &["month(DATE '{day}')", "month(DATE '{day}' - 1)"]),
    ("epoch(tz)", &["epoch(TIMESTAMPTZ '{day} 01:30:00')"]),
    ("isoyear(tz)", &["isoyear(DATE '{day}')"]),
];

/// Every comparison of [`FILTERS`] by `ops` keeps the rows that the same one keeps where the optimizer can't see it.
fn check(conn: &mut Connection, table: &str, zone: &str, (day, next): (&str, &str), ops: &[&str]) {
    let of_the_day = |text: &str| text.replace("{day}", day).replace("{next}", next);
    for (value, constants) in FILTERS {
        let value = of_the_day(value);
        let constants: Vec<_> = constants.iter().map(|c| of_the_day(c)).collect();
        let (first, last) = (&constants[0], &constants[constants.len() - 1]);
        let mut filters = vec![
            format!("{value} BETWEEN {first} AND {last}"),
            format!("{value} IN ({})", constants.join(", ")),
            format!("{value} IS NOT DISTINCT FROM {first}"),
            format!("{value} IS DISTINCT FROM {first}"),
        ];
        for op in ops {
            filters.extend(constants.iter().map(|c| format!("{value} {op} {c}")));
        }
        let columns: Vec<_> = filters
            .iter()
            .map(|f| format!("count(*) FILTER (WHERE ({f})::VARCHAR = 'true')"))
            .collect();
        let expected = conn
            .query(&format!("SELECT {} FROM {table}", columns.join(", ")))
            .unwrap_or_else(|e| panic!("{zone} {value}: {e}"));
        for (i, filter) in filters.iter().enumerate() {
            let expected = expected.try_value(i, 0).unwrap().try_to_string().unwrap();
            let sql = format!("SELECT count(*) FROM {table} WHERE {filter}");
            assert_eq!(one(conn, &sql), expected, "{zone}: {sql}");
        }
    }
}

#[test]
fn filters_keep_the_rows_of_the_filter_as_written_in_memory_in_a_file_and_in_parquet() {
    let directory = common::directory("temporal_filters_");
    let mut conn = connect();
    run(&mut conn, "LOAD icu");
    // the days on which the clocks change: forward, then back; Kolkata has no such days, Apia skipped one
    for (at, (zone, days)) in [
        (
            "America/New_York",
            [("2021-03-14", "2021-03-15"), ("2021-11-07", "2021-11-08")],
        ),
        (
            "Asia/Kolkata",
            [("2021-03-28", "2021-03-29"), ("2021-11-07", "2021-11-08")],
        ),
        (
            "Pacific/Apia",
            [("2011-12-29", "2011-12-31"), ("2011-04-02", "2011-04-03")],
        ),
        (
            "Asia/Magadan",
            [("2014-10-26", "2014-10-27"), ("2014-03-30", "2014-03-31")],
        ),
    ]
    .into_iter()
    .enumerate()
    {
        run(&mut conn, &format!("SET TimeZone = '{zone}'"));
        let year = &days[0].0[..4];
        // half an hour from row to row, so that a row group of 2048 rows has 43 days
        run(
            &mut conn,
            &format!(
                "CREATE OR REPLACE TABLE t AS
                 SELECT ts, ts AT TIME ZONE 'UTC' AS tz, ts::DATE AS d
                 FROM (SELECT TIMESTAMP '{year}-01-01' + INTERVAL (i * 30) MINUTE AS ts FROM range(17500) r(i))
                 UNION ALL SELECT NULL, NULL, NULL FROM range(10)
                 UNION ALL SELECT 'infinity'::TIMESTAMP, 'infinity'::TIMESTAMPTZ, 'infinity'::DATE FROM range(10)
                 UNION ALL SELECT '-infinity'::TIMESTAMP, '-infinity'::TIMESTAMPTZ, '-infinity'::DATE FROM range(10)"
            ),
        );
        let file = directory.join(format!("{at}.db"));
        let parquet = directory.join(format!("{at}.parquet"));
        let (file, parquet) = (file.display(), parquet.display());
        run(&mut conn, &format!("ATTACH '{file}' AS f (ROW_GROUP_SIZE 2048)"));
        run(&mut conn, "CREATE TABLE f.t AS FROM t");
        run(&mut conn, "DETACH f");
        run(&mut conn, &format!("ATTACH '{file}' AS f"));
        run(&mut conn, &format!("COPY t TO '{parquet}' (ROW_GROUP_SIZE 2048)"));
        let parquet = format!("'{parquet}'");
        for (table, days) in [("t", days[0]), ("f.t", days[1]), (parquet.as_str(), days[0])] {
            check(&mut conn, table, zone, days, &["=", "<", ">="]);
        }
        if at == 0 {
            run(&mut conn, "PRAGMA disable_optimizer");
            check(&mut conn, "f.t", zone, days[1], &["<>", "<=", ">"]);
            run(&mut conn, "PRAGMA enable_optimizer");
        }
        run(&mut conn, "DETACH f");
    }
}

#[test]
fn parts_of_nanoseconds_before_1970_and_offsets_that_end_in_a_colon() {
    let mut conn = connect();
    run(&mut conn, "LOAD icu");
    for (expression, value) in [
        ("year('1969-12-31 23:59:59.999999999'::TIMESTAMP_NS)", "1969"),
        (
            "date_part('year', '1969-12-31 23:59:59.999999999'::TIMESTAMP_NS)",
            "1969",
        ),
        ("day('1969-12-31 23:59:59.999999999'::TIMESTAMP_NS)", "31"),
        ("TRY_CAST('2020-01-01 12:30:45+05:' AS TIMESTAMPTZ) IS NULL", "true"),
        ("TRY_CAST('2020-01-01 12:30:45+05:30:' AS TIMESTAMPTZ) IS NULL", "true"),
        (
            "'2020-01-01 12:30:45+05:30'::TIMESTAMPTZ = '2020-01-01 07:00:45+00'::TIMESTAMPTZ",
            "true",
        ),
    ] {
        assert_eq!(one(&mut conn, &format!("SELECT {expression}")), value, "{expression}");
    }
}

/// St John's put its clocks back at 00:01 until 2011, into the day before. The rows are a second apart, so that whole
/// row groups lie in the hour that comes twice.
#[test]
fn clocks_that_go_back_past_midnight() {
    let directory = common::directory("temporal_filters_");
    let mut conn = connect();
    run(&mut conn, "LOAD icu");
    run(&mut conn, "SET TimeZone = 'America/St_Johns'");
    let file = directory.join("st_johns.db");
    run(
        &mut conn,
        &format!("ATTACH '{}' AS f (ROW_GROUP_SIZE 2048)", file.display()),
    );
    // the second night is that of 1 November 2009, where the month before comes back
    for (at, day, next) in [(0, "2010-11-07", "2010-11-08"), (1, "2009-11-01", "2009-11-02")] {
        run(
            &mut conn,
            &format!(
                "CREATE TABLE f.t{at} AS SELECT tz, tz::TIMESTAMP AS ts, tz::DATE AS d FROM (
                 SELECT TIMESTAMPTZ '{day} 02:20:00+00' + INTERVAL (i) SECOND AS tz FROM range(12288) r(i))"
            ),
        );
        let back = one(
            &mut conn,
            &format!("SELECT count(*) FROM (SELECT ts < lag(ts) OVER (ORDER BY tz) AS b FROM f.t{at}) WHERE b"),
        );
        assert_eq!(back, "1", "the clocks go back once in the night of {day}");
        let ops = ["=", "<>", "<", "<=", ">", ">="];
        check(&mut conn, &format!("f.t{at}"), "America/St_Johns", (day, next), &ops);
    }
}
