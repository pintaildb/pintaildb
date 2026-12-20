//! INTERVAL and TIMETZ compare by a key: the key of every value of a column, and the orders and filters it gives; and
//! the parts of `date_diff` that have a fixed length.

use pintaildb::{Connection, Database};

fn one(conn: &mut Connection, sql: &str) -> String {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

#[test]
fn intervals_compare_normalized() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    let values = [
        ("0 days", "00:00:00"),
        ("29 days 23:59:59.999999", "29 days 23:59:59.999999"),
        ("30 days", "1 month"),
        ("24:00:00", "1 day"),
        ("-1 microsecond", "-1 month 29 days 23:59:59.999999"),
        ("-1 day", "-1 month 29 days"),
        ("1 month -1 day", "29 days"),
        ("-13 months 45 days 100:00:00", "-1 year 19 days 04:00:00"),
        (
            "2147483647 months 2147483647 days",
            "178956970 years 7 months 2147483647 days",
        ),
        ("-2147483648 days", "-5965232 years -5 months 22 days"),
    ];
    conn.query("CREATE TABLE v (i INTEGER, v INTERVAL)").unwrap();
    conn.query("INSERT INTO v VALUES (0, NULL)").unwrap();
    for (i, (value, normalized)) in (1..).zip(values) {
        conn.query(&format!("INSERT INTO v VALUES ({i}, INTERVAL '{value}')"))
            .unwrap();
        let sql = format!("SELECT normalized_interval(INTERVAL '{value}')::VARCHAR");
        assert_eq!(one(&mut conn, &sql), normalized, "constant {value}");
        let sql = format!("SELECT normalized_interval(v)::VARCHAR FROM v WHERE i = {i}");
        assert_eq!(one(&mut conn, &sql), normalized, "column {value}");
    }
    for (sql, expected) in [
        ("SELECT count(normalized_interval(v)) FROM v", "10"),
        (
            "SELECT string_agg(i::VARCHAR, ' ' ORDER BY v NULLS LAST, i) FROM v",
            "10 8 6 5 1 4 7 2 3 9 0",
        ),
        (
            "SELECT string_agg(i::VARCHAR, ' ' ORDER BY i) FROM v WHERE v < INTERVAL '1 month'",
            "1 2 4 5 6 7 8 10",
        ),
        (
            "SELECT string_agg(i::VARCHAR, ' ' ORDER BY i) FROM v WHERE v IN (INTERVAL '1 month', INTERVAL '1 day')",
            "3 4",
        ),
    ] {
        assert_eq!(one(&mut conn, sql), expected, "{sql}");
    }
}

#[test]
fn times_with_time_zones_compare_by_their_instants() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    conn.query(
        "CREATE TABLE z AS SELECT * FROM (VALUES (1, TIMETZ '00:00:00+00'), (2, TIMETZ '12:00:00+02'),
         (3, TIMETZ '10:00:00+00'), (4, TIMETZ '23:59:59.999999-15:59:59'), (5, TIMETZ '00:00:00+15:59:59'), (6, NULL),
         (7, TIMETZ '24:00:00-08')) t(i, v)",
    )
    .unwrap();
    for (sql, expected) in [
        (
            "SELECT string_agg(i || ':' || coalesce(timetz_byte_comparable(v)::VARCHAR, '-'), ' ' ORDER BY i) FROM z",
            "1:966350864384057599 2:1570330640384050399 3:1570330640384057599 4:3382253191151337982 5:0 6:- \
             7:2899086147584086399",
        ),
        (
            "SELECT string_agg(i::VARCHAR, ' ' ORDER BY v NULLS LAST) FROM z",
            "5 1 2 3 7 4 6",
        ),
        (
            "SELECT string_agg(i::VARCHAR, ' ' ORDER BY i) FROM z WHERE v < TIMETZ '12:00:00+02'",
            "1 5",
        ),
    ] {
        assert_eq!(one(&mut conn, sql), expected, "{sql}");
    }
}

#[test]
fn differences_of_timestamps_filter_by_length() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    // trips from five hours back in time to 40 days long, seven minutes and a bit apart, some without an end
    conn.query(
        "CREATE TABLE trips AS SELECT a, CASE WHEN i % 11 <> 0 THEN a + to_microseconds(i * 420000123) END AS b, i
         FROM (SELECT i, TIMESTAMP '1969-12-25 00:00:00' + to_microseconds(i * 98765432) AS a FROM range(-43, 8200) r(i))",
    )
    .unwrap();
    for (length, micros) in [
        ("3 hours", 10_800_000_000_i64),
        ("1 day", 86_400_000_000),
        ("1 month", 2_592_000_000_000),
        ("-2 hours", -7_200_000_000),
    ] {
        for op in ["<", "<=", ">", "=", "<>"] {
            let sql = format!(
                "SELECT count(*) FILTER (WHERE (b - a {op} INTERVAL '{length}') IS DISTINCT FROM \
                 (epoch_us(b) - epoch_us(a) {op} {micros})) || ' of ' || count(*) FROM trips"
            );
            assert_eq!(one(&mut conn, &sql), "0 of 8243", "{op} {length}");
        }
    }
    for (part, unit) in [
        ("hour", 3_600_000_000_i64),
        ("minute", 60_000_000),
        ("second", 1_000_000),
        ("epoch", 1_000_000),
        ("milliseconds", 1000),
    ] {
        // the boundaries passed, counted by rounding down on both sides of the epoch
        let floor = |t: &str| format!("(epoch_us({t}) - ((epoch_us({t}) % {unit}) + {unit}) % {unit}) // {unit}");
        let sql = format!(
            "SELECT count(*) FILTER (WHERE date_diff('{part}', a, b) IS DISTINCT FROM {} - {}) FROM trips",
            floor("b"),
            floor("a")
        );
        assert_eq!(one(&mut conn, &sql), "0", "{part}");
    }
    let sql = "SELECT count(date_diff('second', a, b)) FROM (VALUES (TIMESTAMP 'infinity', TIMESTAMP '2020-01-01'), \
               (TIMESTAMP '2020-01-01', TIMESTAMP '-infinity'), (TIMESTAMP '2020-01-01', TIMESTAMP '2020-01-02')) t(a, b)";
    assert_eq!(one(&mut conn, sql), "1");
}
