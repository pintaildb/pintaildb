//! Aggregates in a subquery over nothing but columns of the query around it are aggregates of that query, also over fields of
//! its columns.

use pintaildb::{Connection, Database};

fn run(conn: &mut Connection, sql: &str) {
    conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// Checks the rows of each query, with and without the optimizer: values with `|` between, rows with a space.
fn check(cases: &[(&str, &str)]) {
    for optimizer in ["enable_optimizer", "disable_optimizer"] {
        let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
        run(&mut conn, &format!("PRAGMA {optimizer}"));
        for sql in [
            "CREATE TABLE t AS SELECT * FROM (VALUES ({'a': 1, 'n': {'b': 5}}, 2), ({'a': 2, 'n': {'b': 6}}, 3), \
             ({'a': 2, 'n': {'b': 7}}, 4)) v(m, x)",
            "CREATE TABLE u AS SELECT * FROM (VALUES ({'a': 50}, 7), ({'a': 51}, 8)) v(m, z)",
            "CREATE TABLE one AS SELECT 10 AS q, {'c': 100} AS o",
            "CREATE TABLE un AS SELECT * FROM (VALUES (union_value(num := 1), 1), (union_value(num := 5), 2)) v(v, x)",
            "CREATE TABLE maps AS SELECT unnest([MAP {'k': 3}, MAP {'k': 4}]) AS v",
        ] {
            run(&mut conn, sql);
        }
        for (sql, expected) in cases {
            let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            let rows: Vec<String> = (0..result.row_count())
                .map(|row| {
                    let values: Vec<String> = (0..result.column_count())
                        .map(|column| result.try_value(column, row).unwrap().try_to_string().unwrap())
                        .collect();
                    values.join("|")
                })
                .collect();
            assert_eq!(rows.join(" "), *expected, "{sql} ({optimizer})");
        }
    }
}

#[test]
fn over_fields_of_the_outer_query() {
    check(&[
        ("SELECT (SELECT sum(m.a)) FROM t", "5"),
        ("SELECT (SELECT sum(main.t.m.a)) FROM t", "5"),
        ("SELECT (SELECT sum(t.m.a) FROM one) FROM t", "5"),
        ("SELECT (SELECT avg(m.n.b)) FROM t", "6.0"),
        ("SELECT (SELECT count(m.a)) FROM t", "3"),
        ("SELECT (SELECT max(m.a) - min(m.a)) FROM t", "1"),
        ("SELECT (SELECT sum(m.a) + sum(x)) FROM t", "14"),
        ("SELECT (SELECT (SELECT sum(m.a) FROM one) FROM one) FROM t", "5"),
        ("SELECT (SELECT max((SELECT sum(m.a) FROM one)) FROM one) FROM t", "5"),
        ("SELECT (SELECT sum(m.a)) FROM t WHERE m.a = 2", "4"),
        ("SELECT (SELECT sum(m.a)) FROM t FULL JOIN t AS r USING (m)", "5"),
        // fields of a UNION and of a MAP
        ("SELECT (SELECT sum(v.num)) FROM un", "6"),
        ("SELECT (SELECT sum(v.k)) FROM maps", "7"),
        // with GROUP BY, in the other clauses, and beside an aggregate
        (
            "SELECT x > 2 AS g, (SELECT sum(m.a)) FROM t GROUP BY g ORDER BY 1",
            "false|1 true|4",
        ),
        (
            "SELECT x > 2 AS g FROM t GROUP BY g HAVING (SELECT sum(m.a)) = 4",
            "true",
        ),
        (
            "SELECT x > 2 AS g FROM t GROUP BY g ORDER BY (SELECT -sum(m.a))",
            "true false",
        ),
        (
            "SELECT m.a, (SELECT sum(m.a)) FROM t GROUP BY m.a ORDER BY 1",
            "1|1 2|4",
        ),
        ("SELECT count(*), (SELECT max(m.a)) FROM t", "3|2"),
    ]);
}

#[test]
fn with_filter_and_order_by() {
    check(&[
        ("SELECT (SELECT sum(m.a) FILTER (WHERE m.a > 1)) FROM t", "4"),
        ("SELECT (SELECT sum(x) FILTER (WHERE m.a > 1)) FROM t", "7"),
        ("SELECT (SELECT count(*) FILTER (WHERE m.a > 1)) FROM t", "2"),
        ("SELECT (SELECT count(*) FILTER (WHERE x > 2) FROM one) FROM t", "2"),
        ("SELECT (SELECT list(m.a ORDER BY m.n.b DESC)) FROM t", "[2, 2, 1]"),
        ("SELECT (SELECT list(1 ORDER BY x)) FROM t", "[1, 1, 1]"),
        // a column of the subquery in one of them: the aggregate is the subquery's
        ("SELECT (SELECT sum(m.a) FILTER (WHERE q > 1) FROM one) FROM t", "1 2 2"),
        ("SELECT (SELECT sum(x) FILTER (WHERE q > 1) FROM one) FROM t", "2 3 4"),
        (
            "SELECT (SELECT sum(m.a) FILTER (WHERE o.c > 1) FROM one) FROM t",
            "1 2 2",
        ),
        (
            "SELECT (SELECT sum(z) FILTER (WHERE x > 2) FROM u) FROM t",
            "NULL 15 15",
        ),
        ("SELECT (SELECT list(m.a ORDER BY q) FROM one) FROM t", "[1] [2] [2]"),
        ("SELECT (SELECT list(x ORDER BY q) FROM one) FROM t", "[2] [3] [4]"),
        ("SELECT (SELECT list(q ORDER BY m.a) FROM one) FROM t", "[10] [10] [10]"),
    ]);
}

#[test]
fn over_columns_of_the_subquery() {
    check(&[
        ("SELECT (SELECT sum(m.a + q) FROM one) FROM t", "11 12 12"),
        ("SELECT (SELECT sum(m.a + o.c) FROM one) FROM t", "101 102 102"),
        ("SELECT (SELECT sum(o.c) FROM one) FROM t", "100 100 100"),
        ("SELECT (SELECT sum(m.a) FROM u) FROM t", "101 101 101"),
        ("SELECT (SELECT sum(m.a + t.m.a) FROM u) FROM t", "103 105 105"),
        ("SELECT (SELECT sum(c) FROM (SELECT m.a AS c)) FROM t", "1 2 2"),
        (
            "SELECT x FROM t WHERE m.a = (SELECT max(r.m.a) FROM t r WHERE r.x <> t.x) ORDER BY 1",
            "3 4",
        ),
    ]);
}
