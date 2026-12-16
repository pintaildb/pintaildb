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
