//! `min` and `max` without groups, of whole vectors: the smallest and the largest value that each type holds, NULLs
//! within a vector and columns of NULLs only, NaN and signed zeros, from a table in memory and one in a file.

use pintaildb::{Connection, Database};

fn texts(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!(result.row_count(), 1, "{sql}");
    (0..result.column_count())
        .map(|column| {
            let value = result.value(column, 0);
            if value.is_null() {
                "NULL".to_string()
            } else {
                value.try_to_string().unwrap()
            }
        })
        .collect()
}

/// The type, its smallest value, one in between and its largest.
const TYPES: [[&str; 4]; 19] = [
    ["TINYINT", "-128", "5", "127"],
    ["SMALLINT", "-32768", "5", "32767"],
    ["INTEGER", "-2147483648", "5", "2147483647"],
    ["BIGINT", "-9223372036854775808", "5", "9223372036854775807"],
    [
        "HUGEINT",
        "-170141183460469231731687303715884105728",
        "5",
        "170141183460469231731687303715884105727",
    ],
    ["UTINYINT", "0", "127", "255"],
    ["USMALLINT", "0", "32767", "65535"],
    ["UINTEGER", "0", "2147483647", "4294967295"],
    ["UBIGINT", "0", "9223372036854775807", "18446744073709551615"],
    [
        "UHUGEINT",
        "0",
        "170141183460469231731687303715884105727",
        "340282366920938463463374607431768211455",
    ],
    ["DECIMAL(4,1)", "-999.9", "0.5", "999.9"],
    ["DECIMAL(9,2)", "-9999999.99", "0.50", "9999999.99"],
    ["DECIMAL(18,3)", "-999999999999999.999", "0.500", "999999999999999.999"],
    [
        "DECIMAL(38,0)",
        "-99999999999999999999999999999999999999",
        "5",
        "99999999999999999999999999999999999999",
    ],
    ["DATE", "0001-01-01", "1999-12-31", "9999-12-31"],
    [
        "TIMESTAMP",
        "0001-01-01 00:00:00",
        "1999-12-31 23:59:59.5",
        "9999-12-31 23:59:59",
    ],
    ["TIME", "00:00:00", "11:30:00", "23:59:59.999999"],
    ["FLOAT", "-inf", "1.5", "nan"],
    ["DOUBLE", "-inf", "1.5", "nan"],
];

#[test]
fn extremes_of_every_type() {
    let file = std::env::temp_dir().join(format!("pintaildb-min-max-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection
        .query(&format!("ATTACH '{}' AS stored", file.display()))
        .unwrap();
    for [ty, low, middle, high] in TYPES {
        // the extremes in the third vector and in the first; `n` is NULL in one row of five, `e` in all
        for sql in [
            format!(
                "CREATE OR REPLACE TABLE t AS \
                 SELECT i, v, CASE WHEN i % 5 = 0 THEN NULL ELSE v END AS n, NULL::{ty} AS e \
                 FROM (SELECT i, (CASE i WHEN 5001 THEN '{low}' WHEN 77 THEN '{high}' ELSE '{middle}' END)::{ty} AS v \
                 FROM range(7000) r(i))"
            ),
            "CREATE OR REPLACE TABLE stored.t AS FROM t".to_string(),
            "CHECKPOINT stored".to_string(),
        ] {
            connection.query(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        for table in ["t", "stored.t"] {
            for (rows, least, greatest) in [
                ("", low, high),
                (" WHERE i <> 5001", middle, high),
                (" WHERE i <> 77 AND i % 3 <> 1", low, middle),
                (" WHERE i % 2 = 0", middle, middle),
                (" WHERE i = 77", high, high),
                (" WHERE i < 0", "NULL", "NULL"),
            ] {
                let sql = format!("SELECT min(v), max(v), min(n), max(n), min(e), max(e) FROM {table}{rows}");
                assert_eq!(
                    texts(&mut connection, &sql),
                    [least, greatest, least, greatest, "NULL", "NULL"],
                    "{ty}: {sql}"
                );
            }
        }
    }
    drop(connection);
    let _ = std::fs::remove_file(&file);
}

/// A NaN is above infinity, and the smallest only of NaNs, as in DuckDB 2.0.1. -0.0 and 0.0 are equal, so the first stays
/// (DuckDB 2.0.1 gives the last).
#[test]
fn zeros_and_nans() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    for ty in ["FLOAT", "DOUBLE"] {
        for (values, least, greatest) in [
            ("'0.0', '-0.0'", "0.0", "0.0"),
            ("'-0.0', '0.0'", "-0.0", "-0.0"),
            ("'nan', 'nan'", "nan", "nan"),
            ("'nan', 'inf'", "inf", "nan"),
            ("NULL, 'nan', '-1.5', NULL", "-1.5", "nan"),
        ] {
            let sql = format!("SELECT min(v), max(v) FROM (SELECT unnest([{values}]::{ty}[]) AS v)");
            assert_eq!(texts(&mut connection, &sql), [least, greatest], "{sql}");
        }
        // the zeros in vectors of their own
        for (first, later) in [("0.0", "-0.0"), ("-0.0", "0.0")] {
            let sql = format!(
                "SELECT min(v), max(v) FROM (SELECT (CASE WHEN i < 4000 THEN '{first}' ELSE '{later}' END)::{ty} \
                 AS v FROM range(9000) r(i))"
            );
            assert_eq!(texts(&mut connection, &sql), [first, first], "{sql}");
        }
    }
}

/// Every vector has a better value than those before it, or none has. The filter, which keeps all rows, is
/// there so that the statistics of the table do not answer.
#[test]
fn sorted_columns() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection
        .query("CREATE TABLE s AS SELECT i AS up, 100000 - i AS down, (i / 7)::DOUBLE AS d FROM range(100000) r(i)")
        .unwrap();
    assert_eq!(
        texts(
            &mut connection,
            "SELECT min(up), max(up), min(down), max(down), min(d), max(d) = 99999 / 7 FROM s WHERE up % 3 < 3"
        ),
        ["0", "99999", "1", "100000", "0.0", "true"]
    );
}
