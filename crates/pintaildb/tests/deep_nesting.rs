//! Deeply nested SQL gives its result or an error, also on a thread of the default 2 MiB stack, and does not end the
//! process: each shape of nesting at a depth that overflowed 8 MiB before, and past `max_expression_depth`.

use pintaildb::{Connection, Database};

/// How deep the queries nest: under the default `max_expression_depth` of 1000. Before, 300 was too deep for subqueries
/// and views.
const DEEP: usize = 900;

/// The same for expressions: a debug build's parser stops at fewer levels, by the stack it uses.
const DEEP_EXPRESSION: usize = if cfg!(debug_assertions) { 100 } else { 900 };

/// The same for scalar subqueries, of which the parser counts each as three levels, and which take long to plan.
const DEEP_SCALAR: usize = if cfg!(debug_assertions) { 100 } else { 200 };

/// Past the limit.
const TOO_DEEP: usize = 1100;

/// Runs `test` on a thread with the stack that Rust gives threads, as a server's or a library user's.
fn on_a_small_stack(test: impl FnOnce(&mut Connection) + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || test(&mut Database::open_in_memory().unwrap().connect().unwrap()))
        .unwrap()
        .join()
        .unwrap();
}

fn value(connection: &mut Connection, sql: &str) -> String {
    let result = connection
        .query(sql)
        .unwrap_or_else(|e| panic!("{}...: {e}", &sql[..sql.len().min(60)]));
    assert_eq!(result.row_count(), 1);
    result.value(0, 0).try_to_string().unwrap()
}

fn error(connection: &mut Connection, sql: &str) -> String {
    match connection.query(sql) {
        Ok(_) => panic!("no error"),
        Err(error) => error.to_string(),
    }
}

/// `inner` with `before` and `after` around it, `depth` times.
fn nest(depth: usize, before: &str, inner: &str, after: &str) -> String {
    format!("{}{inner}{}", before.repeat(depth), after.repeat(depth))
}

fn from_subqueries(depth: usize) -> String {
    nest(depth, "SELECT a + 1 AS a FROM (", "SELECT 0 AS a", ") t")
}

fn scalar_subqueries(depth: usize) -> String {
    format!("SELECT {}", nest(depth, "(SELECT 1 + ", "0", ")"))
}

fn unions(depth: usize) -> String {
    let sql = nest(depth, "(SELECT 1 AS a UNION ALL ", "SELECT 1", ")");
    format!("SELECT count(*) FROM {sql} t")
}

fn cases(depth: usize) -> String {
    let sql = nest(depth, "CASE WHEN a = 1 THEN 7 ELSE ", "a", " END");
    format!("SELECT {sql} FROM range(5, 6) t(a)")
}

/// `SELECT` of the last of `depth` views, each over the one before.
fn views(connection: &mut Connection, depth: usize) -> String {
    connection.query("CREATE VIEW v0 AS SELECT 0 AS a").unwrap();
    for i in 1..=depth {
        let sql = format!("CREATE VIEW v{i} AS SELECT a + 1 AS a FROM v{}", i - 1);
        if let Err(error) = connection.query(&sql) {
            return error.to_string();
        }
    }
    format!("SELECT a FROM v{depth}")
}

fn depth_error(message: &str) {
    assert!(
        message.contains("Max expression depth limit of 1000 exceeded"),
        "{message}"
    );
}

#[test]
fn subqueries_in_from() {
    on_a_small_stack(|connection| {
        assert_eq!(value(connection, &from_subqueries(DEEP)), DEEP.to_string());
        depth_error(&error(connection, &from_subqueries(TOO_DEEP)));
        assert_eq!(value(connection, "SELECT 1"), "1");
    });
}

/// An operator for each clause of a SELECT, at each level.
#[test]
fn subqueries_with_many_operators() {
    on_a_small_stack(|connection| {
        let sql = nest(
            200,
            "SELECT DISTINCT max(a) + 1 AS a FROM (",
            "SELECT i AS a FROM range(3) r(i)",
            ") t WHERE a >= 0 GROUP BY a % 7 HAVING count(*) > 0 QUALIFY row_number() OVER (ORDER BY max(a)) < 9 \
             ORDER BY 1 LIMIT 5",
        );
        let count = format!("SELECT count(*) > 0 FROM ({sql})");
        assert_eq!(value(connection, &count), "true");
    });
}

/// Levels written in few characters, as the room for what goes over a syntax tree comes from the length of the text: in
/// a query, prepared, and in a view, which a short query reads.
#[test]
fn levels_of_few_characters() {
    on_a_small_stack(|connection| {
        for (depth, before, inner, after, of_value) in [
            (DEEP_EXPRESSION, "(", "1", ")", "a"),
            (DEEP_EXPRESSION, "[", "1", "]", "len(a)"),
            // two levels each
            (DEEP_EXPRESSION * 4 / 9, "-(", "1", ")", "abs(a)"),
            (DEEP_EXPRESSION, "- ", "1", "", "abs(a)"),
            (DEEP_EXPRESSION, "NOT ", "a", "", "a IS NOT NULL"),
            (DEEP_EXPRESSION, "", "1", "+1", "a > 0"),
        ] {
            let expression = nest(depth, before, inner, after);
            let sql = format!("SELECT {of_value} FROM (SELECT {expression} AS a FROM (SELECT true AS a))");
            let expected = if of_value.contains("NULL") || of_value.contains('>') {
                "true"
            } else {
                "1"
            };
            assert_eq!(value(connection, &sql), expected, "{before}{after}");
            connection.query(&format!("PREPARE deep AS {sql}")).unwrap();
            assert_eq!(value(connection, "EXECUTE deep"), expected, "{before}{after}");
            connection.query("DEALLOCATE deep").unwrap();
            connection.query(&format!("CREATE VIEW deep AS {sql}")).unwrap();
            assert_eq!(value(connection, "SELECT * FROM deep"), expected, "{before}{after}");
            connection.query("ALTER VIEW deep RENAME TO renamed").unwrap();
            assert_eq!(value(connection, "SELECT * FROM renamed"), expected, "{before}{after}");
            connection.query("DROP VIEW renamed").unwrap();
        }
    });
}

#[test]
fn scalar_subqueries_in_each_other() {
    on_a_small_stack(|connection| {
        assert_eq!(
            value(connection, &scalar_subqueries(DEEP_SCALAR)),
            DEEP_SCALAR.to_string()
        );
        depth_error(&error(connection, &scalar_subqueries(TOO_DEEP)));
    });
}

#[test]
fn unions_in_each_other() {
    on_a_small_stack(|connection| {
        assert_eq!(value(connection, &unions(DEEP)), (DEEP + 1).to_string());
        depth_error(&error(connection, &unions(TOO_DEEP)));
    });
}

#[test]
fn cases_in_each_other() {
    on_a_small_stack(|connection| {
        assert_eq!(value(connection, &cases(DEEP_EXPRESSION)), "5");
        depth_error(&error(connection, &cases(TOO_DEEP)));
    });
}

#[test]
fn other_expressions_in_each_other() {
    on_a_small_stack(|connection| {
        assert_eq!(
            value(connection, &format!("SELECT {}", nest(DEEP_EXPRESSION, "(", "1", ")"))),
            "1"
        );
        assert_eq!(
            value(
                connection,
                &format!(
                    "SELECT {}",
                    nest(DEEP_EXPRESSION, "abs(", "a", ")") + " FROM range(5, 6) t(a)"
                )
            ),
            "5"
        );
        assert_eq!(
            value(
                connection,
                &format!(
                    "SELECT {} FROM range(5, 6) t(a)",
                    nest(DEEP_EXPRESSION, "a + ", "a", "")
                )
            ),
            (5 * (DEEP_EXPRESSION + 1)).to_string()
        );
        let not = nest(DEEP_EXPRESSION, "NOT ", "a = 5", "");
        assert_eq!(
            value(connection, &format!("SELECT {not} FROM range(5, 6) t(a)")),
            "true"
        );
        let list = nest(100, "[", "a", "]");
        assert_eq!(
            value(connection, &format!("SELECT len({list}) FROM range(5, 6) t(a)")),
            "1"
        );
        for sql in [
            nest(TOO_DEEP, "abs(", "a", ")"),
            nest(TOO_DEEP, "a + ", "a", ""),
            nest(TOO_DEEP, "[", "a", "]"),
        ] {
            depth_error(&error(connection, &format!("SELECT {sql} FROM range(5, 6) t(a)")));
        }
    });
}

/// Far past any limit: neither the parser, nor dropping what it read, may end the process.
#[test]
fn a_hundred_thousand_levels() {
    const LEVELS: usize = 100_000;
    on_a_small_stack(|connection| {
        for sql in [
            from_subqueries(LEVELS),
            scalar_subqueries(LEVELS),
            unions(LEVELS),
            cases(LEVELS),
            format!("SELECT {}", nest(LEVELS, "abs(", "1", ")")),
            format!("SELECT {}", nest(LEVELS, "1 + ", "1", "")),
            format!("SELECT {}", nest(LEVELS, "[", "1", "]")),
            format!("SELECT {}", nest(LEVELS, "(", "1", ")")),
            format!("SELECT {}", nest(LEVELS, "NOT ", "true", "")),
        ] {
            let message = error(connection, &sql);
            assert!(message.len() < 100_000, "{} of an error", message.len());
            assert_eq!(value(connection, "SELECT 1"), "1");
        }
    });
}

#[test]
fn views_over_views() {
    on_a_small_stack(|connection| {
        // creating a view binds the ones below it: 300 were too many
        let sql = views(connection, 400);
        assert_eq!(value(connection, &sql), "400");
        connection.query("SET max_expression_depth = 100").unwrap();
        let message = error(connection, &sql);
        assert!(
            message.contains("Max expression depth limit of 100 exceeded"),
            "{message}"
        );
    });
}

#[test]
fn ctes_and_joins() {
    on_a_small_stack(|connection| {
        let mut sql = "WITH c0 AS (SELECT 0 AS a)".to_string();
        for i in 1..=500 {
            sql.push_str(&format!(", c{i} AS (SELECT a + 1 AS a FROM c{})", i - 1));
        }
        assert_eq!(value(connection, &format!("{sql} SELECT a FROM c500")), "500");
        let joins = nest(300, "(", "(SELECT 1) t", " CROSS JOIN (SELECT 1))");
        assert_eq!(value(connection, &format!("SELECT count(*) FROM {joins}")), "1");
    });
}

#[test]
fn explained_and_prepared() {
    // explaining takes long for scalar subqueries and for the wide trees of unions, so these nest less
    on_a_small_stack(|connection| {
        for sql in [
            from_subqueries(DEEP),
            scalar_subqueries(20),
            unions(50),
            cases(DEEP_EXPRESSION),
        ] {
            connection.query(&format!("EXPLAIN {sql}")).unwrap();
            connection.query(&format!("EXPLAIN ANALYZE {sql}")).unwrap();
            connection.query(&format!("PREPARE p AS {sql}")).unwrap();
            assert_eq!(connection.query("EXECUTE p").unwrap().row_count(), 1);
            let prepared = connection.prepare(&sql).unwrap();
            assert_eq!(connection.execute(&prepared, &[]).unwrap().row_count(), 1);
            connection
                .query(&format!("CREATE OR REPLACE TABLE made AS {sql}"))
                .unwrap();
            connection
                .query(&format!("CREATE OR REPLACE VIEW kept AS {sql}"))
                .unwrap();
            assert_eq!(connection.query("FROM kept").unwrap().row_count(), 1);
        }
    });
}

/// A document has no limit of its own, so its depth is the value's, not the query's.
#[test]
fn json_structure_of_deep_documents() {
    /// one of the documents has two levels for each
    const LEVELS: usize = 49_000;
    const LIMIT: usize = 100_000;
    on_a_small_stack(|connection| {
        for sql in [
            "json_structure($$)",
            "json_contains($$, '1')",
            "(SELECT count(*) FROM json_each($$))",
        ] {
            let select = |levels| {
                format!(
                    "SELECT {}",
                    sql.replace("$$", &format!("'{}'", nest(levels, "[", "1", "]")))
                )
            };
            value(connection, &select(LIMIT));
            for levels in [LIMIT + 1, 1_000_000] {
                let message = error(connection, &select(levels));
                assert!(
                    message.contains("JSON exceeds the maximum depth of 100000"),
                    "{message}"
                );
            }
        }
        let mut structure = |json: &str| value(connection, &format!("SELECT json_structure('{json}')"));
        for (before, after) in [("[", "]"), (r#"{"a":"#, "}"), (r#"[{"a":"#, "}]")] {
            let deep = |inner: &str| nest(LEVELS, before, inner, after);
            assert!(structure(&deep("1")) == deep(r#""UBIGINT""#), "{before}");
            // two of them are merged level by level
            let two = format!("[{},{}]", deep("1"), deep("-1"));
            assert!(
                structure(&two) == format!("[{}]", deep(r#""BIGINT""#)),
                "{before}, merged"
            );
            // and nothing is left of one that has nothing in common with its neighbour
            let mixed = format!("[{},1]", deep("1"));
            assert_eq!(structure(&mixed), r#"["JSON"]"#);
        }
        let twice = format!(
            r#"{{"b":{},"b":{}}}"#,
            nest(LEVELS, "[", "1", "]"),
            nest(LEVELS, "[", "0.5", "]")
        );
        let expected = format!(r#"{{"b":{}}}"#, nest(LEVELS, "[", r#""DOUBLE""#, "]"));
        assert!(structure(&twice) == expected, "one key twice");
    });
}

/// The type `read_json` infers ends at 128 levels: what is deeper is JSON.
#[test]
fn read_json_of_deep_records() {
    let path = std::env::temp_dir().join(format!("pintail-deep-json-{}.json", std::process::id()));
    let file = path.display().to_string();
    on_a_small_stack(move |connection| {
        for levels in [127, 128, 129, 1000, 100_000] {
            // records of a list each: the outer brackets are the file's
            let list = nest(levels, "[", "1", "]");
            std::fs::write(&file, format!("[{list},{list}]")).unwrap();
            let sql = format!("SELECT any_value(typeof(json)) FROM read_json('{file}')");
            let inner = if levels < 128 { "BIGINT" } else { "JSON" };
            assert_eq!(value(connection, &sql), nest(levels.min(128), "", inner, "[]"));
            let sql = format!("SELECT min(length(json::VARCHAR)) FROM read_json('{file}')");
            assert_eq!(value(connection, &sql), (2 * levels + 1).to_string());

            std::fs::write(&file, nest(levels, r#"{"a":"#, "1", "}")).unwrap();
            for options in ["", ", maximum_depth = 3", ", records = false"] {
                let sql = format!("SELECT count(*) FROM (SELECT * FROM read_json('{file}'{options}))");
                assert_eq!(value(connection, &sql), "1", "{levels} levels{options}");
                let sql = format!("SELECT length(COLUMNS(*)::VARCHAR) > {levels} FROM read_json('{file}'{options})");
                assert_eq!(value(connection, &sql), "true", "{levels} levels{options}");
            }
        }
    });
    std::fs::remove_file(path).unwrap();
}

/// The other functions that walk a document, a path or the structure of `json_transform`.
#[test]
fn json_functions_on_deep_documents() {
    const LEVELS: usize = 100_000;
    /// a debug build takes more stack for each level
    const TRANSFORM: usize = if cfg!(debug_assertions) { 100 } else { 3000 };
    on_a_small_stack(|connection| {
        for (before, after, step) in [("[", "]", "[0]"), (r#"{"a":"#, "}", ".a")] {
            let deep = |levels, inner| nest(levels, before, inner, after);
            let document = deep(LEVELS, "1");
            let path = format!("${}", step.repeat(LEVELS));
            for (sql, expected) in [
                (format!("json_contains('{document}', '1')"), "true"),
                (format!("json_contains('{document}', '{document}')"), "true"),
                (format!("json_contains('{document}', '2')"), "false"),
                (format!("json_extract('{document}', '{path}')"), "1"),
                (format!("json_exists('{document}', '{path}')"), "true"),
                (format!("json_exists('{document}', '{path}{step}')"), "false"),
                (
                    format!("json_exists(json_remove('{document}', '{path}'), '{path}')"),
                    "false",
                ),
                (
                    format!("json_merge_patch('{document}', '{document}') = '{document}'"),
                    "true",
                ),
                // each of the values it finds has the text of all below it
                (format!("len(json_extract('{}', '$..*'))", deep(3000, "1")), "3000"),
                (format!("(SELECT count(*) FROM json_each('{document}'))"), "1"),
                (
                    format!("(SELECT any_value(value) FROM json_each('{document}', '{path}'))"),
                    "1",
                ),
            ] {
                let context = format!("{}...{}", &sql[..20], &sql[sql.len() - 20..]);
                assert_eq!(value(connection, &format!("SELECT {sql}")), expected, "{context}");
            }
            // each row of json_tree has the text of its value and its path
            let sql = format!("SELECT count(*) FROM json_tree('{}')", deep(3000, "1"));
            assert_eq!(value(connection, &sql), "3001");

            let transform = |levels| {
                let (document, structure) = (deep(levels, "1"), deep(levels, r#""INTEGER""#));
                format!("SELECT to_json(json_transform('{document}', '{structure}')) = '{document}'")
            };
            assert_eq!(value(connection, &transform(TRANSFORM)), "true");
            for levels in [3001, LEVELS] {
                let message = error(connection, &transform(levels));
                assert!(message.contains("exceeds the maximum depth of 3000"), "{message}");
            }
            assert_eq!(value(connection, "SELECT 1"), "1");
        }
    });
}

/// The same in the threads of a query over many rows, of which some are deep and some wide.
#[test]
fn deep_json_in_worker_threads() {
    let path = std::env::temp_dir().join(format!("pintail-deep-rows-{}.json", std::process::id()));
    let file = path.display().to_string();
    on_a_small_stack(move |connection| {
        connection.query("SET threads = 4").unwrap();
        connection
            .query(
                "CREATE TABLE documents AS SELECT i, CASE WHEN i % 20000 = 7 THEN repeat('[{\"a\":', 20000) || i || \
                 repeat('}]', 20000) WHEN i % 20000 = 8 THEN to_json(range(50000)) ELSE '{\"a\": [1]}' END::JSON AS j \
                 FROM range(200000) t(i)",
            )
            .unwrap();
        let sql = "SELECT count(*) FROM documents WHERE length(json_structure(j)) > 1000";
        assert_eq!(value(connection, sql), "10");
        let sql = "SELECT count(*) FROM documents WHERE json_contains(j, '1')";
        // the short ones, and the wide ones
        assert_eq!(value(connection, sql), (200_000 - 10).to_string());
        connection
            .query(&format!(
                "COPY (SELECT j FROM documents WHERE i < 40000) TO '{file}' (FORMAT json)"
            ))
            .unwrap();
        for function in ["read_json", "read_json_auto", "read_ndjson", "read_ndjson_auto"] {
            let sql = format!("SELECT count(j) FROM {function}('{file}')");
            assert_eq!(value(connection, &sql), "40000", "{function}");
        }
    });
    std::fs::remove_file(path).unwrap();
}

/// A type that is deep because the JSON was: a table of it is made, saved, read by a new connection and copied.
#[test]
fn tables_of_deep_json() {
    let directory = std::env::temp_dir().join(format!("pintail-deep-types-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let json = directory.join("deep.json");
    std::fs::write(&json, nest(1000, r#"{"a":"#, "1", "}")).unwrap();
    let database = directory.join("deep.db");
    // a checkpoint of a debug build takes 17 KiB of stack for each level, a release build's holds 300 levels in 2 MiB
    let stack = if cfg!(debug_assertions) { 8 << 20 } else { 2 << 20 };
    let run = |work: fn(&mut Connection, &str)| {
        let (database, json) = (database.clone(), json.display().to_string());
        std::thread::Builder::new()
            .stack_size(stack)
            .spawn(move || work(&mut Database::open(&database, false).unwrap().connect().unwrap(), &json))
            .unwrap()
            .join()
            .unwrap();
    };
    run(|connection, json| {
        connection
            .query(&format!("CREATE TABLE deep AS FROM read_json('{json}')"))
            .unwrap();
        connection.query("INSERT INTO deep SELECT a FROM deep").unwrap();
        connection.query("CHECKPOINT").unwrap();
        // this one stays in the log
        connection.query("INSERT INTO deep SELECT a FROM deep LIMIT 1").unwrap();
    });
    run(|connection, _| {
        assert_eq!(value(connection, "SELECT count(a) FROM deep"), "3");
        assert_eq!(
            value(connection, "SELECT count(*) FROM deep WHERE a.a.a IS NOT NULL"),
            "3"
        );
        assert_eq!(
            value(connection, "SELECT count(*) FROM (SELECT a FROM deep GROUP BY a)"),
            "1"
        );
        assert_eq!(
            value(connection, "SELECT min(length(to_json(a))) FROM deep"),
            (999 * 6 + 1).to_string()
        );
        connection.query("DELETE FROM deep").unwrap();
        connection.query("DROP TABLE deep").unwrap();
    });
    std::fs::remove_dir_all(directory).unwrap();
}
