//! `date_trunc`, `date_diff` and filters on them for TIMESTAMP WITH TIME ZONE, where the clocks change.

use pintaildb::{Connection, Database};

/// The rows of `sql`, each with its values between bars.
fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            let values: Vec<String> = (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect();
            values.join("|")
        })
        .collect()
}

#[test]
fn hours_that_repeat_and_days_without_midnight() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    let mut check = |sql: &str, expected: &[&str]| assert_eq!(rows(&mut connection, sql), expected, "{sql}");
    check("LOAD icu; SET TimeZone = 'America/New_York'", &[]);
    check(
        "CREATE TABLE fall AS SELECT TIMESTAMPTZ '2021-11-07 04:00:00+00' + INTERVAL (i) MINUTE AS d FROM range(240) r(i)",
        &["240"],
    );
    // 1 o'clock occurs twice, and the hour starts at its second occurrence
    check(
        "SELECT count(*) FROM fall WHERE date_trunc('hour', d) >= '2021-11-07 06:00:00+00'::TIMESTAMPTZ \
         AND date_trunc('hour', d) <= '2021-11-07 07:00:00+00'::TIMESTAMPTZ",
        &["180"],
    );
    check("LOAD icu; SET TimeZone = 'Antarctica/Troll'", &[]);
    check(
        "CREATE TABLE troll AS SELECT * FROM (VALUES (TIMESTAMPTZ '2023-10-29 00:55:00+00'), \
         (TIMESTAMPTZ '2023-10-29 01:00:00+00'), (TIMESTAMPTZ '2023-10-29 02:00:00+00')) t(x)",
        &["3"],
    );
    let hours = "date_diff('hour', TIMESTAMPTZ '2023-10-28 22:00:00+00', x)";
    check(&format!("SELECT {hours} FROM troll ORDER BY x"), &["4", "3", "4"]);
    check(&format!("SELECT count(*) FROM troll WHERE {hours} = 3"), &["1"]);
    // half an hour from the hours of UTC
    check("LOAD icu; SET TimeZone = 'Asia/Kolkata'", &[]);
    for part in ["'hour'", "p"] {
        check(
            &format!(
                "SELECT date_diff({part}, TIMESTAMPTZ '2024-01-01 05:10:00+00', TIMESTAMPTZ '2024-01-01 05:40:00+00') \
                 FROM (VALUES ('hour')) t(p)"
            ),
            &["1"],
        );
    }
    check("LOAD icu; SET TimeZone = 'America/Sao_Paulo'", &[]);
    for calendar in ["gregorian", "iso8601"] {
        check(&format!("SET Calendar = '{calendar}'"), &[]);
        check(
            "SELECT date_diff('day', a, b), date_diff('day', b, a) \
             FROM (SELECT TIMESTAMPTZ '2015-10-18 01:00:50' AS a, TIMESTAMPTZ '2015-10-19 03:00' AS b)",
            &["1|-1"],
        );
    }
}

#[test]
fn months_from_the_end_of_a_month() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    connection
        .query("CREATE TABLE ends AS SELECT * FROM (VALUES (TIMESTAMP '2023-12-30 23:30'), (TIMESTAMP '2023-12-31 06:23')) t(e)")
        .unwrap();
    let months = "date_sub('month', TIMESTAMP '2024-02-29 23:00', e)";
    let of_each = rows(&mut connection, &format!("SELECT {months} FROM ends ORDER BY e"));
    assert_eq!(of_each, ["-1", "-2"]);
    let found = rows(&mut connection, &format!("SELECT e FROM ends WHERE {months} < -1"));
    assert_eq!(found, ["2023-12-31 06:23:00"]);
}

#[test]
fn try_cast_gives_null_where_the_calendar_has_no_date() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    connection.query("LOAD icu; SET TimeZone = 'UTC'").unwrap();
    connection.query("SET Calendar = 'coptic'").unwrap();
    // the first is in the thirteenth month
    let of =
        "FROM (VALUES (1, TIMESTAMPTZ '2024-09-09 12:00:00+00'), (2, TIMESTAMPTZ '2024-09-12 12:00:00+00')) v(i, t)";
    let dates = rows(&mut connection, &format!("SELECT TRY_CAST(t AS DATE) {of} ORDER BY i"));
    assert_eq!(dates, ["NULL", "1741-01-02"]);
    assert!(connection.query(&format!("SELECT CAST(t AS DATE) {of}")).is_err());
}
