//! `round`, `floor`, `ceil`, `trunc` and `round_even` of DOUBLE columns, which work on the column's numbers: halves,
//! negatives, the infinities, NaN and NULL, with and without a precision, and with a precision that is a column.

use pintaildb::{Connection, Database};

fn one(conn: &mut Connection, sql: &str) -> String {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

#[test]
fn rounding_a_double_column() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    conn.query(
        "CREATE TABLE t AS SELECT * FROM (VALUES (1, -2.5), (2, -0.5), (3, 0.5), (4, 1.5), (5, 2.4999), (6, 1234.5678), \
         (7, 'inf'::DOUBLE), (8, '-inf'::DOUBLE), (9, 'nan'::DOUBLE), (10, NULL)) v(i, x)",
    )
    .unwrap();
    let cases = [
        ("round(x)", "-3.0 -1.0 1.0 2.0 2.0 1235.0 inf -inf nan NULL"),
        ("floor(x)", "-3.0 -1.0 0.0 1.0 2.0 1234.0 inf -inf nan NULL"),
        ("ceil(x)", "-2.0 -0.0 1.0 2.0 3.0 1235.0 inf -inf nan NULL"),
        ("ceiling(x)", "-2.0 -0.0 1.0 2.0 3.0 1235.0 inf -inf nan NULL"),
        ("trunc(x)", "-2.0 -0.0 0.0 1.0 2.0 1234.0 inf -inf nan NULL"),
        ("round(x, 2)", "-2.5 -0.5 0.5 1.5 2.5 1234.57 inf -inf nan NULL"),
        ("round(x, -2)", "-0.0 -0.0 0.0 0.0 0.0 1200.0 inf -inf nan NULL"),
        ("round_even(x, 0)", "-2.0 -0.0 0.0 2.0 2.0 1235.0 inf -inf nan NULL"),
        ("round_even(x, -1)", "-0.0 -0.0 0.0 0.0 0.0 1230.0 inf -inf nan NULL"),
        ("trunc(x, 2)", "-2.5 -0.5 0.5 1.5 2.49 1234.56 inf -inf nan NULL"),
        ("trunc(x, -1)", "-0.0 -0.0 0.0 0.0 0.0 1230.0 inf -inf nan NULL"),
        // a precision that is a column
        ("round(x, i % 3)", "-2.5 -0.5 1.0 1.5 2.5 1235.0 inf -inf nan NULL"),
    ];
    for (call, expected) in cases {
        let sql = format!("SELECT string_agg(coalesce(CAST({call} AS VARCHAR), 'NULL'), ' ' ORDER BY i) FROM t");
        assert_eq!(one(&mut conn, &sql), expected, "{call}");
    }
    // a NULL precision, and a constant argument
    assert_eq!(one(&mut conn, "SELECT count(round(x, NULL)) FROM t"), "0");
    assert_eq!(one(&mut conn, "SELECT round(2.5::DOUBLE) + floor(-0.5::DOUBLE)"), "2.0");
}
