//! What a query means: repeated terms of GROUP BY, fields of grouped structs, WITH in parentheses, prefix operators,
//! simple CASE, parameters of lambdas named like columns.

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

/// Rows with a struct `m` that has a struct in it, two of them with the same `m`.
fn table_with_struct(conn: &mut Connection) {
    run(
        conn,
        "CREATE TABLE t AS SELECT {'a': i, 'b': {'c': i * 10}} AS m, x FROM (VALUES (1, 1), (1, 1), (2, 3)) v(i, x)",
    );
}

#[test]
fn fields_of_a_grouped_struct() {
    each_way(|conn| {
        let sql = "SELECT m.a, sum(x) AS s FROM (SELECT {'a': 1} AS m, 2 AS x) GROUP BY m";
        assert_eq!(rows(conn, sql), "[{'a': 1, 's': 2}]");
        assert_eq!(one(conn, "SELECT abs(m.a) FROM (SELECT {'a': 1} AS m) GROUP BY m"), "1");

        table_with_struct(conn);
        let fields = "[{'r': 1, 's': 2}, {'r': 2, 's': 3}]";
        let nested = "[{'r': 10, 's': 2}, {'r': 20, 's': 3}]";
        for (field, group, expected) in [
            ("m.a", "m", fields),
            ("m.a", "t.m", fields),
            ("t.m.a", "m", fields),
            ("main.t.m.a", "m", fields),
            ("M.a", "m", fields),
            ("m['a']", "m", fields),
            ("struct_extract(m, 'a')", "m", fields),
            ("m.a", "ALL", fields),
            // a field as the group, written another way
            ("m.a", "t.m.a", fields),
            ("t.m.a", "m.a", fields),
            // fields of fields
            ("m.b.c", "m", nested),
            ("m.b.c", "m.b", nested),
            ("t.m.b.c", "m.b", nested),
            ("m.b.c", "t.m.b", nested),
            ("m.b.c", "m.b.c", nested),
            ("m.b.c", "m, m.b", nested),
        ] {
            let sql = format!("SELECT {field} AS r, sum(x) AS s FROM t GROUP BY {group} ORDER BY 1");
            assert_eq!(rows(conn, &sql), expected, "{sql}");
        }
        // the group named by an alias of the struct
        let sql = "SELECT m AS k, m.a AS r, sum(x) AS s FROM t GROUP BY k ORDER BY 2";
        assert_eq!(rows(conn, &format!("SELECT r, s FROM ({sql})")), fields);
        let sql = "SELECT m.*, sum(x) AS s FROM t GROUP BY m ORDER BY 1";
        assert_eq!(
            rows(conn, sql),
            "[{'a': 1, 'b': {'c': 10}, 's': 2}, {'a': 2, 'b': {'c': 20}, 's': 3}]"
        );
        // the columns are named as without the group
        let sql = "SELECT column_name FROM (DESCRIBE SELECT m.a, m.b.c, abs(m.a) FROM t GROUP BY m)";
        assert_eq!(
            rows(conn, sql),
            "[{'column_name': a}, {'column_name': c}, {'column_name': 'abs(m.a)'}]"
        );
        run(conn, "CREATE VIEW v AS SELECT m.a AS r, sum(x) AS s FROM t GROUP BY m");
        assert_eq!(rows(conn, "FROM v ORDER BY 1"), fields);
    });
}

#[test]
fn fields_of_a_grouped_struct_in_other_clauses() {
    each_way(|conn| {
        table_with_struct(conn);
        for (sql, expected) in [
            ("SELECT sum(x) AS s FROM t GROUP BY m HAVING m.a = 1", "[{'s': 2}]"),
            ("SELECT sum(x) AS s FROM t GROUP BY m.b HAVING m.b.c > 10", "[{'s': 3}]"),
            // the column, not the alias of that name
            (
                "SELECT {'a': 7} AS m, sum(x) AS s FROM t GROUP BY t.m HAVING m.a = 1",
                "[{'m': {'a': 7}, 's': 2}]",
            ),
            (
                "SELECT sum(x) AS s FROM t GROUP BY m ORDER BY m.a DESC",
                "[{'s': 3}, {'s': 2}]",
            ),
            (
                "SELECT sum(x) AS s FROM t GROUP BY m ORDER BY t.m.b.c DESC",
                "[{'s': 3}, {'s': 2}]",
            ),
            (
                "SELECT DISTINCT ON (m.a) sum(x) AS s FROM t GROUP BY m ORDER BY m.a",
                "[{'s': 2}, {'s': 3}]",
            ),
            (
                "SELECT m.a, sum(sum(x)) OVER (ORDER BY m.a) AS s FROM t GROUP BY m ORDER BY 1",
                "[{'a': 1, 's': 2}, {'a': 2, 's': 5}]",
            ),
            (
                "SELECT sum(x) AS s FROM t GROUP BY m QUALIFY row_number() OVER (ORDER BY m.a DESC) = 1",
                "[{'s': 3}]",
            ),
            (
                "SELECT m.a, sum(x) AS s, GROUPING(m) AS g FROM t GROUP BY GROUPING SETS ((m), ()) ORDER BY ALL",
                "[{'a': 1, 's': 2, 'g': 0}, {'a': 2, 's': 3, 'g': 0}, {'a': NULL, 's': 5, 'g': 1}]",
            ),
            // `m.a` is a group of its own here, so it is NULL in the set of `m`'s other field
            (
                "SELECT m.a, m.b.c, sum(x) AS s FROM t GROUP BY GROUPING SETS ((m.a), (m.b)) ORDER BY ALL",
                "[{'a': 1, 'c': NULL, 's': 2}, {'a': 2, 'c': NULL, 's': 3}, {'a': NULL, 'c': 10, 's': 2}, \
                 {'a': NULL, 'c': 20, 's': 3}]",
            ),
            (
                "SELECT GROUPING(t.m.a) AS g, sum(x) AS s FROM t GROUP BY ROLLUP (m.a) ORDER BY ALL",
                "[{'g': 0, 's': 2}, {'g': 0, 's': 3}, {'g': 1, 's': 5}]",
            ),
            (
                "SELECT m.a, count(*) AS c FROM t JOIN t AS u USING (m) GROUP BY t.m.a ORDER BY 1",
                "[{'a': 1, 'c': 4}, {'a': 2, 'c': 1}]",
            ),
            (
                "SELECT m.a, count(*) AS c FROM t FULL JOIN t AS u USING (m) GROUP BY m ORDER BY 1",
                "[{'a': 1, 'c': 4}, {'a': 2, 'c': 1}]",
            ),
        ] {
            assert_eq!(rows(conn, sql), expected, "{sql}");
        }
    });
}

#[test]
fn fields_of_grouped_values_of_other_kinds() {
    each_way(|conn| {
        table_with_struct(conn);
        for (sql, expected) in [
            (
                "SELECT m.a, sum(m.a) AS s FROM t GROUP BY m ORDER BY 1",
                "[{'a': 1, 's': 2}, {'a': 2, 's': 2}]",
            ),
            (
                "SELECT m.a, sum(m.b.c + m.a) AS s FROM t GROUP BY m.a ORDER BY 1",
                "[{'a': 1, 's': 22}, {'a': 2, 's': 22}]",
            ),
            (
                "SELECT m.a, x, count(*) AS c FROM t GROUP BY ROLLUP (m, x) ORDER BY ALL",
                "[{'a': 1, 'x': 1, 'c': 2}, {'a': 1, 'x': NULL, 'c': 2}, {'a': 2, 'x': 3, 'c': 1}, \
                 {'a': 2, 'x': NULL, 'c': 1}, {'a': NULL, 'x': NULL, 'c': 3}]",
            ),
            // a table and its column with one name
            (
                "SELECT m.a, sum(x) AS s FROM t AS m GROUP BY m.m ORDER BY 1",
                "[{'a': 1, 's': 2}, {'a': 2, 's': 3}]",
            ),
            (
                "SELECT m.m.a, sum(x) AS s FROM t AS m GROUP BY m ORDER BY 1",
                "[{'a': 1, 's': 2}, {'a': 2, 's': 3}]",
            ),
            // NULL structs, and structs with a NULL field, are groups of their own
            (
                "SELECT n.a, n IS NULL AS e, count(*) AS c FROM (SELECT unnest([{'a': 1}, NULL, {'a': NULL}, NULL]) AS n) \
                 GROUP BY n ORDER BY ALL",
                "[{'a': 1, 'e': false, 'c': 1}, {'a': NULL, 'e': false, 'c': 1}, {'a': NULL, 'e': true, 'c': 2}]",
            ),
            (
                "SELECT n.k, count(*) AS c FROM (SELECT MAP {'k': 5} AS n) GROUP BY n",
                "[{'k': 5, 'c': 1}]",
            ),
            (
                "SELECT n.k, count(*) AS c FROM (SELECT union_value(k := 5) AS n) GROUP BY n",
                "[{'k': 5, 'c': 1}]",
            ),
            (
                "SELECT n.k::INTEGER AS k, count(*) AS c FROM (SELECT {'k': 5}::VARIANT AS n) GROUP BY n",
                "[{'k': 5, 'c': 1}]",
            ),
        ] {
            assert_eq!(rows(conn, sql), expected, "{sql}");
        }
        run(conn, "PREPARE p AS SELECT m.a + $1 FROM t GROUP BY m HAVING m.a = $2");
        assert_eq!(one(conn, "EXECUTE p(10, 2)"), "12");
        assert_eq!(one(conn, "EXECUTE p(10, 1)"), "11");
    });
}

#[test]
fn a_schema_table_column_and_fields_of_one_name() {
    each_way(|conn| {
        run(conn, "CREATE SCHEMA t");
        run(conn, "CREATE TABLE t.t(t STRUCT(t STRUCT(t INTEGER)), x INTEGER)");
        run(
            conn,
            "INSERT INTO t.t VALUES ({'t': {'t': 42}}, 1), ({'t': {'t': 42}}, 2)",
        );
        // a name is read with as many of its parts as schema and table as there can be
        let column = "[{'r': {'t': {'t': 42}}}]";
        let field = "[{'r': {'t': 42}}]";
        let nested = "[{'r': 42}]";
        for (name, expected) in [
            ("t", column),
            ("t.t", column),
            ("t.t.t", column),
            ("t.t.t.t", field),
            ("t.t.t.t.t", nested),
        ] {
            for sql in [
                format!("SELECT {name} AS r FROM t.t LIMIT 1"),
                format!("SELECT DISTINCT {name} AS r FROM t.t ORDER BY {name}"),
                format!("SELECT {name} AS r FROM t.t GROUP BY {name}"),
                format!("SELECT {name} AS r FROM t.t GROUP BY t"),
                format!("SELECT {name} AS r FROM t.t GROUP BY t.t.t"),
            ] {
                assert_eq!(rows(conn, &sql), expected, "{sql}");
            }
            for group in ["t", name] {
                let value = &expected["[{'r': ".len()..expected.len() - "}]".len()];
                let sql = format!("SELECT sum(x) AS r FROM t.t GROUP BY {group} HAVING {name} = {value}");
                assert_eq!(rows(conn, &sql), "[{'r': 3}]", "{sql}");
            }
        }
        let sql = "SELECT t.t.t.t.t AS r FROM t.t GROUP BY t.t.t.t";
        assert_eq!(rows(conn, sql), nested);
        let sql = "SELECT sum(x) AS r FROM t.t GROUP BY t HAVING t.t.t.t.t = 42";
        assert_eq!(rows(conn, sql), "[{'r': 3}]");
        assert!(conn.query("SELECT t.t.t FROM t.t GROUP BY t.t.t.t").is_err());
    });
}

#[test]
fn fields_of_a_struct_that_is_no_group() {
    each_way(|conn| {
        table_with_struct(conn);
        for sql in [
            "SELECT m.a, sum(x) FROM t GROUP BY m.b",
            "SELECT m.b.c, sum(x) FROM t GROUP BY m.a",
            "SELECT m, sum(x) FROM t GROUP BY m.a",
            "SELECT sum(x) FROM t GROUP BY m.b HAVING m.a = 1",
            "SELECT sum(x) FROM t GROUP BY m.b ORDER BY m.a",
            "SELECT t.m.a FROM t, t AS u GROUP BY u.m",
            "SELECT {'a': 7} AS m, x FROM t GROUP BY x HAVING m.a = 7",
        ] {
            let error = conn
                .query(sql)
                .err()
                .unwrap_or_else(|| panic!("{sql}: no error"))
                .to_string();
            assert!(
                error.contains("column \"m\" must appear in the GROUP BY clause"),
                "{sql}: {error}"
            );
        }
    });
}

/// `t` to group by fields of, and tables with columns of the same names: `u` has `m` and `x` of its
/// own, and `m` is a table with a column `a`.
fn tables_with_the_same_names(conn: &mut Connection) {
    for sql in [
        "CREATE TABLE t AS SELECT * FROM (VALUES ({'a': 1, 'n': {'b': 5}}, 2, 1), ({'a': 2, 'n': {'b': 6}}, 3, 2), \
         ({'a': 2, 'n': {'b': 7}}, 4, 3)) v(m, x, y)",
        "CREATE TABLE u AS SELECT * FROM (VALUES ({'a': 50, 'n': {'b': 60}}, 70, 7), ({'a': 51, 'n': {'b': 61}}, 71, 8)) \
         v(m, x, z)",
        "CREATE TABLE m AS SELECT 90 AS a",
        "CREATE TABLE w AS SELECT unnest([1, 2]) AS q",
    ] {
        run(conn, sql);
    }
}

/// Each query's rows, as [`rows`] gives them without the names.
fn check(conn: &mut Connection, cases: &[(&str, &str)]) {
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
        assert_eq!(rows.join(" "), *expected, "{sql}");
    }
}

#[test]
fn grouped_fields_in_subqueries() {
    each_way(|conn| {
        tables_with_the_same_names(conn);
        check(
            conn,
            &[
                (
                    "SELECT (SELECT m.a + 1), sum(x) FROM t GROUP BY m.a ORDER BY 2",
                    "2|2 3|7",
                ),
                (
                    "SELECT (SELECT t.m.a + 1), sum(x) FROM t GROUP BY m.a ORDER BY 2",
                    "2|2 3|7",
                ),
                (
                    "SELECT (SELECT m.a + 1), sum(x) FROM t GROUP BY main.t.m.a ORDER BY 2",
                    "2|2 3|7",
                ),
                // fields of a grouped field, and of the whole struct
                (
                    "SELECT (SELECT m.n.b), sum(x) FROM t GROUP BY m.n ORDER BY 2",
                    "5|2 6|3 7|4",
                ),
                (
                    "SELECT (SELECT m.n.b), sum(x) FROM t GROUP BY m.n.b ORDER BY 2",
                    "5|2 6|3 7|4",
                ),
                (
                    "SELECT (SELECT m.n.b), sum(x) FROM t GROUP BY m ORDER BY 2",
                    "5|2 6|3 7|4",
                ),
                (
                    "SELECT (SELECT m.n), sum(x) FROM t GROUP BY m.n ORDER BY 2",
                    "{'b': 5}|2 {'b': 6}|3 {'b': 7}|4",
                ),
                // the other clauses
                ("SELECT sum(x) FROM t GROUP BY m.a HAVING (SELECT m.a) = 2", "7"),
                (
                    "SELECT sum(x) FROM t GROUP BY m.n HAVING (SELECT m.n.b + (SELECT m.n.b)) = 12",
                    "3",
                ),
                ("SELECT sum(x) FROM t GROUP BY m.a ORDER BY (SELECT -m.a)", "7 2"),
                (
                    "SELECT sum(x) FROM t GROUP BY m.a QUALIFY (SELECT m.a) = row_number() OVER (ORDER BY m.a) ORDER BY 1",
                    "2 7",
                ),
                (
                    "SELECT (SELECT m.a), m.a, sum(x) FROM t GROUP BY ROLLUP (m.a) ORDER BY 3",
                    "1|1|2 2|2|7 NULL|NULL|9",
                ),
                // subqueries in subqueries, and the other parts of a query
                (
                    "SELECT (SELECT (SELECT (SELECT m.a + 1))), sum(x) FROM t GROUP BY m.a ORDER BY 2",
                    "2|2 3|7",
                ),
                (
                    "SELECT EXISTS (SELECT 1 FROM w WHERE q = m.a AND m.a = 2), sum(x) FROM t GROUP BY m.a ORDER BY 2",
                    "false|2 true|7",
                ),
                (
                    "SELECT (SELECT m.a UNION ALL SELECT 5 WHERE m.a = 77), sum(x) FROM t GROUP BY m.a ORDER BY 2",
                    "1|2 2|7",
                ),
                (
                    "SELECT (WITH c AS (SELECT m.a AS v) SELECT v FROM c), sum(x) FROM t GROUP BY m.a ORDER BY 2",
                    "1|2 2|7",
                ),
                (
                    "SELECT (SELECT c.v FROM w, LATERAL (SELECT q + m.a AS v) c WHERE q = 1), sum(x) FROM t \
                     GROUP BY m.a ORDER BY 2",
                    "2|2 3|7",
                ),
                (
                    "SELECT m.a AS k, (SELECT k + 1), sum(y) FROM t GROUP BY k ORDER BY 3",
                    "1|2|1 2|3|5",
                ),
            ],
        );
    });
}

#[test]
fn names_of_a_subquery_before_the_groups_around_it() {
    each_way(|conn| {
        tables_with_the_same_names(conn);
        check(
            conn,
            &[
                // `m` is a column of `u`
                (
                    "SELECT (SELECT max(m.a) + (SELECT t.m.a) FROM u), sum(x) FROM t GROUP BY m.a ORDER BY 2",
                    "52|2 53|7",
                ),
                (
                    "SELECT (SELECT max(z) FROM u WHERE m.a = 50 AND t.m.a > 0), sum(x) FROM t GROUP BY m.a ORDER BY 2",
                    "7|2 7|7",
                ),
                (
                    "SELECT (SELECT (SELECT max(z) FROM u WHERE m.a = 50) + m.a), sum(x) FROM t GROUP BY m.a ORDER BY 2",
                    "8|2 9|7",
                ),
                (
                    "SELECT (SELECT max((SELECT m.a)) FROM u WHERE t.m.a > 0), sum(x) FROM t GROUP BY m.a ORDER BY 2",
                    "51|2 51|7",
                ),
                // `m` is a table
                (
                    "SELECT (SELECT m.a FROM m WHERE t.m.a > 0), sum(x) FROM t GROUP BY m.a ORDER BY 2",
                    "90|2 90|7",
                ),
                // `t` is another table
                (
                    "SELECT (SELECT max(t.m.a) FROM u t WHERE m.a > 0), sum(x) FROM t GROUP BY m.a ORDER BY 2",
                    "51|2 51|7",
                ),
                // `m` is the parameter of a lambda
                (
                    "SELECT (SELECT list_transform([{'a': 9}], lambda m: m.a)[1] + m.a), sum(x) FROM t GROUP BY m.a \
                     ORDER BY 2",
                    "10|2 11|7",
                ),
                // groups of two queries around the subquery
                (
                    "SELECT (SELECT max(r) FROM (SELECT (SELECT u.m.a + t.m.a) AS r FROM u GROUP BY u.m.a)), sum(y) \
                     FROM t GROUP BY m.a ORDER BY 2",
                    "52|1 53|5",
                ),
            ],
        );
    });
}

#[test]
fn aggregates_of_the_outer_query_over_fields() {
    each_way(|conn| {
        tables_with_the_same_names(conn);
        check(
            conn,
            &[
                ("SELECT (SELECT sum(m.a)) FROM t", "5"),
                ("SELECT (SELECT sum(t.m.n.b) + 1) FROM t", "19"),
                (
                    "SELECT (SELECT sum(m.a)), sum(x) FROM t GROUP BY m.a ORDER BY 2",
                    "1|2 4|7",
                ),
                (
                    "SELECT (SELECT sum(m.a)), m.a FROM (FROM t UNION ALL FROM t) t GROUP BY m ORDER BY m",
                    "2|1 4|2 4|2",
                ),
                ("SELECT sum(x) FROM t GROUP BY m.a HAVING (SELECT sum(m.a)) = 4", "7"),
                // the subquery's own `m`
                ("SELECT (SELECT sum(m.a) FROM u) FROM t", "101 101 101"),
                (
                    "SELECT (SELECT sum(m.a) FROM u), sum(x) FROM t GROUP BY m.a ORDER BY 2",
                    "101|2 101|7",
                ),
            ],
        );
    });
}

#[test]
fn grouped_fields_in_subqueries_where_everything_has_one_name() {
    each_way(|conn| {
        run(conn, "CREATE SCHEMA s");
        run(
            conn,
            "CREATE TABLE s.s AS SELECT * FROM (VALUES ({'s': {'s': 1}}, 5), ({'s': {'s': 2}}, 6)) v(s, x)",
        );
        run(
            conn,
            "CREATE TABLE a AS SELECT * FROM (VALUES ({'a': {'a': 1, 'b': 9}}, 5), ({'a': {'a': 2, 'b': 8}}, 6)) v(a, x)",
        );
        run(conn, "CREATE TABLE b AS SELECT {'a': 70} AS a");
        check(
            conn,
            &[
                (
                    "SELECT (SELECT s.s.s.s), sum(x) FROM s.s GROUP BY s.s.s.s ORDER BY 2",
                    "{'s': 1}|5 {'s': 2}|6",
                ),
                (
                    "SELECT (SELECT s.s.s.s.s), sum(x) FROM s.s GROUP BY s.s.s.s ORDER BY 2",
                    "1|5 2|6",
                ),
                (
                    "SELECT (SELECT s.s.s.s), sum(x) FROM s.s GROUP BY s.s.s ORDER BY 2",
                    "{'s': 1}|5 {'s': 2}|6",
                ),
                (
                    "SELECT (SELECT a.a.a.b), sum(x) FROM a GROUP BY a.a.a ORDER BY 2",
                    "9|5 8|6",
                ),
                (
                    "SELECT (SELECT a.a.a.a), sum(x) FROM a GROUP BY a.a.a.a ORDER BY 2",
                    "1|5 2|6",
                ),
                // `a.a` is a field of `b`'s column
                (
                    "SELECT (SELECT max(a.a) FROM b), sum(x) FROM a GROUP BY a.a.a ORDER BY 2",
                    "70|5 70|6",
                ),
            ],
        );
    });
}

#[test]
fn fields_in_subqueries_that_are_no_group() {
    each_way(|conn| {
        tables_with_the_same_names(conn);
        for (sql, column) in [
            ("SELECT (SELECT m.n.b), sum(x) FROM t GROUP BY m.a", "m"),
            ("SELECT (SELECT m.n), sum(x) FROM t GROUP BY m.n.b", "m"),
            ("SELECT (SELECT m), sum(x) FROM t GROUP BY m.a", "m"),
            ("SELECT (SELECT (SELECT m.n.b)), sum(x) FROM t GROUP BY m.a", "m"),
            ("SELECT sum(x) FROM t GROUP BY m.a HAVING (SELECT m.n.b) = 2", "m"),
            ("SELECT sum(x) FROM t GROUP BY m.a ORDER BY (SELECT -m.n.b)", "m"),
            ("SELECT (SELECT y + 1), sum(x) FROM t GROUP BY m.a", "y"),
        ] {
            let error = conn
                .query(sql)
                .err()
                .unwrap_or_else(|| panic!("{sql}: no error"))
                .to_string();
            assert!(
                error.contains(&format!("column \"{column}\" must appear in the GROUP BY clause")),
                "{sql}: {error}"
            );
        }
    });
}

/// `m.a` in `lambda m: m.a` is a field of the parameter in every clause, also where a column or a table is called `m`.
/// The C++ baseline differs here on purpose; the design notes of `pintaildb-core` say why.
#[test]
fn a_field_of_a_lambda_parameter_named_like_a_column_or_table() {
    each_way(|conn| {
        run(conn, "CREATE TABLE s AS SELECT {'a': unnest([2, 3, 4])} AS m");
        run(
            conn,
            "CREATE TABLE t AS SELECT {'a': {'b': 7}} AS m, 7 AS x, NULL::INTEGER[] AS r",
        );
        check(
            conn,
            &[
                // a column
                ("SELECT list_transform([{'a': 1}], lambda m: m.a) FROM s", "[1] [1] [1]"),
                ("SELECT [m.a for m in [{'a': 1}]] FROM s", "[1] [1] [1]"),
                (
                    "SELECT list_transform([{'a': {'b': 1}}], lambda m: m.a.b) FROM t",
                    "[1]",
                ),
                (
                    "SELECT list_transform([[{'a': 1}]], lambda x: list_transform(x, lambda m: m.a)) FROM t",
                    "[[1]]",
                ),
                // a table
                ("SELECT list_transform([{'x': 1}], lambda t: t.x) FROM t", "[1]"),
                (
                    "SELECT count(*) FROM t WHERE list_transform([{'x': 1}], lambda t: t.x) = [1]",
                    "1",
                ),
                // the column, as the parameter has another name
                (
                    "SELECT list_transform([1], lambda a: m.a + a) FROM s ORDER BY m",
                    "[3] [4] [5]",
                ),
                // other clauses
                (
                    "SELECT count(*) FROM s WHERE list_transform([{'a': 1}], lambda m: m.a) = [1]",
                    "3",
                ),
                (
                    "SELECT count(*) FROM s JOIN t ON list_transform([{'a': 1}], lambda m: m.a) = [1]",
                    "3",
                ),
                (
                    "SELECT count(*) FROM s GROUP BY list_transform([{'a': 1}], lambda m: m.a)",
                    "3",
                ),
                (
                    "SELECT count(*) FROM s HAVING list_transform([{'a': 1}], lambda m: m.a) = [1]",
                    "3",
                ),
                // in an aggregate and in subqueries, whose aggregates are their own
                (
                    "SELECT sum(list_sum(list_transform([{'a': 1}], lambda m: m.a))) FROM s",
                    "3",
                ),
                (
                    "SELECT (SELECT list_transform([{'a': 1}], lambda m: m.a)) FROM s",
                    "[1] [1] [1]",
                ),
                (
                    "SELECT (SELECT sum(list_sum(list_transform([{'a': 1}], lambda m: m.a)))) FROM s",
                    "1 1 1",
                ),
            ],
        );
        run(conn, "UPDATE t SET r = list_transform([{'a': 1}], lambda m: m.a)");
        check(conn, &[("SELECT r FROM t", "[1]")]);
    });
}
