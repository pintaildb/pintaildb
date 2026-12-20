//! The parts, names and differences of DATE columns: the typed path gives what the path of one row at a time gives
//! (which a part name that is not constant still takes), or what other functions make of the same dates.

use pintaildb::{Connection, Database};

/// Each part with the function of its own.
const PARTS: &[(&str, &str)] = &[
    ("year", "year"),
    ("month", "month"),
    ("day", "day"),
    ("quarter", "quarter"),
    ("decade", "decade"),
    ("century", "century"),
    ("millennium", "millennium"),
    ("dow", "dayofweek"),
    ("isodow", "isodow"),
    ("doy", "dayofyear"),
    ("week", "week"),
    ("isoyear", "isoyear"),
    ("yearweek", "yearweek"),
    ("era", "era"),
    ("hour", "hour"),
    ("minute", "minute"),
    ("second", "second"),
    ("milliseconds", "millisecond"),
    ("microseconds", "microsecond"),
    ("epoch", "epoch"),
    ("julian", "julian"),
];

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

/// `t(i, d)`: every day of 1990 to 2029 in order and shuffled, days around the year 1, and days far apart over the
/// years timestamps have, before the common era too. `mixed(i, d)`: the same with NULL and the infinities among them.
fn tables() -> Connection {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    conn.query(
        "CREATE TABLE t AS SELECT i, DATE '1970-01-01' + i AS d FROM (
           SELECT i::INTEGER AS i FROM range(7305, 21915) r(i)
           UNION ALL SELECT i FROM (SELECT i::INTEGER AS i FROM range(7305, 21915) r(i) ORDER BY hash(i))
           UNION ALL SELECT (i - 719162)::INTEGER FROM range(-1500, 1500) r(i)
           UNION ALL SELECT (i * 9973)::INTEGER FROM range(-10700, 10700) r(i))",
    )
    .unwrap();
    conn.query(
        "CREATE TABLE mixed AS SELECT i, CASE WHEN i % 7 = 0 THEN NULL WHEN i % 11 = 0 THEN 'infinity'::DATE \
         WHEN i % 13 = 0 THEN '-infinity'::DATE ELSE d END AS d FROM t",
    )
    .unwrap();
    conn
}

#[test]
fn parts_of_dates_are_those_of_each_row() {
    let mut conn = tables();
    for (threads, table) in [(1, "t"), (4, "mixed")] {
        conn.query(&format!("SET threads = {threads}")).unwrap();
        let finite = one(
            &mut conn,
            &format!("SELECT count(*) FILTER (WHERE isfinite(d)) FROM {table}"),
        );
        for (part, function) in PARTS {
            // `['x'][1 + i % 1]` is 'x', but not a constant
            let sql = format!(
                "SELECT count(*) FILTER (WHERE {function}(d)::DOUBLE IS DISTINCT FROM date_part(['{part}'][1 + i % 1], d) \
                 OR date_part('{part}', d)::DOUBLE IS DISTINCT FROM {function}(d)::DOUBLE) FROM {table}"
            );
            assert_eq!(one(&mut conn, &sql), "0", "{function} of {table}");
            let nonnull = one(&mut conn, &format!("SELECT count({function}(d)) FROM {table}"));
            assert_eq!(nonnull, finite, "{function} of {table}, not NULL");
        }
    }
}

#[test]
fn names_and_last_days_are_those_of_the_dates() {
    let mut conn = tables();
    for (threads, table) in [(1, "t"), (4, "mixed")] {
        conn.query(&format!("SET threads = {threads}")).unwrap();
        for value in ["d", "d::TIMESTAMP"] {
            let sql = format!(
                "SELECT count(*) FILTER (WHERE \
                 monthname({value}) IS DISTINCT FROM CASE WHEN isfinite(d) THEN strftime(d, '%B') END \
                 OR dayname({value}) IS DISTINCT FROM CASE WHEN isfinite(d) THEN strftime(d, '%A') END \
                 OR last_day({value}) IS DISTINCT FROM CASE WHEN isfinite(d) \
                   THEN (date_trunc('month', d) + INTERVAL 1 MONTH)::DATE - 1 END) FROM {table}"
            );
            assert_eq!(one(&mut conn, &sql), "0", "{value} of {table}");
        }
        // as the keys of groups, NULL among them
        for (function, format) in [("monthname", "%B"), ("dayname", "%A")] {
            let groups = |key: &str| {
                format!(
                    "SELECT string_agg(concat_ws(' ', coalesce(k, 'none'), n), ',' ORDER BY k) FROM \
                     (SELECT {key} AS k, count(*) AS n FROM {table} GROUP BY k)"
                )
            };
            let names = one(&mut conn, &groups(&format!("{function}(d)")));
            let texts = groups(&format!("CASE WHEN isfinite(d) THEN strftime(d, '{format}') END"));
            assert_eq!(names, one(&mut conn, &texts), "{function} of {table}");
        }
    }
    // constants over many rows
    conn.query("SET disabled_optimizers = 'expression_rewriter'").unwrap();
    assert_eq!(
        one(
            &mut conn,
            "SELECT string_agg(DISTINCT concat_ws(' ', monthname(DATE '2024-02-10'), dayname(DATE '2024-02-10'), \
             last_day(DATE '2024-02-10'), coalesce(monthname('infinity'::DATE), 'none'), \
             coalesce(dayname(NULL::DATE), 'none')), ',') FROM range(5000)"
        ),
        "February Saturday 2024-02-29 none none"
    );
}

#[test]
fn differences_of_dates_are_those_of_each_row() {
    let mut conn = tables();
    conn.query(
        "CREATE TABLE pairs AS SELECT a.i, a.d AS a, b.d AS b FROM \
         (SELECT row_number() OVER () AS n, i, d FROM mixed WHERE hash(i) % 11 = 0) a JOIN \
         (SELECT row_number() OVER () AS n, d FROM mixed WHERE hash(i) % 11 = 1) b ON b.n BETWEEN a.n - 1 AND a.n + 1",
    )
    .unwrap();
    for threads in [1, 4] {
        conn.query(&format!("SET threads = {threads}")).unwrap();
        for (part, _) in PARTS {
            for (function, types) in [("date_diff", &["DATE"][..]), ("date_sub", &["DATE", "TIMESTAMP"][..])] {
                // `date_sub` takes no eras
                if (function, *part) == ("date_sub", "era") {
                    continue;
                }
                for ty in types {
                    let sql = format!(
                        "SELECT count(*) FILTER (WHERE {function}('{part}', a::{ty}, b::{ty}) IS DISTINCT FROM \
                         {function}(['{part}'][1 + i % 1], a::{ty}, b::{ty}) \
                         OR ({function}('{part}', a::{ty}, b::{ty}) IS NULL) \
                            <> (a IS NULL OR b IS NULL OR NOT isfinite(a) OR NOT isfinite(b))) FROM pairs"
                    );
                    assert_eq!(one(&mut conn, &sql), "0", "{function} '{part}' of {ty}");
                }
            }
        }
    }
}

#[test]
fn far_dates_and_refused_parts_give_the_same_value_or_error() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    // around the last day microseconds reach, beyond it, and the first and last dates there are
    for day in [
        106_751_990,
        106_751_991,
        106_751_992,
        200_000_000,
        2_147_483_600,
        2_147_483_646,
    ] {
        for day in [day, -day] {
            conn.query(&format!(
                "CREATE OR REPLACE TABLE t AS SELECT 0 AS i, DATE '1970-01-01' + {day} AS d, DATE '2024-02-29' AS e"
            ))
            .unwrap();
            let refused = ["timezone", "timezone_hour", "timezone_minute"];
            for part in PARTS.iter().map(|p| p.0).chain(refused) {
                for call in ["date_part(@, d)::DOUBLE", "date_diff(@, d, e)", "date_sub(@, e, d)"] {
                    let constant = format!("SELECT {} FROM t", call.replace('@', &format!("'{part}'")));
                    let by_row = format!("SELECT {} FROM t", call.replace('@', &format!("['{part}'][1 + i]")));
                    assert_eq!(
                        outcome(&mut conn, &constant),
                        outcome(&mut conn, &by_row),
                        "{call} '{part}' of day {day}"
                    );
                }
            }
        }
    }
}

#[test]
fn dates_further_away_than_microseconds_reach() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    conn.query("CREATE TABLE t AS SELECT DATE '1970-01-01' + 200000000 AS d, DATE '1970-01-01' AS e")
        .unwrap();
    for (sql, expected) in [
        ("epoch(d)::BIGINT", "17280000000000"),
        ("julian(d)::BIGINT", "202440588"),
        ("date_diff('hour', e, d)", "4800000000"),
        ("date_diff('minute', e, d)", "288000000000"),
        ("date_diff('second', e, d)", "17280000000000"),
    ] {
        assert_eq!(one(&mut conn, &format!("SELECT {sql} FROM t")), expected, "{sql}");
    }
    for (sql, expected) in [
        ("date_sub('month', e, d)", "Date and time not in timestamp range"),
        ("date_sub('day', e, d)", "Date and time not in timestamp range"),
        (
            "date_diff('millisecond', e, d)",
            "Could not convert DATE (549551-05-28) to microseconds",
        ),
        (
            "date_diff('microsecond', e, d)",
            "Could not convert DATE (549551-05-28) to microseconds",
        ),
        (
            "last_day(DATE '1970-01-01' + 2147483646)",
            "Date out of range: 5881580-8-1",
        ),
    ] {
        let error = outcome(&mut conn, &format!("SELECT {sql} FROM t")).expect_err(sql);
        assert!(error.contains(expected), "{sql}: {error}");
    }
    assert_eq!(
        one(&mut conn, "SELECT last_day(DATE '5881580-06-03')::VARCHAR"),
        "5881580-06-30"
    );
}
