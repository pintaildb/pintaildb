//! Values that aggregates skip, and the bounds of `bitstring_agg`.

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
fn arg_min_and_arg_max_of_several_skip_null_values() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    let sql = "SELECT arg_min(v, k, 2), arg_max(v, k, 3) FROM (VALUES (5, 9), (NULL, 1), (3, 7)) t(v, k)";
    assert_eq!(rows(&mut connection, sql), ["[3, 5]|[5, 3]"]);
}

#[test]
fn bitstring_agg_of_groups_has_the_bounds_of_the_column() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    connection
        .query("CREATE TABLE t AS SELECT i, i % 10 AS g FROM range(1000) r(i)")
        .unwrap();
    let sql = "SELECT DISTINCT bit_length(b), bit_count(b) FROM (SELECT bitstring_agg(i) AS b FROM t GROUP BY g)";
    assert_eq!(rows(&mut connection, sql), ["1000|100"]);
    let sql = "SELECT bitstring_agg(h) FROM (VALUES ('-170141183460469231731687303715884105728'::HUGEINT), \
               ('170141183460469231731687303715884105727'::HUGEINT)) t(h)";
    assert!(
        connection
            .query(sql)
            .unwrap_err()
            .to_string()
            .starts_with("Out of Range Error")
    );
}
