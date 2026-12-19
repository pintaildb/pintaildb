//! Dates, times and timestamps with intervals added or taken away, and intervals with one another, a column at a time:
//! each is what integer arithmetic on its parts gives, and the ends of each type behave as for a single value.

use pintaildb::{Connection, Database};

fn one(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.value(0, 0).try_to_string().unwrap()
}

fn connect() -> Connection {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(
            "CREATE TABLE t AS SELECT i, TIMESTAMP '1995-12-31 23:59:58.123456' + to_microseconds(i * 7919000001) AS ts, \
             CASE WHEN i % 7 <> 0 THEN (i * 37 - 60000)::INT END AS n, DATE '1960-01-31' + (i * 13)::INT AS d \
             FROM range(5000) r(i)",
        )
        .unwrap();
    connection
}

#[test]
fn moments_move_by_the_parts_of_an_interval() {
    let mut connection = connect();
    let month_moved = "make_date((year(d) * 12 + month(d) - 1 + 5) // 12, (month(d) + 4) % 12 + 1, 1)";
    let day_kept = format!("least(day(d), day(last_day({month_moved})))");
    let same = [
        ("epoch_us(ts + to_microseconds(n))", "epoch_us(ts) + n".to_string()),
        ("epoch_us(to_microseconds(n) + ts)", "epoch_us(ts) + n".to_string()),
        (
            "epoch_us(ts - to_seconds(n))",
            "epoch_us(ts) - n::BIGINT * 1000000".to_string(),
        ),
        (
            "epoch_us(ts + to_days(n))",
            "epoch_us(ts) + n::BIGINT * 86400000000".to_string(),
        ),
        (
            "epoch_us(ts + INTERVAL 90 MINUTE)",
            "epoch_us(ts) + 5400000000".to_string(),
        ),
        (
            "epoch_us(ts - INTERVAL 3 DAY)",
            "epoch_us(ts) - 259200000000".to_string(),
        ),
        (
            "epoch_us(ts + i * INTERVAL 2 HOUR)",
            "epoch_us(ts) + i * 7200000000".to_string(),
        ),
        ("epoch_us(d + INTERVAL 1 DAY)", "epoch_us(d) + 86400000000".to_string()),
        // the day of a month that has fewer is its last
        (
            "(d + INTERVAL 5 MONTH)::DATE",
            format!("{month_moved} + ({day_kept} - 1)::INT"),
        ),
        ("(d + to_months(n))::DATE", "(d - to_months(-n))::DATE".to_string()),
        (
            "epoch_ns(ts::TIMESTAMP_NS + to_seconds(n))",
            "epoch_ns(ts) + n::BIGINT * 1000000000".to_string(),
        ),
        (
            "ts::TIMESTAMP_MS + to_hours(n)",
            "date_trunc('millisecond', ts) + to_hours(n)".to_string(),
        ),
        (
            "ts::TIMESTAMP_S + to_hours(n)",
            "ts::TIMESTAMP_S::TIMESTAMP + to_hours(n)".to_string(),
        ),
        // a time of day goes round, and takes no days
        (
            "epoch_us(ts::TIME - to_seconds(n) + INTERVAL 2 DAY)",
            "((epoch_us(ts::TIME) - n::BIGINT * 1000000) % 86400000000 + 86400000000) % 86400000000".to_string(),
        ),
        ("(d + n) - d", "n::BIGINT".to_string()),
        ("d - n", "n * -1 + d".to_string()),
        (
            "epoch_us(to_hours(n) - to_minutes(i))",
            "n::BIGINT * 3600000000 - i * 60000000".to_string(),
        ),
        (
            "epoch_us(-to_hours(n) + to_minutes(i))",
            "n::BIGINT * -3600000000 + i * 60000000".to_string(),
        ),
        (
            "epoch_us(to_milliseconds(n) * 0.5::DOUBLE)",
            "n::BIGINT * 500".to_string(),
        ),
        (
            "epoch_us(to_milliseconds(n) / 2::DOUBLE)",
            "n::BIGINT * 500".to_string(),
        ),
        ("to_years(n % 100)", "to_months(n % 100 * 12)".to_string()),
        ("to_weeks(n)", "to_days(n * 7)".to_string()),
    ];
    for (moved, expected) in same {
        for filter in ["true", "i % 3 = 1", "i = 4321", "n IS NULL"] {
            let sql = format!("SELECT count(*) FROM t WHERE {filter} AND ({moved}) IS DISTINCT FROM ({expected})");
            assert_eq!(one(&mut connection, &sql), "0", "{sql}");
        }
    }
}

#[test]
fn the_ends_of_the_types_hold() {
    let mut connection = connect();
    // (the column makes it one that is not worked out before the query runs)
    for (sql, expected) in [
        ("'infinity'::TIMESTAMP + to_days(i::INT)", "infinity"),
        ("'-infinity'::TIMESTAMP - to_days(i::INT)", "-infinity"),
        ("'infinity'::DATE + to_days(i::INT)", "infinity"),
        ("'-infinity'::DATE + i::INT", "-infinity"),
        ("NULL::TIMESTAMP + to_days(i::INT)", "NULL"),
        ("TIMESTAMP '2024-01-31' + to_months(i::INT)", "2024-02-29 00:00:00"),
        ("DATE '2024-03-31' - to_months(i::INT)", "2024-02-29 00:00:00"),
        ("TIME '23:30:00' + to_hours(i)", "00:30:00"),
        ("'23:30:00+02'::TIMETZ + to_hours(i)", "00:30:00+02"),
    ] {
        let sql = format!("SELECT {sql} FROM t WHERE i = 1");
        assert_eq!(one(&mut connection, &sql), expected, "{sql}");
    }
    for (sql, expected) in [
        (
            "'290000-01-01'::TIMESTAMP + to_days((i * 100000000)::INT)",
            "Date and time not in timestamp range",
        ),
        (
            "DATE '5000000-01-01' + to_days(i::INT)",
            "Date and time not in timestamp range",
        ),
        (
            "to_years((i * 2000000000)::INT)",
            "Interval value 2000000000 years out of range",
        ),
        (
            "to_hours(i * 9000000000000000)",
            "Interval value 9000000000000000 hours out of range",
        ),
        (
            "to_days((i * 2000000000)::INT) * 2::BIGINT",
            "Overflow in multiplication of INT32",
        ),
        ("'5000000-01-01'::DATE + (i * 2147483647)::INT", "Date out of range"),
    ] {
        let sql = format!("SELECT {sql} FROM t WHERE i = 1");
        let error = connection.query(&sql).map(|_| ()).expect_err(&sql).to_string();
        assert!(error.contains(expected), "{sql}: {error}");
    }
}
