//! Aggregates in a subquery over nothing but columns of the query around it are aggregates of that query, also over fields of
//! its columns.

use pintaildb::{Connection, Database};

fn run(conn: &mut Connection, sql: &str) {
    conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn check(cases: &[(&str, &str)]) {
    check_on(
        &[
            "CREATE TABLE t AS SELECT * FROM (VALUES ({'a': 1, 'n': {'b': 5}}, 2), ({'a': 2, 'n': {'b': 6}}, 3), \
             ({'a': 2, 'n': {'b': 7}}, 4)) v(m, x)",
            "CREATE TABLE u AS SELECT * FROM (VALUES ({'a': 50}, 7), ({'a': 51}, 8)) v(m, z)",
            "CREATE TABLE one AS SELECT 10 AS q, {'c': 100} AS o",
            "CREATE TABLE un AS SELECT * FROM (VALUES (union_value(num := 1), 1), (union_value(num := 5), 2)) v(v, x)",
            "CREATE TABLE maps AS SELECT unnest([MAP {'k': 3}, MAP {'k': 4}]) AS v",
        ],
        cases,
    );
}

/// Checks the rows of each query, with and without the optimizer: values with `|` between, rows with a space.
fn check_on(setup: &[&str], cases: &[(&str, &str)]) {
    for optimizer in ["enable_optimizer", "disable_optimizer"] {
        let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
        run(&mut conn, &format!("PRAGMA {optimizer}"));
        for sql in setup {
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

const SAME_NAMES: &[&str] = &[
    "CREATE TABLE t AS SELECT unnest([2, 3, 4]) AS x",
    "CREATE TABLE u AS SELECT unnest([10, 20]) AS x",
    "CREATE TABLE s AS SELECT {'a': x} AS m, x % 2 AS g FROM t",
    "CREATE TABLE v AS SELECT {'a': x} AS m FROM u",
    "CREATE MACRO total(c) AS sum(c)",
    "CREATE MACRO twice(c) AS (SELECT sum(c) + (SELECT sum(x) FROM u))",
    "CREATE VIEW w AS SELECT (SELECT sum(x) + (SELECT sum(x) FROM u)) AS a FROM t",
];

/// The same text can be an aggregate of the outer query in one place and of the subquery in another.
#[test]
fn with_the_text_of_an_aggregate_of_the_subquery() {
    check_on(
        SAME_NAMES,
        &[
            (
                "SELECT (SELECT sum(x) + (SELECT sum(x) FROM t r WHERE r.x = 2)) FROM t",
                "11",
            ),
            ("SELECT (SELECT sum(x) + (SELECT sum(x) FROM u)) FROM t", "39"),
            ("SELECT (SELECT (SELECT sum(x) FROM u) + sum(x)) FROM t", "39"),
            ("SELECT (SELECT sum(t.x) + (SELECT sum(x) FROM u)) FROM t", "39"),
            ("SELECT sum(x), (SELECT sum(x) FROM u) FROM t", "9|30"),
            ("SELECT * FROM w", "39"),
            ("SELECT twice(x) FROM t", "39"),
            (
                "SELECT x, (SELECT sum(x) + sum(t.x) FROM u) FROM t GROUP BY x ORDER BY x",
                "2|32 3|33 4|34",
            ),
            (
                "SELECT (SELECT sum(x) + (SELECT count(*) FROM u WHERE x > sum(t.x))) FROM t",
                "11",
            ),
            ("SELECT (sum(x), 1) IN (SELECT sum(x) - 21, 1 FROM u) FROM t", "true"),
            ("SELECT (SELECT sum(x) + (SELECT sum(x))) FROM t", "18"),
            ("SELECT (SELECT sum(x) + (SELECT (SELECT sum(x) FROM u))) FROM t", "39"),
            ("SELECT (SELECT sum(m.a) + (SELECT sum(m.a) FROM v)) FROM s", "39"),
            (
                "SELECT (SELECT sum(x) + (SELECT y FROM (SELECT sum(x) AS y FROM u) d)) FROM t",
                "39",
            ),
            (
                "SELECT (SELECT sum(x) + y FROM (SELECT sum(x) AS y FROM u) d) FROM t",
                "39",
            ),
            (
                "SELECT (WITH c AS (SELECT sum(x) AS y FROM u) SELECT sum(x) + (SELECT y FROM c)) FROM t",
                "39",
            ),
            (
                "SELECT (SELECT sum(x) + (SELECT 1 FROM u HAVING sum(x) = 30)) FROM t",
                "10",
            ),
            (
                "SELECT (SELECT sum(x) + (SELECT count(*) FROM u GROUP BY x ORDER BY sum(x) DESC LIMIT 1)) FROM t",
                "10",
            ),
            (
                "SELECT (SELECT sum(x) + (SELECT x FROM u GROUP BY x ORDER BY sum(x) DESC LIMIT 1)) FROM t",
                "29",
            ),
            (
                "SELECT g, (SELECT sum(m.a) + (SELECT sum(m.a) FROM v)) FROM s GROUP BY g ORDER BY g",
                "0|36 1|33",
            ),
            (
                "SELECT 1 FROM t HAVING (SELECT sum(x) + (SELECT sum(x) FROM u)) = 39",
                "1",
            ),
            (
                "SELECT g FROM s GROUP BY g ORDER BY (SELECT sum(m.a) * (SELECT sum(m.a) FROM v)) DESC",
                "0 1",
            ),
            (
                "SELECT (SELECT sum(x) + (SELECT sum(x) FILTER (x > 10) FROM u)) FROM t",
                "29",
            ),
            (
                "SELECT (SELECT sum(x) + (SELECT sum(x) FROM u UNION ALL SELECT sum(x) FROM u WHERE false LIMIT 1)) FROM t",
                "39",
            ),
            (
                "SELECT (SELECT sum(list_sum(list_transform([1, 2], lambda x: x)))) FROM t",
                "3 3 3",
            ),
            ("SELECT sum(x) AS s, (SELECT s) FROM t", "9|9"),
            ("SELECT sum(x) AS s, (SELECT s + sum(x)) FROM t", "9|18"),
            ("SELECT sum(x) AS s, (SELECT s + sum(x) FROM u) FROM t", "9|39"),
            ("SELECT sum(x) AS s FROM t ORDER BY (SELECT s)", "9"),
            ("SELECT (SELECT y FROM (SELECT sum(t.x) AS y) d) FROM t", "9"),
            ("SELECT (SELECT total(x) + (SELECT total(x) FROM u)) FROM t", "39"),
            ("SELECT (SELECT sum(x) FROM (SELECT sum(x)) d) FROM t", "9"),
            (
                "SELECT (SELECT sum(x) + (SELECT sum(x) + (SELECT sum(x) FROM t r WHERE r.x = 2) FROM u)) FROM t",
                "41",
            ),
            ("SELECT (SELECT sum(x) + (SELECT (SELECT sum(x)) FROM u)) FROM t", "39"),
            (
                "SELECT (SELECT sum(x) + (SELECT (SELECT sum(x) + sum(t.x)) FROM u)) FROM t",
                "48",
            ),
            (
                "SELECT (SELECT sum(t.x) + (SELECT (SELECT sum(u.x) + sum(t.x)) FROM u)) FROM t",
                "48",
            ),
            ("SELECT (SELECT sum(x) + sum(X) + sum(t.x)) FROM t", "27"),
            ("SELECT (SELECT sum(x) AS \"a b\" ) FROM t", "9"),
            (
                "SELECT (SELECT d.\"sum(x)\" FROM (SELECT sum(x) FROM u) d) FROM t",
                "30 30 30",
            ),
            ("SELECT (SELECT sum(x) WHERE sum(x) > 3) FROM t", "9"),
            ("SELECT (SELECT sum(x) + count(*) FROM u) FROM t", "32 32 32"),
            ("SELECT (SELECT max(x + sum(t.x)) FROM u) FROM t", "29"),
            (
                "SELECT (SELECT x + sum(t.x) FROM u GROUP BY x ORDER BY sum(t.x), x LIMIT 1) FROM t",
                "19",
            ),
            (
                "SELECT (SELECT x FROM u GROUP BY x HAVING sum(t.x) = 9 AND sum(x) = 20) FROM t",
                "20",
            ),
            (
                "SELECT g, (SELECT GROUPING(g) + (SELECT GROUPING(g) FROM (SELECT 1 AS g) z GROUP BY ROLLUP (g) ORDER BY 1 DESC LIMIT 1)) FROM s GROUP BY ROLLUP (g) ORDER BY 1 NULLS LAST",
                "0|1 1|1 NULL|2",
            ),
            (
                "SELECT x % 2 AS k, (SELECT sum(x) + (SELECT sum(x) FROM u)) FROM t GROUP BY x % 2 ORDER BY 1",
                "0|36 1|33",
            ),
            (
                "SELECT x % 2 AS k, (SELECT sum(x) + x % 2) FROM t GROUP BY x % 2 ORDER BY 1",
                "0|6 1|4",
            ),
            (
                "SELECT x % 2 AS k FROM t GROUP BY x % 2 HAVING (SELECT sum(x) + x % 2 + (SELECT sum(x) FROM u)) = 34",
                "1",
            ),
            (
                "SELECT x % 2 AS k FROM t GROUP BY x % 2 HAVING (SELECT sum(x) + (SELECT sum(t.x) + sum(x) FROM u)) = 36",
                "1",
            ),
            (
                "SELECT g FROM s GROUP BY g HAVING (SELECT (SELECT sum(m.a) FROM v) + sum(m.a)) = 33",
                "1",
            ),
            ("SELECT x FROM t WHERE x IN (SELECT sum(x) / 10 FROM u)", "3"),
            (
                "SELECT sum(x) IN (SELECT sum(x) - 21 + sum(t.x) - 9 FROM u) FROM t",
                "true",
            ),
            (
                "SELECT sum(x) FROM t HAVING EXISTS (SELECT 1 FROM u HAVING sum(t.x) = 9 AND sum(x) = 30)",
                "9",
            ),
            (
                "SELECT (SELECT string_agg(x, ',' ORDER BY x DESC) || (SELECT string_agg(x, ',' ORDER BY x DESC) FROM u)) FROM t",
                "4,3,220,10",
            ),
            ("SELECT (SELECT sum(x) + q.y FROM (VALUES (1)) q(y)) FROM t", "10"),
            (
                "SELECT (SELECT sum(x) FROM t a JOIN u b USING (x)) FROM t",
                "NULL NULL NULL",
            ),
            (
                "SELECT (SELECT sum(x) + (SELECT sum(x) FROM u a JOIN u b USING (x))) FROM t",
                "39",
            ),
        ],
    );
}

/// A FILTER can have a subquery of its own.
#[test]
fn with_a_subquery_in_the_filter() {
    check_on(
        SAME_NAMES,
        &[
            ("SELECT (SELECT sum(x) FILTER (x > (SELECT min(x) FROM t))) FROM t", "7"),
            ("SELECT (SELECT sum(x) FILTER (x > (SELECT 2))) FROM t", "7"),
            ("SELECT sum(x) FILTER (x > (SELECT 2)) FROM t", "7"),
            (
                "SELECT (SELECT sum(x) FILTER (x > (SELECT min(x) FROM u) - 8)) FROM t",
                "7",
            ),
            (
                "SELECT x % 2 AS k, (SELECT sum(x) FILTER (x > (SELECT 2))) FROM t GROUP BY k ORDER BY k",
                "0|4 1|3",
            ),
            (
                "SELECT 1 FROM t HAVING (SELECT sum(x) FILTER (x > (SELECT 2))) = 7",
                "1",
            ),
            (
                "SELECT (SELECT sum(x) FILTER (x > (SELECT 2)) + (SELECT sum(x) FILTER (x > (SELECT 10)) FROM u)) FROM t",
                "27",
            ),
        ],
    );
}

/// In derived tables, CTEs and joins of the subquery.
#[test]
fn in_the_from_clause_of_the_subquery() {
    check_on(
        &[
            "CREATE TABLE t AS SELECT unnest([2, 3, 4]) AS x",
            "CREATE TABLE u AS SELECT unnest([10, 20]) AS y",
        ],
        &[
            (
                "SELECT (SELECT d.z FROM u, LATERAL (SELECT sum(t.x) AS z) d LIMIT 1) FROM t",
                "9",
            ),
            (
                "SELECT (SELECT max(d.z) FROM u JOIN LATERAL (SELECT sum(t.x) + (SELECT sum(y) FROM u) + y AS z) d ON true) FROM t",
                "59",
            ),
            ("SELECT (WITH c AS (SELECT sum(t.x) AS z) SELECT z FROM c) FROM t", "9"),
            (
                "SELECT (WITH c AS MATERIALIZED (SELECT sum(t.x) AS z) SELECT a.z + b.z FROM c a, c b) FROM t",
                "18",
            ),
            ("SELECT (SELECT sum(t.x) UNION ALL SELECT sum(t.x) LIMIT 1) FROM t", "9"),
            (
                "SELECT (SELECT z FROM (SELECT sum(x) + (SELECT sum(x) FROM (SELECT 5 AS x)) AS z) d) FROM t",
                "14",
            ),
            ("SELECT (SELECT unnest([sum(t.x)])) FROM t", "9"),
            ("SELECT (SELECT * FROM unnest([sum(t.x)])) FROM t", "9"),
            ("SELECT (SELECT * FROM (VALUES (sum(t.x))) d) FROM t", "9"),
        ],
    );
}

#[test]
fn errors() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in SAME_NAMES {
        run(&mut conn, sql);
    }
    for (sql, expected) in [
        (
            "SELECT * FROM t, LATERAL (SELECT sum(t.x)) d",
            "LATERAL join cannot contain aggregates",
        ),
        (
            "SELECT * FROM t, LATERAL (SELECT (SELECT sum(t.x))) d",
            "LATERAL join cannot contain aggregates",
        ),
        (
            "SELECT sum(x) AS s FROM t HAVING (SELECT s) > 3",
            "Having clause cannot reference alias",
        ),
        (
            "SELECT sum(x) AS s FROM t HAVING (SELECT s + sum(t.x)) > 3",
            "Having clause cannot reference alias",
        ),
        (
            "SELECT (SELECT sum(x) + (SELECT sum(t.x) FROM u)) FROM t",
            "More than one row returned by a subquery",
        ),
    ] {
        let error = conn.query(sql).err().unwrap_or_else(|| panic!("{sql}: no error"));
        assert!(error.to_string().contains(expected), "{sql}: {error}");
    }
}
