//! Correlated subqueries of a query that groups by an expression: the group stands for the expression over the columns of
//! that query, not for the same expression over a column of the subquery's own.

mod common;

use pintaildb::{Connection, Database};

/// Runs `test` with and without the optimizer.
fn each_way(test: impl Fn(&mut Connection)) {
    for optimizer in ["enable_optimizer", "disable_optimizer"] {
        let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
        run(&mut conn, &format!("PRAGMA {optimizer}"));
        tables(&mut conn);
        test(&mut conn);
    }
}

fn run(conn: &mut Connection, sql: &str) {
    conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// `u` has columns with the names of those of `t`, `n` has none.
fn tables(conn: &mut Connection) {
    for sql in [
        "CREATE TABLE t AS SELECT * FROM (VALUES (DATE '2026-01-05', 2, 1), (DATE '2026-01-20', 3, 2), \
         (DATE '2026-02-03', 4, 3)) v(d, x, y)",
        "CREATE TABLE u AS SELECT * FROM (VALUES (DATE '2026-01-07', 3, 7), (DATE '2026-03-09', 9, 8), \
         (DATE '2026-01-30', 4, 9)) v(d, x, z)",
        "CREATE TABLE n AS SELECT * FROM (VALUES (1, 3), (2, 4), (3, 5)) v(q, w)",
    ] {
        run(conn, sql);
    }
}

/// The rows of a query: values with a comma between, rows with a space.
fn rows(conn: &mut Connection, sql: &str) -> String {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let rows: Vec<String> = (0..result.row_count())
        .map(|row| {
            let values: Vec<String> = (0..result.column_count())
                .map(|column| result.try_value(column, row).unwrap().try_to_string().unwrap())
                .collect();
            values.join(",")
        })
        .collect();
    rows.join(" ")
}

#[test]
fn an_expression_over_a_column_of_the_subquery() {
    each_way(|conn| {
        // the subquery, and its value for the groups 3, 4 and 5 of `t.x + 1`
        for (subquery, expected) in [
            ("(SELECT count(*) FROM u WHERE x + 1 = t.x + 1)", ["0", "1", "1"]),
            ("(SELECT sum(z) FROM u WHERE x + 1 = t.x + 1)", ["NULL", "7", "9"]),
            ("(SELECT max(x + 1) + (t.x + 1) FROM u)", ["13", "14", "15"]),
            (
                "EXISTS (SELECT 1 FROM u WHERE x + 1 = t.x + 1)",
                ["false", "true", "true"],
            ),
            (
                "t.x + 1 IN (SELECT x + 1 FROM u WHERE t.x + 1 > 0)",
                ["false", "true", "true"],
            ),
            (
                "t.x + 1 >= ALL (SELECT x + 1 FROM u WHERE z <> 8 AND t.x + 1 > 0)",
                ["false", "false", "true"],
            ),
            // subqueries in the subquery, in WHERE, FROM and WITH
            (
                "(SELECT (SELECT count(*) FROM u WHERE x + 1 = t.x + 1))",
                ["0", "1", "1"],
            ),
            ("(SELECT (SELECT max(x + 1) FROM u) + (x + 1))", ["13", "14", "15"]),
            (
                "(SELECT max((SELECT count(*) FROM u WHERE x + 1 = t.x + 1 AND q > 0)) FROM n)",
                ["0", "1", "1"],
            ),
            (
                "(SELECT count(*) FROM (SELECT * FROM u WHERE x + 1 = t.x + 1))",
                ["0", "1", "1"],
            ),
            (
                "(WITH c AS (SELECT * FROM u WHERE x + 1 = t.x + 1) SELECT count(*) FROM c)",
                ["0", "1", "1"],
            ),
            (
                "(SELECT sum(c) FROM n, LATERAL (SELECT count(*) AS c FROM u WHERE x + 1 = t.x + 1 AND z > q))",
                ["0", "3", "3"],
            ),
            (
                "(SELECT count(*) FROM u JOIN (SELECT w AS x FROM n) USING (x) WHERE x + 1 = t.x + 1)",
                ["0", "1", "1"],
            ),
            // a table of the name of the outer one, a lambda's parameter, an alias
            (
                "(SELECT (SELECT max(t.x + 1) FROM u t) + (t.x + 1))",
                ["13", "14", "15"],
            ),
            (
                "(SELECT list_transform([10], lambda x: x + 1)[1] + (x + 1))",
                ["14", "15", "16"],
            ),
            // the subquery has groups of its own
            (
                "(SELECT max(s) FROM (SELECT (SELECT (u.x + 1) + (t.x + 1)) AS s FROM u GROUP BY u.x + 1))",
                ["13", "14", "15"],
            ),
            // no column of its own: `x + 1` is the group
            ("(SELECT x + 1)", ["3", "4", "5"]),
            ("(SELECT (SELECT x + 1))", ["3", "4", "5"]),
            ("(SELECT count(*) FROM n WHERE w < x + 1)", ["0", "1", "2"]),
            ("(SELECT max(x + 1 + z) FROM (SELECT z FROM u))", ["12", "13", "14"]),
        ] {
            let [a, b, c] = expected;
            let sql = format!("SELECT sum(y) AS k, {subquery} FROM t GROUP BY t.x + 1 ORDER BY 1");
            assert_eq!(rows(conn, &sql), format!("1,{a} 2,{b} 3,{c}"), "{sql}");
            let sql = format!("SELECT sum(y) FROM t GROUP BY t.x + 1 HAVING {subquery} = '{b}' ORDER BY 1");
            let having: Vec<&str> = [("1", a), ("2", b), ("3", c)]
                .iter()
                .filter(|(_, value)| *value == b)
                .map(|(k, _)| *k)
                .collect();
            assert_eq!(rows(conn, &sql), having.join(" "), "{sql}");
        }
        for (sql, expected) in [
            (
                "SELECT sum(y) FROM t GROUP BY t.x + 1 ORDER BY (SELECT sum(z) FROM u WHERE x + 1 = t.x + 1) DESC NULLS LAST",
                "3 2 1",
            ),
            (
                "SELECT sum(y) FROM t GROUP BY t.x + 1 \
                 QUALIFY row_number() OVER (ORDER BY (SELECT count(*) FROM u WHERE x + 1 = t.x + 1), sum(y) DESC) = 2",
                "3",
            ),
            (
                "SELECT t.x + 1, (SELECT count(*) FROM u WHERE x + 1 = t.x + 1) FROM t \
                 GROUP BY GROUPING SETS ((t.x + 1), ()) ORDER BY 1 NULLS LAST",
                "3,0 4,1 5,1 NULL,0",
            ),
            // the group by its alias, also one that is the name of the column
            (
                "SELECT x + 1 AS k, (SELECT count(*) FROM u WHERE x + 1 = k) FROM t GROUP BY k ORDER BY 1",
                "3,0 4,1 5,1",
            ),
            (
                "SELECT t.x + 1 AS x, (SELECT count(*) FROM u WHERE x + 1 = t.x + 1) FROM t GROUP BY t.x + 1 ORDER BY 1",
                "3,0 4,1 5,1",
            ),
        ] {
            assert_eq!(rows(conn, sql), expected, "{sql}");
        }
    });
}

#[test]
fn groups_of_other_expressions() {
    each_way(|conn| {
        for (inner, outer, expected) in [
            ("month(d)", "month(t.d)", "3,2 3,0"),
            ("d.month()", "t.d.month()", "3,2 3,0"),
            ("month(u.d)", "month(t.d)", "3,2 3,0"),
            ("d::VARCHAR", "t.d::VARCHAR", "1,0 2,0 3,0"),
            (
                "CASE WHEN x > 2 THEN 'big' ELSE 'small' END",
                "CASE WHEN t.x > 2 THEN 'big' ELSE 'small' END",
                "1,0 5,3",
            ),
        ] {
            let sql = format!(
                "SELECT sum(y) AS k, (SELECT count(*) FROM u WHERE {inner} = {outer}) FROM t GROUP BY {outer} \
                 ORDER BY 1, 2 DESC"
            );
            assert_eq!(rows(conn, &sql), expected, "{sql}");
        }
    });
}

/// `month(d)` in the subquery is of `u`.
const REPORT: &str = "SELECT month(t.d) AS m, (SELECT count(*) FROM u WHERE month(d) = month(t.d)) AS c FROM t \
                      GROUP BY month(t.d)";

#[test]
fn in_statements_that_write() {
    each_way(|conn| {
        run(conn, &format!("CREATE TABLE report AS {REPORT}"));
        run(conn, &format!("INSERT INTO report {REPORT}"));
        assert_eq!(rows(conn, "FROM report ORDER BY ALL"), "1,2 1,2 2,0 2,0");
        let months = "SELECT month(t.d) FROM t GROUP BY month(t.d) \
                      HAVING EXISTS (SELECT 1 FROM u WHERE month(d) = month(t.d))";
        run(conn, "CREATE TABLE c AS FROM t");
        run(conn, &format!("UPDATE c SET y = 100 WHERE month(c.d) IN ({months})"));
        assert_eq!(rows(conn, "SELECT y FROM c ORDER BY y"), "3 100 100");
        run(conn, &format!("DELETE FROM c WHERE month(c.d) IN ({months})"));
        assert_eq!(rows(conn, "SELECT y FROM c"), "3");
    });
}

#[test]
fn in_views_macros_and_prepared_statements() {
    let path = common::directory("subquery_groups_").join("views.db");
    {
        let mut conn = Database::open(&path, Default::default()).unwrap().connect().unwrap();
        tables(&mut conn);
        run(&mut conn, &format!("CREATE VIEW v AS {REPORT}"));
        run(&mut conn, &format!("CREATE MACRO f() AS TABLE {REPORT}"));
        run(
            &mut conn,
            &format!("PREPARE p AS {REPORT} HAVING sum(y) > $1 ORDER BY 1"),
        );
        assert_eq!(rows(&mut conn, "EXECUTE p(0)"), "1,2 2,0");
    }
    let mut conn = Database::open(&path, Default::default()).unwrap().connect().unwrap();
    assert_eq!(rows(&mut conn, "FROM v ORDER BY 1"), "1,2 2,0");
    assert_eq!(rows(&mut conn, "FROM f() ORDER BY 1"), "1,2 2,0");
}
