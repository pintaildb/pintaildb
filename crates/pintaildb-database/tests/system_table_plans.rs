//! Queries that read a system table more than once list it once, and share what they compute from it.

use pintaildb_database::{ClientContext, DatabaseInstance};

fn rows(context: &mut ClientContext, sql: &str) -> Vec<Vec<String>> {
    let result = context.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect()
        })
        .collect()
}

#[test]
fn a_system_table_read_several_times_has_the_same_rows_each_time() {
    let mut context = ClientContext::new(DatabaseInstance::new());
    context
        .query("CREATE SCHEMA s; CREATE TABLE a (i INTEGER PRIMARY KEY, j VARCHAR); CREATE TABLE s.b (k DOUBLE); CREATE VIEW v AS FROM a")
        .unwrap();
    // each reads other columns of it, with other filters
    let sql = "SELECT t.table_name, c.column_name, (SELECT count(*) FROM pintaildb_columns() d WHERE d.table_oid = t.table_oid)
               FROM pintaildb_tables() t JOIN pintaildb_columns() c ON c.table_oid = t.table_oid
               WHERE t.table_name IN (SELECT table_name FROM pintaildb_tables() WHERE schema_name IN ('main', 's'))
               ORDER BY ALL";
    assert_eq!(
        rows(&mut context, sql),
        [["a", "i", "2"], ["a", "j", "2"], ["b", "k", "1"]]
    );
    // the next statement sees what changed, also in one batch
    context
        .query("ALTER TABLE s.b ADD COLUMN l INTEGER; DROP VIEW v; DROP TABLE a")
        .unwrap();
    assert_eq!(rows(&mut context, sql), [["b", "k", "2"], ["b", "l", "2"]]);
    context.query("PREPARE p AS SELECT table_name FROM pintaildb_tables() UNION SELECT table_name FROM pintaildb_tables() ORDER BY 1").unwrap();
    assert_eq!(rows(&mut context, "EXECUTE p"), [["b"]]);
    context.query("CREATE TABLE c (i INTEGER)").unwrap();
    assert_eq!(rows(&mut context, "EXECUTE p"), [["b"], ["c"]]);
}

#[test]
fn equal_parts_over_system_tables_run_once() {
    let mut context = ClientContext::new(DatabaseInstance::new());
    context
        .query("CREATE TABLE a (i INTEGER); CREATE TABLE b (i INTEGER)")
        .unwrap();
    let mut plan = |left: usize, right: usize| {
        let part = |columns: usize| {
            format!(
                "SELECT schema_name, count(*) n FROM pintaildb_tables() WHERE column_count > {columns} GROUP BY ALL"
            )
        };
        let sql = format!(
            "EXPLAIN SELECT * FROM ({}) x JOIN ({}) y ON x.n = y.n",
            part(left),
            part(right)
        );
        rows(&mut context, &sql).concat().concat()
    };
    assert!(plan(0, 0).contains("CTE"), "{}", plan(0, 0));
    assert!(!plan(0, 1).contains("CTE"), "{}", plan(0, 1));
}

#[test]
fn a_statement_that_changes_the_catalog_lists_what_was_there_before_it() {
    let mut context = ClientContext::new(DatabaseInstance::new());
    let tables = "SELECT string_agg(table_name, ' ' ORDER BY table_name) FROM pintaildb_tables()";
    context.query("CREATE TABLE a (i INTEGER)").unwrap();
    context
        .query("CREATE TABLE b AS SELECT x.table_name, y.column_count FROM pintaildb_tables() x JOIN pintaildb_tables() y USING (table_oid)")
        .unwrap();
    assert_eq!(rows(&mut context, "FROM b"), [["a", "1"]]);
    context
        .query("CREATE TEMP TABLE c AS SELECT count(*) n FROM pintaildb_tables() x, pintaildb_tables() y")
        .unwrap();
    assert_eq!(rows(&mut context, "FROM c"), [["4"]]);
    assert_eq!(rows(&mut context, tables), [["a b c"]]);
    // the body of a macro is bound again by each statement
    context
        .query(&format!("CREATE TEMP MACRO listed() AS ({tables})"))
        .unwrap();
    assert_eq!(rows(&mut context, "SELECT listed(), listed()"), [["a b c", "a b c"]]);
    context
        .query("BEGIN; CREATE TABLE d AS SELECT listed() AS l; DROP TABLE a")
        .unwrap();
    assert_eq!(rows(&mut context, "SELECT l, listed() FROM d"), [["a b c", "b c d"]]);
    context.query("ROLLBACK").unwrap();
    assert_eq!(rows(&mut context, "SELECT listed(), listed()"), [["a b c", "a b c"]]);
}

#[test]
fn the_catalogs_of_one_statement_are_listed_apart() {
    let folder = std::env::temp_dir().join(format!("pintaildb_system_table_plans_{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let file = |name: &str| folder.join(format!("{name}.db")).display().to_string();
    for (name, tables) in [("one", 1), ("two", 2), ("three", 3)] {
        let mut context = ClientContext::new(DatabaseInstance::new());
        context.query(&format!("ATTACH '{}' AS f; USE f", file(name))).unwrap();
        for table in 0..tables {
            context
                .query(&format!("CREATE TABLE {name}_{table} (i INTEGER)"))
                .unwrap();
        }
        context
            .query(&format!("CREATE VIEW v AS SELECT string_agg(table_name, ' ' ORDER BY table_name) AS l FROM pintaildb_tables() WHERE database_name = '{name}'"))
            .unwrap();
    }
    let mut context = ClientContext::new(DatabaseInstance::new());
    let names = ["one", "two", "three"];
    for name in names {
        context.query(&format!("ATTACH '{}' AS {name}", file(name))).unwrap();
    }
    let read = |name: &str| format!("SELECT '{name}', l FROM {name}.v");
    let apart = names.map(|name| rows(&mut context, &read(name)).concat());
    assert_eq!(apart[2], ["three", "three_0 three_1 three_2"]);
    let together = [names, names]
        .concat()
        .into_iter()
        .map(read)
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    assert_eq!(rows(&mut context, &together), [apart.clone(), apart].concat());
    drop(context);
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn views_of_several_databases_list_each_database_once() {
    let folder = std::env::temp_dir().join(format!("pintaildb_view_lists_{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let mut context = ClientContext::new(DatabaseInstance::new());
    let names = ["one", "two", "three"];
    for name in names {
        let file = folder.join(format!("{name}.db")).display().to_string();
        context.query(&format!("ATTACH '{file}' AS {name}")).unwrap();
        context
            .query(&format!(
                "CREATE TABLE {name}.t_{name} (c_{name} INTEGER); CREATE SCHEMA {name}.s_{name}"
            ))
            .unwrap();
        for (view, column, list) in [
            ("tables", "database_name || '.' || table_name", "pintaildb_tables()"),
            (
                "columns",
                "database_name || '.' || column_name",
                "pintaildb_columns() WHERE column_name LIKE 'c_%'",
            ),
            (
                "schemas",
                "database_name || '.' || schema_name",
                "pintaildb_schemas() WHERE NOT internal",
            ),
            (
                "views",
                "database_name || '.' || view_name || column_count",
                "pintaildb_views() WHERE NOT internal AND view_name = 'tables'",
            ),
        ] {
            context
                .query(&format!(
                    "CREATE VIEW {name}.{view} AS SELECT string_agg({column}, ' ' ORDER BY {column}) AS l FROM {list}"
                ))
                .unwrap();
        }
    }
    context
        .query("CREATE TABLE m (c_m INTEGER); CREATE TEMP TABLE p (c_p INTEGER)")
        .unwrap();
    let mut check = |view: &str, expected: &str| {
        for list in [vec!["one"], vec!["one", "two"], vec!["three", "one", "two"]] {
            let parts: Vec<String> = list.iter().map(|name| format!("SELECT l FROM {name}.{view}")).collect();
            let sql = parts.join(" UNION ALL ");
            assert_eq!(rows(&mut context, &sql), vec![[expected]; list.len()], "{sql}");
            // next to a table of the connection's own database
            let sql = format!("SELECT l FROM ({sql}) LEFT JOIN m ON true");
            assert_eq!(rows(&mut context, &sql), vec![[expected]; list.len()], "{sql}");
        }
        context.query("BEGIN; CREATE TABLE n (c_n INTEGER)").unwrap();
        let sql = format!("SELECT x.l, y.l FROM one.{view} x, two.{view} y LEFT JOIN n ON true");
        let found = rows(&mut context, &sql).concat();
        context.query("ROLLBACK").unwrap();
        found
    };
    let tables = "memory.m one.t_one temp.p three.t_three two.t_two";
    let changed = "memory.m memory.n one.t_one temp.p three.t_three two.t_two";
    assert_eq!(check("tables", tables), [changed, changed]);
    let columns = "memory.c_m one.c_one temp.c_p three.c_three two.c_two";
    let changed = "memory.c_m memory.c_n one.c_one temp.c_p three.c_three two.c_two";
    assert_eq!(check("columns", columns), [changed, changed]);
    let schemas = "one.s_one three.s_three two.s_two";
    assert_eq!(check("schemas", schemas), [schemas, schemas]);
    let views = "one.tables1 three.tables1 two.tables1";
    assert_eq!(check("views", views), [views, views]);
    drop(context);
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn views_list_databases_with_equal_names_and_a_read_only_one() {
    let folder = std::env::temp_dir().join(format!("pintaildb_equal_names_{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let file = |name: &str| folder.join(format!("{name}.db")).display().to_string();
    // the same schemas, tables and views in each; only the columns tell them apart
    for (name, columns) in [
        ("one", "a INTEGER"),
        ("two", "a INTEGER, b INTEGER"),
        ("three", "a INTEGER, b INTEGER, c INTEGER"),
    ] {
        let mut context = ClientContext::new(DatabaseInstance::new());
        context
            .query(&format!(
                "ATTACH '{}' AS f; USE f; CREATE SCHEMA s; CREATE TABLE s.t ({columns})",
                file(name)
            ))
            .unwrap();
        context
            .query("CREATE VIEW s.v AS SELECT string_agg(database_name || '.' || schema_name || '.' || table_name || column_count, ' ' ORDER BY database_name) AS l FROM pintaildb_tables()")
            .unwrap();
    }
    let mut context = ClientContext::new(DatabaseInstance::new());
    let check = |context: &mut ClientContext, names: &[&str], expected: &str| {
        for first in names {
            for second in names {
                let sql = format!("SELECT x.l, y.l FROM {first}.s.v x, {second}.s.v y");
                assert_eq!(rows(context, &sql), [[expected, expected]], "{sql}");
            }
        }
        let all: Vec<String> = names.iter().map(|name| format!("SELECT l FROM {name}.s.v")).collect();
        let sql = all.join(" UNION ALL ");
        assert_eq!(rows(context, &sql), vec![[expected]; names.len()], "{sql}");
    };
    context.query(&format!("ATTACH '{}' AS one", file("one"))).unwrap();
    context
        .query(&format!("ATTACH '{}' AS two (READ_ONLY)", file("two")))
        .unwrap();
    check(&mut context, &["one", "two"], "one.s.t1 two.s.t2");
    context.query(&format!("ATTACH '{}' AS three", file("three"))).unwrap();
    let three = "one.s.t1 three.s.t3 two.s.t2";
    check(&mut context, &["one", "two", "three"], three);
    // whichever of them is in use
    for name in ["two", "three"] {
        context.query(&format!("USE {name}")).unwrap();
        check(&mut context, &["one", "two", "three"], three);
    }
    drop(context);
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn show_in_views_of_several_databases_looks_in_the_right_one() {
    let mut context = ClientContext::new(DatabaseInstance::new());
    for name in ["one", "two"] {
        context
            .query(&format!("ATTACH ':memory:' AS {name}; CREATE SCHEMA {name}.s_{name}"))
            .unwrap();
        context
            .query(&format!("CREATE TABLE {name}.s_{name}.t_{name} (i INTEGER)"))
            .unwrap();
    }
    for (name, other) in [("one", "two"), ("two", "one")] {
        for (view, from) in [
            ("own", format!("s_{name}")),
            ("other", other.to_string()),
            ("nested", format!("{other}.s_{other}")),
        ] {
            context
                .query(&format!(
                    "CREATE VIEW {name}.{view} AS SELECT string_agg(name, ' ' ORDER BY name) AS l FROM (SHOW TABLES FROM {from})"
                ))
                .unwrap();
        }
    }
    let expected = [
        ("one.own", "t_one"),
        ("two.own", "t_two"),
        ("one.other", "nested other own t_two"),
        ("two.other", "nested other own t_one"),
        ("one.nested", "t_two"),
        ("two.nested", "t_one"),
    ];
    for (x, in_x) in expected {
        assert_eq!(rows(&mut context, &format!("SELECT l FROM {x}")), [[in_x]], "{x}");
        for (y, in_y) in expected {
            let sql = format!("SELECT x.l, y.l FROM {x} x, {y} y");
            assert_eq!(rows(&mut context, &sql), [[in_x, in_y]], "{sql}");
        }
    }
}

#[test]
fn lists_show_what_the_transaction_changed_in_any_database() {
    let database = DatabaseInstance::new();
    let mut context = ClientContext::new(database.clone());
    for name in ["one", "two"] {
        context
            .query(&format!(
                "ATTACH ':memory:' AS {name}; CREATE TABLE {name}.t (i INTEGER)"
            ))
            .unwrap();
    }
    let list = |function: &str, column: &str| {
        format!(
            "SELECT string_agg(database_name || '.' || {column}, ' ' ORDER BY database_name || '.' || {column}) AS l FROM {function}() WHERE NOT internal"
        )
    };
    let (tables, schemas) = (
        list("pintaildb_tables", "table_name"),
        list("pintaildb_schemas", "schema_name"),
    );
    let columns =
        "SELECT string_agg(database_name || '.' || column_name, ' ' ORDER BY database_name || '.' || column_name) AS l
                   FROM pintaildb_columns() WHERE NOT internal AND table_name <> 'v'";
    for name in ["one", "two"] {
        context.query(&format!("CREATE VIEW {name}.v AS {tables}")).unwrap();
    }
    context.query("CREATE TEMP TABLE here AS SELECT 1 AS i").unwrap();
    context.query(&format!("PREPARE p AS {tables}")).unwrap();
    let mut other = ClientContext::new(database);
    let all = [
        tables.as_str(),
        "SELECT l FROM two.v",
        "EXECUTE p",
        // in the changed database itself: alone, and where the statement is one of another database
        "SELECT l FROM one.v",
        "SELECT x.l FROM one.v x, two.v y",
        "SELECT y.l FROM two.v x, one.v y",
        "SELECT l FROM here, one.v",
    ];
    let check = |context: &mut ClientContext, in_one: &str| {
        for sql in all {
            assert_eq!(rows(context, sql), [[format!("{in_one} temp.here two.t")]], "{sql}");
        }
    };
    context
        .query("BEGIN; CREATE SCHEMA one.s; CREATE TABLE one.s.x (j INTEGER); ALTER TABLE one.t ADD COLUMN k INTEGER")
        .unwrap();
    check(&mut context, "one.t one.x");
    assert_eq!(rows(&mut context, columns), [["one.i one.j one.k temp.i two.i"]]);
    assert_eq!(rows(&mut context, &schemas), [["one.s"]]);
    assert_eq!(rows(&mut context, "SELECT name FROM (SHOW TABLES FROM one.s)"), [["x"]]);
    // nobody else sees it before the commit
    for sql in [tables.as_str(), "SELECT l FROM two.v"] {
        assert_eq!(rows(&mut other, sql), [["one.t two.t"]], "{sql}");
    }
    assert_eq!(rows(&mut other, columns), [["one.i two.i"]]);
    // the temporary tables are still there once
    context.query("CREATE TEMP TABLE p1 (i INTEGER)").unwrap();
    assert_eq!(
        rows(&mut context, "SELECT l FROM two.v"),
        [["one.t one.x temp.here temp.p1 two.t"]]
    );
    context.query("ROLLBACK").unwrap();
    check(&mut context, "one.t");
    context
        .query("BEGIN; DROP TABLE one.t; CREATE TABLE one.y (i INTEGER)")
        .unwrap();
    check(&mut context, "one.y");
    assert_eq!(rows(&mut other, &tables), [["one.t two.t"]]);
    context.query("COMMIT").unwrap();
    check(&mut context, "one.y");
    assert_eq!(rows(&mut other, &tables), [["one.y two.t"]]);
    // a database it only read stays as it was then, for the lists as for what can be read
    context.query("BEGIN").unwrap();
    assert_eq!(rows(&mut context, "SELECT count(*) FROM here, one.y"), [["0"]]);
    other.query("CREATE TABLE one.z (i INTEGER)").unwrap();
    check(&mut context, "one.y");
    assert!(context.query("SELECT count(*) FROM here, one.z").is_err());
    context.query("ROLLBACK").unwrap();
    check(&mut context, "one.y one.z");
}
