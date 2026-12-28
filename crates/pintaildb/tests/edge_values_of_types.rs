//! Values at the edges of their types: the ends of a range, times with offsets, and numbers of many digits.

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
fn times_with_offsets_compare_at_utc() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    let sql =
        "SELECT least(a, b), greatest(a, b), a < b FROM (SELECT '12:00:00+00'::TIMETZ a, '12:30:00+02'::TIMETZ b)";
    assert_eq!(rows(&mut connection, sql), ["12:30:00+02|12:00:00+00|false"]);
}

#[test]
fn offsets_have_at_most_23_hours_and_59_minutes() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    let sql = "SELECT count(TRY_CAST('2020-01-02T00:00:00' || o AS TIMESTAMPTZ)) \
               FROM (VALUES ('+24'), ('-2400'), ('+14:60'), ('-00:99'), ('+00:00:60')) t(o)";
    assert_eq!(rows(&mut connection, sql), ["0"]);
    let sql = "SELECT CAST('2020-01-02T00:00:00+2359' AS TIMESTAMPTZ) = TIMESTAMPTZ '2020-01-01T00:01:00Z'";
    assert_eq!(rows(&mut connection, sql), ["true"]);
}

#[test]
fn numbers_at_the_end_of_the_range() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    let least = "'-170141183460469231731687303715884105728'::HUGEINT";
    let sql = format!("SELECT TRY_CAST({least} AS DECIMAL(38, 0))");
    assert_eq!(rows(&mut connection, &sql), ["NULL"]);
    let error = connection.query(&format!("SELECT CAST({least} AS DECIMAL(38, 0))"));
    assert!(error.unwrap_err().to_string().starts_with("Conversion Error"));
    // the nearest DOUBLE, rounded once
    let sql = "SELECT 69827500863905533396944704757::BIGNUM::DOUBLE = 6.982750086390553e+28, \
               9007199254740993::BIGNUM::DOUBLE = 9007199254740992::DOUBLE, (-9007199254740993)::BIGNUM::DOUBLE < 0";
    assert_eq!(rows(&mut connection, sql), ["true|true|true"]);
    let sql = "SELECT DATE '290309-12-21 (BC)' + TIME '23:00:00'";
    assert_eq!(rows(&mut connection, sql), ["290309-12-21 (BC) 23:00:00"]);
}
