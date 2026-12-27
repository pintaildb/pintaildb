//! STRUCTs cast to other STRUCTs, alone and in lists: the fields, NULLs and errors.

use pintaildb::{Connection, Database};

fn one(conn: &mut Connection, sql: &str) -> String {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

#[test]
fn structs_cast_to_structs() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    // more rows than a vector has; every eleventh STRUCT and every seventh `b` is NULL
    conn.query(
        "CREATE TABLE t AS SELECT i, x, [x, NULL, {'a': i + 1, 'b': 'y', 'c': [i]}] AS l FROM (
           SELECT i, CASE WHEN i % 11 != 0 THEN
             {'a': i, 'b': CASE WHEN i % 7 != 0 THEN (i * 2)::VARCHAR END, 'c': range(i % 3)} END AS x
           FROM range(5000) r(i))",
    )
    .unwrap();
    // all rows, those a filter leaves, and rows of a join, which are read through a selection
    for rows in [
        "t",
        "t WHERE i % 3 = 1",
        "t JOIN range(0, 15000, 3) r(j) ON t.i = r.j // 6",
    ] {
        for (target, wrong) in [
            (
                "STRUCT(a DOUBLE, b INTEGER, c VARCHAR[])",
                "y.a IS DISTINCT FROM x.a::DOUBLE OR y.b IS DISTINCT FROM x.b::INTEGER
                 OR y.c IS DISTINCT FROM x.c::VARCHAR[]",
            ),
            // another order, a field left out and one that is not there
            (
                "STRUCT(c INTEGER[], d DATE, a VARCHAR)",
                "y.c IS DISTINCT FROM x.c::INTEGER[] OR y.d IS NOT NULL OR y.a IS DISTINCT FROM x.a::VARCHAR",
            ),
        ] {
            let sql = format!(
                "SELECT count(*) FROM (SELECT x, x::{target} AS y FROM {rows})
                 WHERE (x IS NULL) != (y IS NULL) OR {wrong}"
            );
            assert_eq!(one(&mut conn, &sql), "0", "{sql}");
        }
        let sql = format!(
            "SELECT count(*) FROM (SELECT i, x, l::STRUCT(b VARCHAR, a INTEGER)[] AS y FROM {rows})
             WHERE len(y) != 3 OR y[1].a IS DISTINCT FROM x.a OR y[1].b IS DISTINCT FROM x.b OR y[2] IS NOT NULL
             OR y[3] IS DISTINCT FROM {{'b': 'y', 'a': (i + 1)::INTEGER}}"
        );
        assert_eq!(one(&mut conn, &sql), "0", "{sql}");
    }
}

/// A field that can't be cast is NULL with TRY_CAST, and an error without, unless a filter leaves its row out.
#[test]
fn fields_that_fail() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    conn.query(
        "CREATE TABLE t AS SELECT i, {'a': CASE WHEN i % 10 = 3 THEN 'x' || i ELSE i::VARCHAR END, 'b': i} AS x
         FROM range(3000) r(i)",
    )
    .unwrap();
    let sql = "SELECT count(*) FROM (SELECT i, TRY_CAST(x AS STRUCT(a INTEGER, b INTEGER)) AS y FROM t)
               WHERE y IS NULL OR y.b != i OR y.a IS DISTINCT FROM CASE WHEN i % 10 != 3 THEN i END";
    assert_eq!(one(&mut conn, sql), "0");
    let sql = "SELECT sum((x::STRUCT(a INTEGER, b INTEGER)).a) FROM t WHERE i % 10 = 4";
    assert_eq!(one(&mut conn, sql), "449700");
    for sql in [
        "SELECT x::STRUCT(a INTEGER, b INTEGER) FROM t",
        "SELECT [x]::STRUCT(a INTEGER, b INTEGER)[] FROM t",
    ] {
        let error = conn.query(sql).unwrap_err().to_string();
        assert!(error.contains("Could not convert string 'x3' to INT32"), "{error}");
    }
}
