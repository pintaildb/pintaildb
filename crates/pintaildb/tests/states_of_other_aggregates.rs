//! `UNION ALL` does not put the saved states of different aggregates in one column, where combining them gave nonsense;
//! those of an untyped NULL combine with the others of their aggregate. Nor do CASE, lists and the like mix them.

use pintaildb::{Connection, Database};

/// The rows of `sql`, each with its values between bars.
fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            let values: Vec<String> = (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap_or("NULL".into()))
                .collect();
            values.join("|")
        })
        .collect()
}

#[test]
fn saved_states_of_different_aggregates_do_not_mix() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    let combined = |a: &str, b: &str| {
        format!(
            "SELECT finalize(combine_aggr(s)) FROM (SELECT {a} EXPORT_STATE AS s UNION ALL SELECT {b} EXPORT_STATE)"
        )
    };
    assert_eq!(rows(&mut connection, &combined("sum(1)", "sum(2)")), ["3"]);
    for (a, b) in [
        ("arg_max(1, 'Z')", "arg_min(2, 'A')"),
        ("sum(1.5::DECIMAL(4,1))", "sum(2.25::DECIMAL(18,2))"),
        ("arg_max(1, 'Z')", "arg_max(2, 'A' COLLATE nocase)"),
        ("string_agg('a', ',')", "string_agg('b', ',' ORDER BY 1)"),
    ] {
        for union in ["UNION ALL", "UNION ALL BY NAME"] {
            let sql = combined(a, b)
                .replace("UNION ALL", union)
                .replace("EXPORT_STATE)", "EXPORT_STATE AS s)");
            let error = connection.query(&sql).unwrap_err().to_string();
            assert!(error.contains("Cannot cast an aggregate state"), "{sql}: {error}");
        }
    }
}

/// An aggregate of `X`, and whether its state combines with that of an untyped NULL when `X` is a column of `v`: `sum`,
/// `avg` and `approx_quantile` take such a NULL as a BIGINT.
fn aggregates() -> Vec<(&'static str, &'static str, bool)> {
    let mut cases = Vec::new();
    for aggregate in [
        "sum(X)",
        "avg(X)",
        "approx_quantile(X, 0.5)",
        "approx_quantile(X, [0.1, 0.9])",
    ] {
        cases.extend([(aggregate, "b", true), (aggregate, "d", false), (aggregate, "m", false)]);
    }
    cases.push(("approx_quantile(X, 0.5)", "t", false));
    for aggregate in [
        "min(X)",
        "max(X)",
        "count(X)",
        "string_agg(X, '|')",
        "arg_min(X, i)",
        "arg_min(i, X)",
        "arg_max(X, X)",
        "arg_min_null(X, i)",
        "list(X)",
        "any_value(X)",
        "quantile_disc(X, 0.5)",
    ] {
        cases.extend(["b", "d", "m", "t", "s"].map(|column| (aggregate, column, true)));
    }
    cases
}

/// Three rows of a value of each type.
const VALUES: &str = "CREATE TABLE v AS SELECT i, i AS b, i + 0.25::DOUBLE AS d, (i + 0.5)::DECIMAL(10, 1) AS m, \
                      DATE '2024-01-01' + i::INTEGER AS t, 'x' || i AS s FROM (VALUES (3::BIGINT), (1), (2)) t(i)";

/// `aggregate` over the values of `column` and a NULL for each row of `filter`, at once.
fn over_all_rows(aggregate: &str, column: &str, nulls_first: bool, filter: &str) -> String {
    let nulls = if nulls_first { 0 } else { 2 };
    format!(
        "SELECT {} FROM (SELECT x, i FROM (SELECT 1 AS part, {column} AS x, i FROM v UNION ALL SELECT {nulls}, NULL, i \
         FROM v WHERE {filter}) ORDER BY part)",
        aggregate.replace('X', "x")
    )
}

#[test]
fn states_of_untyped_nulls_combine_with_others() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    connection.query(VALUES).unwrap();
    for (aggregate, column, combines) in aggregates() {
        // the rows with a NULL come after or before the others, or there are none
        for (nulls_first, filter) in [(false, "true"), (true, "true"), (false, "false"), (true, "false")] {
            let state = |x: &str, filter: &str| {
                format!(
                    "SELECT {} EXPORT_STATE AS s FROM v WHERE {filter}",
                    aggregate.replace('X', x)
                )
            };
            let (values, nulls) = (state(column, "true"), state("NULL", filter));
            let (first, second) = if nulls_first {
                (&nulls, &values)
            } else {
                (&values, &nulls)
            };
            let expected = over_all_rows(aggregate, column, nulls_first, filter);
            for union in ["UNION ALL", "UNION ALL BY NAME"] {
                let sql = format!("SELECT finalize(combine_aggr(s)) FROM ({first} {union} {second})");
                if combines {
                    assert_eq!(rows(&mut connection, &sql), rows(&mut connection, &expected), "{sql}");
                } else {
                    let error = connection.query(&sql).unwrap_err().to_string();
                    assert!(error.contains("Cannot cast an aggregate state"), "{sql}: {error}");
                }
            }
        }
    }
    // a NULL between them does not let states of different types mix
    for aggregate in ["sum(X)", "min(X)", "arg_min(X, i)"] {
        let state = |x: &str| format!("SELECT {} EXPORT_STATE AS s FROM v", aggregate.replace('X', x));
        let sql = format!(
            "SELECT finalize(combine_aggr(s)) FROM ({} UNION ALL {} UNION ALL {})",
            state("NULL"),
            state("b"),
            state("m")
        );
        let error = connection.query(&sql).unwrap_err().to_string();
        assert!(error.contains("Cannot cast an aggregate state"), "{sql}: {error}");
    }
}

#[test]
fn states_of_untyped_nulls_combine_in_a_table() {
    let path = std::env::temp_dir().join(format!("states_of_nulls_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut saved = Vec::new();
    {
        let db = Database::open(&path, false).unwrap();
        let mut connection = db.connect().unwrap();
        connection.query(VALUES).unwrap();
        for (at, (aggregate, column, combines)) in aggregates().into_iter().enumerate() {
            let state = |x: &str| format!("SELECT {} EXPORT_STATE AS s FROM v", aggregate.replace('X', x));
            for (table, first, second) in [
                (format!("values_{at}"), column, "NULL"),
                (format!("nulls_{at}"), "NULL", column),
            ] {
                let create = format!("CREATE TABLE {table} AS {}", state(first));
                connection.query(&create).unwrap();
                let inserted = connection.query(&format!("INSERT INTO {table} {}", state(second)));
                let nulls_first = first == "NULL";
                if !nulls_first {
                    let error = inserted.as_ref().err();
                    assert_eq!(inserted.is_ok(), combines, "{aggregate} of {column}: {error:?}");
                }
                // (a column made of the states of NULLs need not take the others, and that of `min` is no state)
                if inserted.is_ok() && !(nulls_first && matches!(aggregate, "min(X)" | "max(X)")) {
                    saved.push((table, over_all_rows(aggregate, column, nulls_first, "true")));
                }
            }
        }
        connection.query("CHECKPOINT").unwrap();
    }
    let db = Database::open(&path, false).unwrap();
    let mut connection = db.connect().unwrap();
    for (table, expected) in saved {
        let sql = format!("SELECT finalize(combine_aggr(s)) FROM {table}");
        assert_eq!(
            rows(&mut connection, &sql),
            rows(&mut connection, &expected),
            "{expected}"
        );
    }
    drop(connection);
    drop(db);
    let _ = std::fs::remove_file(&path);
}

/// Expressions that take the state `X` where `r` is 0 and the state `Y` where it is 1.
const CHOICES: &[&str] = &[
    "CASE WHEN r = 0 THEN X ELSE Y END",
    "CASE r WHEN 0 THEN X WHEN 1 THEN Y ELSE X END",
    "if(r = 0, X, Y)",
    "[X, Y][r + 1]",
    "array_value(X, Y)[r + 1]",
    "map([0, 1], [X, Y])[r]",
    "MAP {0: X, 1: Y}[r]",
    "(CASE WHEN r = 0 THEN {'s': X} ELSE {'s': Y} END).s",
    "(CASE WHEN r = 0 THEN [X] ELSE [Y] END)[1]",
    "[{'s': X}, {'s': Y}][r + 1].s",
    "(CASE WHEN r = 0 THEN MAP {1: X} ELSE MAP {1: Y} END)[1]",
    "flatten([[X], [Y]])[r + 1]",
];

/// Expressions that give the state `X`, and have a `Y` beside it.
const FIRST: &[&str] = &["COALESCE(X, Y)", "ifnull(X, Y)", "list_resize([X], 2, Y)[1]"];

/// Expressions of the states `X` and `Y` that take no states, as they begin with a type of NULL.
const NO_STATES: &[&str] = &[
    "list_concat([X], [Y])[r + 1]",
    "([X] || [Y])[r + 1]",
    "list_append([X], Y)[r + 1]",
    "list_prepend(X, [Y])[r + 1]",
    "nullif(X, Y)",
    "(SELECT list(v ORDER BY k) FROM (VALUES (0, X), (1, Y)) l(k, v))[r + 1]",
];

/// Expressions that compare the states `X` and `Y`.
const COMPARISONS: &[&str] = &[
    "X = Y",
    "X <> Y",
    "X < Y",
    "X IS DISTINCT FROM Y",
    "X IN (Y)",
    "X NOT IN (X, Y)",
    "X IN (SELECT Y)",
    "X = ANY (SELECT Y)",
    "X BETWEEN Y AND Y",
    "greatest(X, Y)",
    "least(X, Y)",
    "(X, 1) = (Y, 1)",
    "[X] = [Y]",
    "list_contains([X], Y)",
    "list_position([X], Y)",
    "list_has_any([X], [Y])",
    "list_has_all([X], [Y])",
    "list_intersect([X], [Y])",
];

/// Queries of the states `x` and `y` of the table `st` that have both in one column, `x` first.
const QUERIES: &[&str] = &[
    "SELECT finalize(s) FROM (SELECT x AS s FROM st UNION ALL SELECT y FROM st)",
    "SELECT finalize(s.f) FROM (SELECT {'f': x} AS s FROM st UNION ALL SELECT {'f': y} FROM st)",
    "SELECT finalize(s[1]) FROM (SELECT [x] AS s FROM st UNION ALL BY NAME SELECT [y] AS s FROM st)",
    "SELECT finalize(s) FROM (SELECT unnest([x, y]) AS s FROM st)",
    "WITH RECURSIVE c(k, s) AS (SELECT 0, x FROM st UNION ALL SELECT k + 1, y FROM c, st WHERE k < 1) \
     SELECT finalize(s) FROM c ORDER BY k",
    "SELECT finalize(s) FROM (UNPIVOT (SELECT x, y FROM st) ON x, y INTO NAME n VALUE s) ORDER BY n",
    "SELECT finalize(lag(x, r, y) OVER (ORDER BY r DESC)) FROM st, (VALUES (1), (0)) q(r) ORDER BY r",
];

/// `expression` of the columns `x` and `y`.
fn of_columns(expression: &str) -> String {
    let words = expression.replace("ANY (", "SOME (").replace("BY ", "by ");
    words.replace('X', "x").replace('Y', "y")
}

/// What `sql` gives, or its error.
fn outcome(connection: &mut Connection, sql: &str) -> Result<Vec<String>, String> {
    connection.query(sql).map_err(|e| e.to_string())?;
    Ok(rows(connection, sql))
}

/// Makes the table `st` of one row with the states of `x` and `y`.
fn save_states(connection: &mut Connection, x: &str, y: &str) {
    let sql = format!("CREATE OR REPLACE TABLE st AS SELECT {x} AS x, {y} AS y FROM range(4) t(i)");
    connection.query(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

#[test]
fn states_of_different_aggregates_have_no_common_type() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    let mut wrong = Vec::new();
    for (a, b) in [
        ("sum(i::DECIMAL(9, 1))", "sum(i::DECIMAL(9, 3))"),
        ("sum(i::DECIMAL(9, 1))", "max(i::INTEGER)"),
        ("avg(i::DECIMAL(9, 1))", "avg(i::DECIMAL(9, 3))"),
        ("arg_max(i, 'a')", "arg_max(i, 'a' COLLATE nocase)"),
        ("string_agg(i, ',')", "string_agg(i, ',' ORDER BY i)"),
        ("min({'a': i})", "min({'b': i})"),
        ("sum(i)", "avg(i)"),
    ] {
        let (a, b) = (format!("{a} EXPORT_STATE"), format!("{b} EXPORT_STATE"));
        for (x, y) in [(&a, &b), (&b, &a)] {
            save_states(&mut connection, x, y);
            let mut queries: Vec<String> = QUERIES.iter().map(|query| query.to_string()).collect();
            for expression in CHOICES.iter().chain(FIRST).chain(NO_STATES) {
                let expression = of_columns(expression);
                queries.push(format!("SELECT finalize({expression}) FROM st, (VALUES (0), (1)) q(r)"));
            }
            for expression in COMPARISONS {
                let expression = of_columns(expression);
                queries.push(format!("SELECT {expression} FROM st"));
            }
            queries.push("SELECT finalize(cast_to_type(y, x)) FROM st".into());
            queries.push("SELECT finalize(cast_to_type([y], [x])[1]) FROM st".into());
            queries.push("SELECT finalize(replace_type(y, y, x)) FROM st".into());
            for old in [false, true] {
                connection.query(&format!("SET old_implicit_casting = {old}")).unwrap();
                for sql in &queries {
                    match outcome(&mut connection, sql) {
                        Ok(rows) => wrong.push(format!("{x}, {y}, {old}: {sql} gives {rows:?}")),
                        Err(error) if error.contains("INTERNAL") => wrong.push(format!("{x}, {y}: {sql}: {error}")),
                        Err(_) => {}
                    }
                }
            }
            connection.query("RESET old_implicit_casting").unwrap();
            // into a column of the states of `x`
            connection
                .query("CREATE OR REPLACE TABLE column_of_x AS SELECT 1 AS k, x AS s, {'f': x} AS f FROM st")
                .unwrap();
            connection.query("CREATE UNIQUE INDEX i ON column_of_x (k)").unwrap();
            for sql in [
                "INSERT INTO column_of_x (s) SELECT y FROM st",
                "INSERT INTO column_of_x (f) SELECT {'f': y} FROM st",
                "INSERT INTO column_of_x (s) VALUES ((SELECT y FROM st))",
                "INSERT INTO column_of_x (k, s) SELECT 1, x FROM st ON CONFLICT (k) DO UPDATE SET s = (SELECT y FROM st)",
                "UPDATE column_of_x SET s = (SELECT y FROM st)",
                "UPDATE column_of_x SET s = y FROM st",
                "UPDATE column_of_x SET f = {'f': y} FROM st",
                "MERGE INTO column_of_x USING st ON true WHEN MATCHED THEN UPDATE SET s = y",
                "MERGE INTO column_of_x USING st ON false WHEN NOT MATCHED THEN INSERT (s) VALUES (y)",
            ] {
                match connection.query(sql) {
                    Ok(_) => wrong.push(format!("{x}, {y}: {sql} succeeds")),
                    Err(error) if error.to_string().contains("INTERNAL") => {
                        wrong.push(format!("{x}, {y}: {sql}: {error}"));
                    }
                    Err(_) => {}
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} are wrong:\n{}", wrong.len(), wrong.join("\n"));
    // a number does not become a STRUCT, nor the other way round, but an empty state goes with either
    for (a, b) in [("{'a': 3}", "{'a': {'a': 5}}"), ("{'a': {'a': 5}}", "{'a': 3}")] {
        let states = |filter: bool| {
            format!(
                "SELECT finalize(combine_aggr(s)) = {a} FROM (SELECT min({a}) EXPORT_STATE AS s UNION ALL SELECT \
                 min({b}) EXPORT_STATE WHERE {filter})"
            )
        };
        assert_eq!(rows(&mut connection, &states(false)), ["true"], "{a}, {b}");
        connection.query(&states(true)).unwrap_err();
    }
    // the errors are those of types that don't mix
    save_states(
        &mut connection,
        "sum(i::DECIMAL(9, 1)) EXPORT_STATE",
        "max(i) EXPORT_STATE",
    );
    for (expression, message) in [
        ("CASE WHEN true THEN x ELSE y END", "in CASE expression"),
        ("COALESCE(x, y)", "in COALESCE operator"),
        ("x IN (y)", "in IN clause"),
        ("[x, y]", "No function matches"),
        ("list_concat([x], [y])", "Cannot concatenate lists"),
    ] {
        let error = connection
            .query(&format!("SELECT {expression} FROM st"))
            .unwrap_err()
            .to_string();
        assert!(error.contains(message), "{expression}: {error}");
    }
}

#[test]
fn states_that_go_together_have_a_common_type() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    let mut wrong = Vec::new();
    for (a, b) in [
        ("sum(i::INTEGER) EXPORT_STATE", "sum(i * 10) EXPORT_STATE"),
        ("sum(i::SMALLINT) EXPORT_STATE", "sum(i * 10) EXPORT_STATE"),
        ("avg(i::SMALLINT) EXPORT_STATE", "avg(i * 10) EXPORT_STATE"),
        ("max(i::INTEGER) EXPORT_STATE", "max(i * 10) EXPORT_STATE"),
        ("min({'a': i::INTEGER}) EXPORT_STATE", "min({'a': i * 10}) EXPORT_STATE"),
        (
            "sum(i::DECIMAL(9, 1)) EXPORT_STATE",
            "sum((i * 2.5)::DECIMAL(9, 1)) EXPORT_STATE",
        ),
        ("arg_max('z' || i, i) EXPORT_STATE", "arg_max(NULL, i) EXPORT_STATE"),
        ("list(i::DECIMAL(9, 1)) EXPORT_STATE", "list(NULL) EXPORT_STATE"),
        (
            "approx_quantile(i, 0.5) EXPORT_STATE",
            "approx_quantile(NULL, 0.5) EXPORT_STATE",
        ),
        // a sum of DOUBLEs as versions up to 0.2.1 saved it
        (
            "sum(i / 4) EXPORT_STATE",
            "to_aggregate_state(2.5::DOUBLE, 'sum', ['DOUBLE'])",
        ),
    ] {
        for (x, y) in [(a, b), (b, a)] {
            save_states(&mut connection, x, y);
            let value =
                |c: &mut Connection, state: &str| rows(c, &format!("SELECT finalize({state}) FROM st")).remove(0);
            let both = vec![value(&mut connection, "x"), value(&mut connection, "y")];
            let mut queries: Vec<(String, Vec<String>)> =
                QUERIES.iter().map(|query| (query.to_string(), both.clone())).collect();
            for expression in CHOICES {
                let expression = of_columns(expression);
                let sql = format!("SELECT finalize({expression}) FROM st, (VALUES (0), (1)) q(r) ORDER BY r");
                queries.push((sql, both.clone()));
            }
            for expression in ["COALESCE(x, x, y)", "list_resize([x], 2, y)[1]"] {
                queries.push((format!("SELECT finalize({expression}) FROM st"), both[..1].to_vec()));
            }
            // a column whose type the first state decides need not take others after the state of a NULL
            let after_null = x.contains("NULL");
            for (sql, mut expected) in queries {
                if sql.contains("UNPIVOT") {
                    expected.retain(|value| value != "NULL");
                }
                if sql.contains("COALESCE") && expected[0] == "NULL" {
                    expected.clone_from(&both);
                    expected.remove(0);
                }
                let found = outcome(&mut connection, &sql);
                let refused = found
                    .as_ref()
                    .is_err_and(|error| error.contains("Cannot cast an aggregate state"));
                let decides = sql.contains("RECURSIVE") || sql.contains("list_resize") || sql.contains("lag(");
                if found.as_ref() != Ok(&expected) && !(after_null && decides && refused) {
                    wrong.push(format!("{x}, {y}: {sql} gives {found:?}, not {expected:?}"));
                }
            }
            for sql in [
                "INSERT INTO column_of_x SELECT y FROM st",
                "INSERT INTO column_of_x VALUES ((SELECT y FROM st))",
                "UPDATE column_of_x SET s = y FROM st",
                "MERGE INTO column_of_x USING st ON true WHEN MATCHED THEN UPDATE SET s = y",
                "MERGE INTO column_of_x USING st ON false WHEN NOT MATCHED THEN INSERT VALUES (y)",
            ] {
                connection
                    .query("CREATE OR REPLACE TABLE column_of_x AS SELECT x AS s FROM st")
                    .unwrap();
                let found = connection
                    .query(sql)
                    .map_err(|e| e.to_string())
                    .and_then(|_| outcome(&mut connection, "SELECT finalize(s) FROM column_of_x ORDER BY rowid"))
                    .map(|mut rows| rows.pop());
                if found != Ok(Some(both[1].clone())) && !(after_null && found.is_err()) {
                    wrong.push(format!("{x}, {y}: {sql} gives {found:?}, not {:?}", both[1]));
                }
            }
            for expression in COMPARISONS {
                let sql = format!("SELECT {} FROM st", of_columns(expression));
                if let Err(error) = outcome(&mut connection, &sql) {
                    wrong.push(format!("{x}, {y}: {sql}: {error}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} are wrong:\n{}", wrong.len(), wrong.join("\n"));
}
