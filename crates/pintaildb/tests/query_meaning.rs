//! What a query means: repeated terms of GROUP BY, WITH in parentheses, prefix operators, simple CASE.

mod common;

use pintaildb::{Connection, Database};

/// Runs `test` on a database in memory and on one in a file, each with and without the optimizer.
fn each_way(test: impl Fn(&mut Connection)) {
    for (at, optimizer) in ["enable_optimizer", "disable_optimizer"].iter().enumerate() {
        let mut memory = Database::open_in_memory().unwrap().connect().unwrap();
        run(&mut memory, &format!("PRAGMA {optimizer}"));
        test(&mut memory);
        let name = std::thread::current().name().unwrap_or("test").to_string();
        let path = common::directory("query_meaning_").join(format!("{name}_{at}.db"));
        let mut file = Database::open(&path, Default::default()).unwrap().connect().unwrap();
        run(&mut file, &format!("PRAGMA {optimizer}"));
        test(&mut file);
    }
}

fn run(conn: &mut Connection, sql: &str) {
    conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// The first value of the result as text.
fn one(conn: &mut Connection, sql: &str) -> String {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

/// All rows of a query, in their order, as the text of one list of rows.
fn rows(conn: &mut Connection, query: &str) -> String {
    one(conn, &format!("SELECT list(q)::VARCHAR FROM ({query}) q"))
}

#[test]
fn group_by_terms_that_repeat_an_earlier_one() {
    each_way(|conn| {
        run(conn, "CREATE TABLE t AS SELECT range AS a FROM range(5)");
        let expected = "[{'x': 0, 'y': 100, 'c': 3}, {'x': 1, 'y': 101, 'c': 2}]";
        for groups in ["1, x", "x, 1", "1, a % 2", "x, x"] {
            let sql = format!("SELECT a % 2 AS x, x + 100 AS y, count(*) AS c FROM t GROUP BY {groups} ORDER BY 1");
            assert_eq!(rows(conn, &sql), expected, "{sql}");
        }
        // an alias that is the number of an entry
        let sql = "SELECT a % 2 AS x, a % 3 AS \"0\", count(*) AS c FROM t GROUP BY \"0\", 1 ORDER BY ALL";
        assert_eq!(
            rows(conn, sql),
            "[{'x': 0, '0': 0, 'c': 1}, {'x': 0, '0': 1, 'c': 1}, {'x': 0, '0': 2, 'c': 1}, {'x': 1, '0': 0, 'c': 1}, \
         {'x': 1, '0': 1, 'c': 1}]"
        );
        let sql = "SELECT a % 2 AS x, count(*) AS c FROM t GROUP BY GROUPING SETS ((1), (x)) ORDER BY ALL";
        assert_eq!(
            rows(conn, sql),
            "[{'x': 0, 'c': 3}, {'x': 0, 'c': 3}, {'x': 1, 'c': 2}, {'x': 1, 'c': 2}]"
        );
    });
}

#[test]
fn a_repeated_expression_is_the_last_group_with_it() {
    each_way(|conn| {
        run(conn, "CREATE TABLE t AS SELECT range AS a FROM range(5)");
        let sql = "SELECT a % 2 AS x, a % 2 AS y, count(*) AS c FROM t GROUP BY GROUPING SETS ((x), (y), (a % 2)) ORDER BY ALL";
        assert_eq!(
            rows(
                conn,
                &format!("SELECT concat_ws(' ', coalesce(x, -1), coalesce(y, -1), c) AS r FROM ({sql})")
            ),
            "[{'r': 0 -1 3}, {'r': 1 -1 2}, {'r': -1 0 3}, {'r': -1 0 3}, {'r': -1 1 2}, {'r': -1 1 2}]"
        );
    });
}

#[test]
fn each_empty_grouping_set_gives_a_row() {
    each_way(|conn| {
        run(conn, "CREATE TABLE t AS SELECT range AS a FROM range(5)");
        for from in ["", "FROM t", "FROM t WHERE a < 0"] {
            for (sets, count) in [("()", "1"), ("(), ()", "2"), ("(), (), ()", "3")] {
                let sql = format!("SELECT count(*) FROM (SELECT 42 {from} GROUP BY GROUPING SETS ({sets}))");
                assert_eq!(one(conn, &sql), count, "{sql}");
            }
        }
        assert_eq!(
            rows(conn, "SELECT 42 AS v GROUP BY GROUPING SETS ((), ())"),
            "[{'v': 42}, {'v': 42}]"
        );
    });
}

#[test]
fn a_with_clause_in_parentheses_is_a_scope_of_its_own() {
    each_way(|conn| {
        for (sql, value) in [
            (
                "WITH c AS (SELECT 1 AS x) (WITH c AS (SELECT 2 AS x) SELECT x FROM c)",
                "2",
            ),
            (
                "WITH a AS (SELECT 1 AS x) (WITH b AS (SELECT x + 1 AS y FROM a) SELECT y FROM b)",
                "2",
            ),
            (
                "WITH c AS (SELECT 1 AS x) (WITH d AS (SELECT 2 AS x) SELECT x FROM c)",
                "1",
            ),
            (
                "WITH c AS (SELECT 1 AS x) (WITH c AS (SELECT 2 AS x) (WITH c AS (SELECT 3 AS x) SELECT x FROM c))",
                "3",
            ),
            (
                "WITH c AS (SELECT 1 AS x) (WITH c AS (SELECT 2 AS x) SELECT x FROM c LIMIT 1) ORDER BY 1 LIMIT 1",
                "2",
            ),
            ("WITH c AS (SELECT 1 AS x) (SELECT x FROM c)", "1"),
        ] {
            assert_eq!(one(conn, sql), value, "{sql}");
        }
    });
}

#[test]
fn prefix_operators_and_lists_of_predicates() {
    each_way(|conn| {
        for (expression, value) in [
            ("5 + ~ 2 & 12", "0"),
            ("5 - ~ 2 + 100", "108"),
            ("5 + ~ 2 * 10", "-16"),
            ("- ~ 2 & 12", "0"),
            ("- @ -5 + 1", "-4"),
            ("2 * - @ -3 + 1", "-4"),
            ("~ - ~ 1", "-3"),
            ("- 5 + 1", "-4"),
            ("- @ 1 + 2", "-3"),
            ("@ -5 - 3", "8"),
            ("~1::INT", "-2"),
            ("NOT ~1 = 2", "true"),
            ("- 2 ^ 2", "4.0"),
            ("2 - - 3", "5"),
            ("~ 5 % 3", "-3"),
            ("false IN (1 IN (SELECT 2))", "true"),
            ("2 IN (SELECT 2)", "true"),
            ("true IN (EXISTS (SELECT 1))", "true"),
        ] {
            assert_eq!(one(conn, &format!("SELECT {expression}")), value, "{expression}");
        }
    });
}

#[test]
fn a_simple_case_evaluates_its_operand_once() {
    each_way(|conn| {
        run(conn, "CREATE SEQUENCE s");
        // each row takes one number, so every remainder comes once
        let sql = "SELECT list(x ORDER BY x)::VARCHAR FROM (SELECT CASE nextval('s') % 4 WHEN 1 THEN 10 WHEN 2 THEN 20
               WHEN 3 THEN 30 WHEN 0 THEN 40 ELSE -1 END AS x FROM range(4))";
        assert_eq!(one(conn, sql), "[10, 20, 30, 40]");
        assert_eq!(one(conn, "SELECT currval('s')"), "4");
        let sql =
            "SELECT count(*) FROM (SELECT CASE floor(random() * 3) WHEN 0, 1 THEN i WHEN 2 THEN i ELSE NULL END AS x
               FROM range(10000) t(i)) WHERE x IS NULL";
        assert_eq!(one(conn, sql), "0");
        // the conditions of a searched CASE are evaluated each
        run(conn, "CREATE SEQUENCE w");
        let sql = "SELECT CASE WHEN nextval('w') = 2 THEN 'a' WHEN nextval('w') = 2 THEN 'b' END";
        assert_eq!(one(conn, sql), "b");
    });
}

/// A view, its text as SQL made into another view, and both after the database is opened again.
#[test]
fn views_mean_the_same_when_written_out_and_opened_again() {
    let path = common::directory("query_meaning_").join("views.db");
    let path = path.to_str().unwrap();
    let queries = [
        "SELECT 5 + ~ 2 & 12 AS a, 5 - ~ 2 + 100 AS b, 2 * - @ -3 + 1 AS c, - ~ 2 & 12 AS d, ~ - ~ 1 AS e",
        "SELECT false IN (1 IN (SELECT 2)) AS a, 2 IN (SELECT 2) AS b",
        "WITH c AS (SELECT 1 AS x) (WITH c AS (SELECT 2 AS x) SELECT x FROM c)",
        "SELECT a % 2 AS x, x + 100 AS y, count(*) AS c FROM t GROUP BY 1, x ORDER BY 1",
        "SELECT a % 2 AS x, a % 3 AS \"0\", count(*) AS c FROM t GROUP BY \"0\", 1 ORDER BY ALL",
        "SELECT 42 AS v GROUP BY GROUPING SETS ((), ())",
        "SELECT CASE a WHEN 0, 1 THEN 'few' WHEN > 3 THEN 'many' ELSE 'some' END AS x FROM t ORDER BY a",
    ];
    let mut expected = Vec::new();
    {
        let mut conn = Database::open(path, Default::default()).unwrap().connect().unwrap();
        run(&mut conn, "CREATE TABLE t AS SELECT range AS a FROM range(5)");
        for (i, query) in queries.iter().enumerate() {
            expected.push(rows(&mut conn, query));
            run(&mut conn, &format!("CREATE VIEW v{i} AS {query}"));
            let sql = one(
                &mut conn,
                &format!("SELECT sql FROM pintaildb_views() WHERE view_name = 'v{i}'"),
            );
            run(&mut conn, &sql.replacen(&format!("v{i}"), &format!("w{i}"), 1));
        }
        run(&mut conn, "CHECKPOINT");
    }
    let mut conn = Database::open(path, Default::default()).unwrap().connect().unwrap();
    for (i, expected) in expected.iter().enumerate() {
        for view in ["v", "w"] {
            assert_eq!(
                &rows(&mut conn, &format!("FROM {view}{i}")),
                expected,
                "{view}: {}",
                queries[i]
            );
        }
    }
}

#[test]
fn a_case_is_the_same_however_it_is_written() {
    each_way(|conn| {
        run(
            conn,
            "CREATE TABLE t AS SELECT range % 3 AS a, range AS b FROM range(9)",
        );
        let (simple, searched) = ("CASE a WHEN 1 THEN 2 END", "CASE WHEN a = 1 THEN 2 END");
        for (x, y) in [(simple, searched), (searched, simple), (simple, simple)] {
            let sql = format!("SELECT {x} AS x, count(*) AS c FROM t GROUP BY {y} ORDER BY {x} NULLS LAST");
            assert_eq!(rows(conn, &sql), "[{'x': 2, 'c': 3}, {'x': NULL, 'c': 6}]", "{sql}");
            let sql = format!("SELECT DISTINCT ON ({x}) {y} AS x FROM t ORDER BY {y} NULLS LAST");
            assert_eq!(rows(conn, &sql), "[{'x': 2}, {'x': NULL}]", "{sql}");
            let sql = format!("SELECT DISTINCT {x} AS x FROM t ORDER BY {y} NULLS LAST");
            assert_eq!(rows(conn, &sql), "[{'x': 2}, {'x': NULL}]", "{sql}");
            let sql = format!("SELECT count(*) FROM t GROUP BY {x}, {y} HAVING {y} IS NULL");
            assert_eq!(one(conn, &sql), "6", "{sql}");
        }
    });
}

/// Where the operand can't be shared, the rest of the query is as before: one row, and no aggregate too many.
#[test]
fn a_volatile_case_with_aggregates_parameters_and_lambdas() {
    each_way(|conn| {
        run(
            conn,
            "CREATE TABLE t AS SELECT range % 2 AS a, range AS b FROM range(4)",
        );
        let case = "CASE floor(random() * 2) WHEN 0 THEN sum(b) WHEN 1 THEN sum(b) ELSE 0 END";
        assert_eq!(
            rows(conn, &format!("SELECT {case} IS NOT NULL AS x FROM t")),
            "[{'x': true}]"
        );
        let sql = format!("SELECT a, {case} IS NOT NULL AS x FROM t GROUP BY a ORDER BY a");
        assert_eq!(rows(conn, &sql), "[{'a': 0, 'x': true}, {'a': 1, 'x': true}]");
        let plan = conn.query(&format!("EXPLAIN SELECT {case} FROM t")).unwrap();
        let plan = plan.try_value(1, 0).unwrap().try_to_string().unwrap();
        assert_eq!(plan.matches("(b)").count(), 1, "{plan}");
        run(
            conn,
            "PREPARE p AS SELECT CASE floor(random() * $1) WHEN 0 THEN $2 WHEN 1 THEN $2 ELSE 'none' END",
        );
        assert_eq!(one(conn, "EXECUTE p(2, 'one')"), "one");
        let sql =
            "SELECT list_transform([10, 20], lambda n: CASE floor(random() * 2) WHEN 0 THEN n + 1 WHEN 1 THEN n + 1
                   END)::VARCHAR";
        assert_eq!(one(conn, sql), "[11, 21]");
        // a column with the name the operand would have
        let sql = "SELECT CASE floor(random() * 2) WHEN 0 THEN __case_operand WHEN 1 THEN __case_operand END
                   FROM (SELECT 7 AS __case_operand)";
        assert_eq!(one(conn, sql), "7");
    });
}

#[test]
fn a_with_clause_in_parentheses_with_order_limit_union_and_recursion() {
    each_way(|conn| {
        for (sql, expected) in [
            (
                "WITH c AS (SELECT 1 AS x UNION ALL SELECT 5)
                 (WITH d AS (SELECT x + 1 AS y FROM c) SELECT y FROM d ORDER BY y DESC LIMIT 1)",
                "[{'y': 6}]",
            ),
            (
                "WITH c AS (SELECT 1 AS x) (WITH c AS (SELECT unnest([3, 1, 2]) AS x)
                 SELECT x FROM c ORDER BY x LIMIT 2 OFFSET 1) ORDER BY x DESC LIMIT 1",
                "[{'x': 3}]",
            ),
            (
                "WITH c AS (SELECT 1 AS x) (WITH c AS (SELECT 2 AS x) SELECT x FROM c)
                 UNION ALL (WITH c AS (SELECT 3 AS x) SELECT x FROM c) ORDER BY x",
                "[{'x': 2}, {'x': 3}]",
            ),
            (
                "WITH c AS (SELECT 1 AS x) SELECT * FROM c UNION ALL (WITH c AS (SELECT 2 AS x) SELECT x FROM c) ORDER BY 1",
                "[{'x': 1}, {'x': 2}]",
            ),
            (
                "WITH c AS (SELECT 3 AS n) (WITH RECURSIVE r AS (SELECT 1 AS i UNION ALL SELECT i + 1 FROM r, c WHERE i < n)
                 SELECT count(*) AS k FROM r)",
                "[{'k': 3}]",
            ),
        ] {
            assert_eq!(rows(conn, sql), expected, "{sql}");
        }
    });
}
