//! Names without a qualification in a statement that also names an attached database: they follow the connection's
//! search path, which that database is not on unless it was put there. Views find the entries of their own database.
//! The expected results are those of DuckDB 2.0.1.

use pintaildb::{Connection, DataChunk, Database, LogicalType};

fn text(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let rows: Vec<String> = (0..result.row_count())
        .map(|row| {
            let values: Vec<String> = (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect();
            values.join("|")
        })
        .collect();
    rows.join("\n")
}

fn check(connection: &mut Connection, cases: &[(&str, &str)]) {
    for (sql, expected) in cases {
        assert_eq!(text(connection, sql), *expected, "{sql}");
    }
}

fn fails(connection: &mut Connection, cases: &[(&str, &str)]) {
    for (sql, message) in cases {
        match connection.query(sql) {
            Ok(_) => panic!("{sql}: no error"),
            Err(error) => assert!(error.to_string().contains(message), "{sql}: {error}"),
        }
    }
}

/// `second` has one of everything, and macros named like built-in functions.
fn connection() -> Connection {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in [
        "ATTACH ':memory:' AS second",
        "CREATE TABLE second.anchor AS SELECT 1 AS i",
        "CREATE MACRO second.abs(a) AS 'second'",
        "CREATE MACRO second.sum(a) AS 'second'",
        "CREATE MACRO second.only_there(a) AS 'second'",
        "CREATE MACRO second.range(a) AS TABLE SELECT 'second' AS x",
        "CREATE MACRO second.rows_there() AS TABLE SELECT 'second' AS x",
        "CREATE TABLE second.t AS SELECT 2 AS i",
        "CREATE VIEW second.v AS SELECT 3 AS i",
        "CREATE TYPE second.mood AS ENUM ('x')",
        "CREATE SEQUENCE second.seq START 20",
    ] {
        text(&mut connection, sql);
    }
    connection
}

#[test]
fn macros_of_an_attached_database_need_its_name() {
    let mut c = connection();
    text(&mut c, "CREATE TABLE second.made AS SELECT abs(-1) AS a");
    check(
        &mut c,
        &[
            ("SELECT abs(-1), second.abs(-1)", "1|second"),
            ("SELECT abs(-1), i FROM second.anchor", "1|1"),
            ("SELECT i, (SELECT abs(-1)) FROM second.anchor", "1|1"),
            ("SELECT sum(i), second.sum(1) FROM second.anchor", "1|second"),
            ("SELECT * FROM range(1), second.anchor", "0|1"),
            ("SELECT * FROM second.range(1)", "second"),
            ("FROM second.made", "1"),
        ],
    );
    text(&mut c, "INSERT INTO second.anchor SELECT abs(-7)");
    text(&mut c, "UPDATE second.anchor SET i = abs(-8) WHERE i = abs(-7)");
    check(&mut c, &[("SELECT i FROM second.anchor ORDER BY i", "1\n8")]);
    text(&mut c, "DELETE FROM second.anchor WHERE i = abs(-8)");
    check(&mut c, &[("SELECT i FROM second.anchor", "1")]);
    // but the expression of an ALTER finds what the schema of the table has first, as newer versions of the baseline do
    text(&mut c, "ALTER TABLE second.anchor ALTER i TYPE VARCHAR USING abs(i)");
    check(&mut c, &[("SELECT i FROM second.anchor", "second")]);
    // a macro of the default database and a temporary one come before the built-in, but not before a qualified one
    text(&mut c, "CREATE MACRO abs(a) AS 'memory'");
    text(&mut c, "CREATE TEMP MACRO only_there(a) AS 'temp'");
    check(
        &mut c,
        &[
            ("SELECT abs(1), second.abs(1)", "memory|second"),
            ("SELECT only_there(1), second.only_there(1)", "temp|second"),
        ],
    );
}

#[test]
fn other_entries_of_an_attached_database_need_its_name() {
    let mut c = connection();
    fails(
        &mut c,
        &[
            ("SELECT only_there(1), second.abs(1)", "only_there does not exist"),
            ("SELECT * FROM rows_there(), second.anchor", "rows_there does not exist"),
            ("SELECT * FROM t, second.anchor", "Table with name t does not exist"),
            (
                "SELECT * FROM t WHERE second.abs(1) = 'second'",
                "Table with name t does not exist",
            ),
            (
                "INSERT INTO second.anchor SELECT i FROM t",
                "Table with name t does not exist",
            ),
            ("SELECT * FROM v, second.anchor", "Table with name v does not exist"),
            (
                "SELECT 'x'::mood, i FROM second.anchor",
                "Type with name mood does not exist",
            ),
            (
                "SELECT 'x'::mood, 'x'::second.mood",
                "Type with name mood does not exist",
            ),
            (
                "SELECT nextval('seq'), i FROM second.anchor",
                "Sequence with name seq does not exist",
            ),
        ],
    );
    check(
        &mut c,
        &[
            ("SELECT t.i, v.i FROM second.t, second.v", "2|3"),
            ("SELECT 'x'::second.mood, nextval('second.seq')", "x|20"),
            ("WITH t AS (SELECT 5 AS i) SELECT t.i FROM t, second.anchor", "5"),
        ],
    );
    // a temporary table does not take the place of a table named with its database
    text(&mut c, "CREATE TEMP TABLE t AS SELECT 9 AS i");
    check(
        &mut c,
        &[
            ("SELECT i FROM second.t", "2"),
            ("SELECT t.i FROM t, second.anchor", "9"),
        ],
    );
}

#[test]
fn definitions_look_in_their_own_database() {
    let mut c = connection();
    for sql in [
        "CREATE TABLE second.defined(m mood, n INT DEFAULT nextval('seq'), a VARCHAR DEFAULT abs(-1))",
        "INSERT INTO second.defined(m) VALUES ('x')",
        "CREATE VIEW second.view_there AS SELECT abs(-1) AS a, only_there(1) AS o, i FROM t",
    ] {
        text(&mut c, sql);
    }
    check(
        &mut c,
        &[
            ("FROM second.defined", "x|20|second"),
            ("FROM second.view_there", "second|second|2"),
            ("SELECT abs(-1), a FROM second.view_there", "1|second"),
        ],
    );
    text(&mut c, "USE second");
    check(
        &mut c,
        &[
            ("SELECT abs(-1), only_there(1), 'x'::mood", "second|second|x"),
            ("SELECT * FROM t, v, rows_there(), range(1)", "2|3|second|second"),
            ("SELECT abs(-1), i FROM second.anchor", "second|1"),
            ("FROM view_there", "second|second|2"),
        ],
    );
}

#[test]
fn views_read_their_own_database() {
    let mut c = connection();
    for sql in [
        "ATTACH ':memory:' AS third",
        "CREATE OR REPLACE TABLE second.t AS SELECT 'second' AS x",
        "CREATE TABLE third.t AS SELECT 'third' AS x",
        "CREATE TABLE t AS SELECT 'memory' AS x",
        "CREATE MACRO third.abs(a) AS 'third'",
        "CREATE VIEW mv AS SELECT x, abs(-1)::VARCHAR AS a FROM t",
        "CREATE TEMP VIEW temporary AS SELECT x, abs(-1)::VARCHAR AS a FROM t",
        "CREATE VIEW second.sv AS SELECT x, abs(-1) AS a FROM t",
        "CREATE VIEW third.tv AS SELECT x, abs(-1) AS a FROM t",
        "CREATE TABLE second.copied(x VARCHAR, a VARCHAR)",
        "INSERT INTO second.copied SELECT * FROM mv",
        "INSERT INTO second.copied SELECT * FROM third.tv",
    ] {
        text(&mut c, sql);
    }
    check(
        &mut c,
        &[
            ("SELECT * FROM mv, second.anchor", "memory|1|1"),
            ("SELECT * FROM temporary, second.anchor", "memory|1|1"),
            ("SELECT * FROM second.anchor, third.tv", "1|third|third"),
            (
                "SELECT * FROM mv, second.sv, third.tv",
                "memory|1|second|second|third|third",
            ),
            (
                "SELECT * FROM third.tv, second.sv, mv",
                "third|third|second|second|memory|1",
            ),
            ("FROM second.copied", "memory|1\nthird|third"),
        ],
    );
}

#[test]
fn a_search_path_with_an_attached_database() {
    let mut c = connection();
    text(&mut c, "SET search_path = 'memory,second'");
    check(
        &mut c,
        &[
            ("SELECT abs(-1), only_there(1)", "second|second"),
            ("SELECT abs(-1), only_there(1), i FROM second.anchor", "second|second|1"),
            ("SELECT t.i, a.i FROM t, second.anchor a", "2|1"),
            ("SELECT i FROM v", "3"),
            ("SELECT * FROM rows_there()", "second"),
            ("SELECT 'x'::mood, nextval('seq')", "x|20"),
            ("SELECT 'x'::mood, i FROM second.anchor", "x|1"),
        ],
    );
    text(&mut c, "RESET search_path");
    // the schema that was set is one of the default database, also in a statement that names another one
    for sql in [
        "CREATE SCHEMA h",
        "CREATE MACRO h.hm(a) AS 'h'",
        "CREATE MACRO h.abs(a) AS 'h'",
        "CREATE TABLE h.ht AS SELECT 9 AS i",
        "SET schema = 'h'",
    ] {
        text(&mut c, sql);
    }
    check(
        &mut c,
        &[
            ("SELECT hm(1), abs(1), second.abs(1)", "h|h|second"),
            ("SELECT ht.i, a.i FROM ht, second.anchor a", "9|1"),
        ],
    );
}

/// DuckDB refuses these macros, or fails when they are called from another database; here they found the entries of their
/// database before, and still do. A built-in function comes first, as in DuckDB.
#[test]
fn macros_find_the_entries_of_their_own_database() {
    let folder = std::env::temp_dir().join(format!("pintaildb-attached-names-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("macros.db");
    let _ = std::fs::remove_file(&file);
    let attach = format!("ATTACH '{}' AS second", file.display());
    let calls = [
        ("SELECT second.uses(1)", "second"),
        ("SELECT second.uses_twice(1), abs(-1)", "second|1"),
        ("SELECT second.built_in(-1)", "1"),
        ("SELECT * FROM second.reads()", "2|second"),
        ("SELECT (SELECT i FROM second.view_there)", "2"),
    ];
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in [
        attach.as_str(),
        "CREATE TABLE second.t AS SELECT 2 AS i",
        "CREATE MACRO second.abs(a) AS 'second'",
        "CREATE MACRO second.only_there(a) AS 'second'",
        "CREATE MACRO second.uses(a) AS only_there(a)",
        "CREATE MACRO second.uses_twice(a) AS uses(a)",
        "CREATE MACRO second.built_in(a) AS abs(a)",
        "CREATE MACRO second.reads() AS TABLE SELECT i, only_there(i) FROM t",
        "CREATE VIEW second.view_there AS SELECT i FROM t WHERE only_there(i) = 'second'",
    ] {
        text(&mut c, sql);
    }
    check(&mut c, &calls);
    fails(
        &mut c,
        &[("SELECT only_there(1), second.uses(1)", "only_there does not exist")],
    );
    text(&mut c, "DETACH second");
    drop(c);
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    text(&mut c, &attach);
    check(&mut c, &calls);
    text(&mut c, "DETACH second");
    drop(c);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A temporary entry comes before one of any database, but not before one that is named with its database.
#[test]
fn temporary_entries_do_not_replace_named_ones() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in [
        "ATTACH ':memory:' AS second",
        "CREATE TABLE second.t AS SELECT 'second' AS x",
        "CREATE TEMP TABLE t AS SELECT 'temp' AS x",
        "INSERT INTO second.t VALUES ('inserted')",
        "UPDATE second.t SET x = 'updated' WHERE x = 'inserted'",
        "MERGE INTO second.t USING (SELECT 'second' AS x) s ON t.x = s.x WHEN MATCHED THEN UPDATE SET x = 'merged'",
    ] {
        text(&mut c, sql);
    }
    let tables = "SELECT table_catalog, table_name FROM information_schema.tables ORDER BY ALL";
    check(
        &mut c,
        &[
            ("SELECT x FROM second.t ORDER BY x", "merged\nupdated"),
            ("FROM t", "temp"),
        ],
    );
    text(&mut c, "DELETE FROM second.t WHERE x = 'updated'");
    text(&mut c, "ALTER TABLE second.t ADD COLUMN y INT");
    text(&mut c, "CREATE INDEX i ON second.t(x)");
    text(&mut c, "DROP INDEX second.i");
    check(
        &mut c,
        &[("SELECT x, y IS NULL FROM second.t", "merged|true"), ("FROM t", "temp")],
    );
    text(&mut c, "TRUNCATE second.t");
    check(&mut c, &[("SELECT count(*) FROM second.t", "0"), ("FROM t", "temp")]);
    text(&mut c, "DROP TABLE second.t");
    check(&mut c, &[(tables, "temp|t")]);
    for sql in [
        "CREATE VIEW second.v AS SELECT 'second' AS x",
        "CREATE TEMP VIEW v AS SELECT 'temp' AS x",
        "CREATE SEQUENCE second.s START 50",
        "CREATE TEMP SEQUENCE s START 5",
        "CREATE MACRO second.m() AS 'second'",
        "CREATE TEMP MACRO m() AS 'temp'",
        "CREATE TYPE second.ty AS ENUM ('second')",
        "CREATE TEMP TYPE ty AS ENUM ('temp')",
    ] {
        text(&mut c, sql);
    }
    check(
        &mut c,
        &[
            ("FROM second.v", "second"),
            (
                "SELECT nextval('second.s'), second.m(), 'second'::second.ty",
                "50|second|second",
            ),
        ],
    );
    for sql in [
        "DROP VIEW second.v",
        "DROP SEQUENCE second.s",
        "DROP MACRO second.m",
        "DROP TYPE second.ty",
    ] {
        text(&mut c, sql);
    }
    check(
        &mut c,
        &[("SELECT x, nextval('s'), m(), 'temp'::ty FROM v", "temp|5|temp|temp")],
    );
}

#[test]
fn schemas_of_the_same_name() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    text(&mut c, "ATTACH ':memory:' AS second");
    text(&mut c, "CREATE TABLE second.w AS SELECT 1 AS i");
    for (prefix, value) in [("", "memory"), ("second.", "second")] {
        for sql in [
            format!("CREATE SCHEMA {prefix}z"),
            format!("CREATE TABLE {prefix}z.a AS SELECT '{value}' AS x"),
            format!("CREATE MACRO {prefix}z.f() AS '{value}'"),
            format!("CREATE SEQUENCE {prefix}z.q START {}", value.len() * 100 + prefix.len()),
            format!("CREATE TYPE {prefix}z.e AS ENUM ('{value}')"),
        ] {
            text(&mut c, &sql);
        }
    }
    text(&mut c, "CREATE SCHEMA second.only_there");
    text(&mut c, "CREATE TABLE second.only_there.b AS SELECT 1 AS i");
    text(&mut c, "CREATE VIEW second.zv AS SELECT x FROM z.a");
    check(
        &mut c,
        &[
            ("SELECT a.x, i FROM z.a, second.w", "memory|1"),
            ("SELECT z.f(), second.z.f(), i FROM second.w", "memory|second|1"),
            ("SELECT nextval('z.q'), i FROM second.w", "600|1"),
            ("SELECT 'memory'::z.e, 'second'::second.z.e", "memory|second"),
            (
                "SELECT (SELECT x FROM second.z.a), (SELECT x FROM z.a)",
                "second|memory",
            ),
            ("FROM second.zv", "second"),
            ("SELECT current_database(), i FROM second.w", "memory|1"),
        ],
    );
    fails(&mut c, &[("SELECT * FROM only_there.b, second.w", "does not exist")]);
}

#[test]
fn parts_of_statements_that_write() {
    let mut c = connection();
    for sql in [
        "CREATE MACRO second.dbl(a) AS a * 2",
        "CREATE TABLE second.k(i INT PRIMARY KEY, x VARCHAR)",
        "INSERT INTO second.k VALUES (1, abs(-1))",
        "INSERT INTO second.k VALUES (1, 'new') ON CONFLICT DO UPDATE SET x = abs(-5)",
        "ALTER TABLE second.k ADD COLUMN z INT DEFAULT dbl(7)",
        "INSERT INTO second.k(i) VALUES (2)",
    ] {
        text(&mut c, sql);
    }
    check(
        &mut c,
        &[(
            "SELECT i, x IS NULL, z FROM second.k ORDER BY i",
            "1|false|14\n2|true|14",
        )],
    );
    check(&mut c, &[("SELECT x FROM second.k WHERE i = 1", "5")]);
}

/// Tables that earlier versions wrote, whose definitions use macros and types of their own database.
#[test]
fn stored_expressions_find_the_entries_of_their_own_database() {
    let mut c = connection();
    for sql in [
        "CREATE MACRO second.dbl(a) AS a * 2",
        "CREATE MACRO second.sized(a) AS CASE WHEN a > 1 THEN 'big' ELSE 'small' END",
        "CREATE TYPE second.size AS ENUM ('small', 'big')",
        "CREATE TABLE second.gen(a INT CHECK (dbl(a) > 0), b INT GENERATED ALWAYS AS (dbl(a)), \
         s size GENERATED ALWAYS AS (sized(a)::size), n VARCHAR GENERATED ALWAYS AS (abs(a)), d INT DEFAULT dbl(5))",
        "CREATE INDEX gen_index ON second.gen(dbl(a))",
        "INSERT INTO second.gen(a) VALUES (1), (2)",
        "UPDATE second.gen SET a = 3 WHERE b = 4",
    ] {
        text(&mut c, sql);
    }
    let rows = "1|2|small|second|10\n3|6|big|second|10";
    check(
        &mut c,
        &[
            ("FROM second.gen ORDER BY a", rows),
            ("SELECT g.* FROM second.anchor, second.gen g ORDER BY a", rows),
            ("SELECT abs(-1), b FROM second.gen WHERE a = 1", "1|2"),
            (
                "INSERT INTO second.gen(a) VALUES (4) RETURNING a, b, s, n",
                "4|8|big|second",
            ),
            ("DELETE FROM second.gen WHERE b = 8 RETURNING b", "8"),
        ],
    );
    text(&mut c, "USE second");
    check(&mut c, &[("FROM gen ORDER BY a", rows)]);
}

/// An appender names the table by its database, maybe without a schema, as those of the C API and Python do.
#[test]
fn appenders_do_not_write_to_temporary_tables() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in [
        "ATTACH ':memory:' AS second",
        "CREATE TABLE memory.main.t(i INT DEFAULT 1)",
        "CREATE TABLE second.t(i INT DEFAULT 2)",
        "CREATE SCHEMA second.s",
        "CREATE TABLE second.s.t(i INT DEFAULT 3)",
        "CREATE TEMP TABLE t(i INT, temporary INT)",
    ] {
        text(&mut c, sql);
    }
    let append = |c: &mut Connection, catalog: Option<&str>, schema: Option<&str>| {
        let columns = c.table_columns(catalog, schema, "t").unwrap();
        assert_eq!(columns, [("i".to_string(), LogicalType::INTEGER)]);
        let default = c
            .table_column_defaults(catalog, schema, "t")
            .unwrap()
            .remove(0)
            .unwrap();
        let mut chunk = DataChunk::new(&[LogicalType::INTEGER]);
        chunk.column_mut(0).set_value(0, &default).unwrap();
        chunk.set_len(1);
        c.append_chunks(catalog, schema, "t", columns, vec![chunk]).unwrap();
    };
    append(&mut c, Some("second"), None);
    append(&mut c, Some("second"), Some("s"));
    append(&mut c, Some("memory"), None);
    append(&mut c, None, Some("main"));
    check(
        &mut c,
        &[
            ("FROM second.main.t", "2"),
            ("FROM second.s.t", "3"),
            ("FROM memory.main.t", "1\n1"),
            ("SELECT count(*) FROM temp.t", "0"),
        ],
    );
}

/// Both ways round: what a transaction changed in the default database, read beside the attached one, and in that one.
#[test]
fn transactions_see_their_own_entries() {
    let mut c = connection();
    text(&mut c, "CREATE TABLE m AS SELECT 'memory' AS x");
    for sql in [
        "BEGIN",
        "INSERT INTO m VALUES ('uncommitted')",
        "CREATE TABLE fresh AS SELECT 'fresh' AS x",
        "CREATE VIEW fresh_view AS SELECT * FROM fresh",
        "CREATE MACRO fresh_macro() AS 'macro'",
        "CREATE TYPE fresh_type AS ENUM ('q')",
        "CREATE TEMP TABLE fresh_temp AS SELECT 'temp' AS x",
    ] {
        text(&mut c, sql);
    }
    check(
        &mut c,
        &[
            (
                "SELECT x, i FROM m, second.anchor ORDER BY x",
                "memory|1\nuncommitted|1",
            ),
            (
                "SELECT x, i, fresh_macro(), 'q'::fresh_type FROM fresh, second.anchor",
                "fresh|1|macro|q",
            ),
            ("SELECT x, i FROM fresh_view, second.anchor", "fresh|1"),
            ("SELECT x, i FROM fresh_temp, second.anchor", "temp|1"),
        ],
    );
    text(&mut c, "ROLLBACK");
    check(&mut c, &[("SELECT x FROM m, second.anchor", "memory")]);
    for sql in [
        "BEGIN",
        "INSERT INTO second.t VALUES (20)",
        "CREATE TABLE second.fresh AS SELECT 'second' AS x",
        "CREATE VIEW second.fresh_view AS SELECT * FROM second.fresh",
        "CREATE TEMP TABLE fresh_temp AS SELECT 'temp' AS x",
        "INSERT INTO second.fresh SELECT x FROM fresh_temp",
        "INSERT INTO second.fresh SELECT x FROM m",
    ] {
        text(&mut c, sql);
    }
    check(
        &mut c,
        &[
            ("SELECT x, i FROM m, second.t ORDER BY i", "memory|2\nmemory|20"),
            ("SELECT x FROM second.fresh_view ORDER BY x", "memory\nsecond\ntemp"),
        ],
    );
    text(&mut c, "USE second");
    check(
        &mut c,
        &[("SELECT count(*), min(n.x) FROM fresh, memory.m n", "3|memory")],
    );
    text(&mut c, "USE memory");
    text(&mut c, "ROLLBACK");
    check(&mut c, &[("SELECT x, i FROM m, second.t", "memory|2")]);
    fails(&mut c, &[("FROM second.fresh", "does not exist")]);
}

/// The table a statement writes, wherever it names others, beside a temporary table of the same name.
#[test]
fn the_target_of_a_statement_that_names_other_tables() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in [
        "ATTACH ':memory:' AS second",
        "CREATE TABLE second.a AS SELECT 5 AS i, 'a' AS x",
        "CREATE TABLE second.t AS SELECT 1 AS i, 'second' AS x",
        "CREATE TEMP TABLE t AS SELECT 7 AS i, 'temp' AS x",
        "CREATE TEMP TABLE a AS SELECT 8 AS i, 'temp a' AS x",
    ] {
        text(&mut c, sql);
    }
    let file = std::env::temp_dir().join(format!("pintail_lookup_{}.csv", std::process::id()));
    let export = format!("COPY second.a TO '{}'", file.display());
    let import = format!("COPY second.t FROM '{}'", file.display());
    for (sql, rows) in [
        (
            "WITH c AS (SELECT * FROM second.a) INSERT INTO second.t SELECT * FROM c",
            "1|second\n5|a",
        ),
        (
            "INSERT INTO second.t WITH c AS (SELECT * FROM second.a) SELECT i + 1, x FROM c",
            "1|second\n5|a\n6|a",
        ),
        (
            "WITH c AS (SELECT * FROM second.a) UPDATE second.t SET x = 'upd' WHERE i IN (SELECT i FROM c)",
            "1|second\n5|upd\n6|a",
        ),
        (
            "UPDATE second.t SET x = a.x FROM second.a WHERE t.i = a.i",
            "1|second\n5|a\n6|a",
        ),
        (
            "WITH c AS (SELECT * FROM second.a) DELETE FROM second.t WHERE i IN (SELECT i FROM c)",
            "1|second\n6|a",
        ),
        ("DELETE FROM second.t USING second.a WHERE t.i = a.i + 1", "1|second"),
        (
            "WITH c AS (SELECT * FROM second.a) MERGE INTO second.t USING (SELECT * FROM c UNION ALL SELECT * FROM a) s \
             ON t.i = s.i WHEN NOT MATCHED THEN INSERT VALUES (s.i, s.x)",
            "1|second\n5|a\n8|temp a",
        ),
        (
            "MERGE INTO second.t USING (SELECT * FROM second.a) s ON t.i = s.i WHEN MATCHED THEN DELETE",
            "1|second\n8|temp a",
        ),
        (
            "CREATE OR REPLACE TABLE second.t AS WITH c AS (SELECT * FROM second.a) SELECT * FROM c",
            "5|a",
        ),
        (&export, "5|a"),
        (&import, "5|a\n5|a"),
    ] {
        text(&mut c, sql);
        assert_eq!(text(&mut c, "SELECT * FROM second.main.t ORDER BY i"), rows, "{sql}");
        assert_eq!(text(&mut c, "FROM temp.t"), "7|temp", "{sql}");
    }
    let _ = std::fs::remove_file(&file);
    text(&mut c, "CREATE TEMP VIEW v AS SELECT 'temp' AS x");
    text(
        &mut c,
        "CREATE VIEW second.v AS WITH c AS (SELECT * FROM second.a) SELECT c.x FROM c",
    );
    // (a view keeps no name of a database, so that it reads the temporary table first, as in DuckDB)
    check(&mut c, &[("FROM second.v", "temp a"), ("FROM v", "temp")]);
    text(&mut c, "CREATE OR REPLACE VIEW second.v AS SELECT 'new' AS x");
    check(&mut c, &[("FROM second.v", "new"), ("FROM v", "temp")]);
    // the default database by its name
    text(&mut c, "CREATE TABLE memory.t(i INT, x VARCHAR)");
    text(&mut c, "INSERT INTO memory.t VALUES (1, 'named'), (2, 'named')");
    text(&mut c, "UPDATE memory.t SET x = 'updated' WHERE i = 1");
    text(&mut c, "DELETE FROM memory.t WHERE i = 2");
    check(
        &mut c,
        &[("FROM memory.main.t", "1|updated"), ("FROM temp.t", "7|temp")],
    );
    text(&mut c, "DROP TABLE memory.t");
    check(&mut c, &[("FROM t", "7|temp")]);
}

#[test]
fn triggers_beside_temporary_tables() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in [
        "ATTACH ':memory:' AS second",
        "CREATE TABLE second.log(x VARCHAR)",
        "CREATE TABLE second.t(i INT)",
        "CREATE TEMP TABLE t(i INT)",
        "CREATE TEMP TABLE log(x VARCHAR)",
        "CREATE TRIGGER fires AFTER INSERT ON second.t FOR EACH STATEMENT INSERT INTO second.log VALUES ('fired')",
        "INSERT INTO second.t VALUES (1)",
        "INSERT INTO t VALUES (2)",
    ] {
        text(&mut c, sql);
    }
    check(
        &mut c,
        &[
            ("FROM second.main.log", "fired"),
            ("SELECT count(*) FROM temp.log", "0"),
            ("FROM second.main.t", "1"),
            ("FROM temp.t", "2"),
        ],
    );
    text(&mut c, "DROP TRIGGER fires ON second.t");
    text(&mut c, "INSERT INTO second.t VALUES (3)");
    check(&mut c, &[("SELECT count(*) FROM second.main.log", "1")]);
}

/// The names in a trigger are those of its database, whichever way it is fired, also when the file is opened again. In
/// DuckDB they are looked up from the connection that fires it, where a temporary table comes first.
#[test]
fn a_trigger_that_names_no_database_stays_in_its_own() {
    let file = std::env::temp_dir().join(format!("pintail_trigger_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let attach = format!("ATTACH '{}' AS second", file.display());
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in [
        attach.as_str(),
        "USE second",
        "CREATE TABLE log(x VARCHAR)",
        "CREATE TABLE src AS SELECT 'second' AS s",
        "CREATE TABLE t(i INT)",
        "CREATE TRIGGER fires AFTER INSERT ON t REFERENCING NEW TABLE AS added FOR EACH STATEMENT \
         INSERT INTO log SELECT s || i FROM src, added",
        "USE memory",
        "DETACH second",
    ] {
        text(&mut c, sql);
    }
    drop(c);
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    text(&mut c, &attach);
    text(&mut c, "INSERT INTO second.t VALUES (1)");
    for sql in [
        "CREATE TABLE log(x VARCHAR)",
        "CREATE TABLE src AS SELECT 'memory' AS s",
        "INSERT INTO second.t VALUES (2)",
        "CREATE TEMP TABLE log(x VARCHAR)",
        "CREATE TEMP TABLE src AS SELECT 'temp' AS s",
        "CREATE TEMP TABLE added AS SELECT 0 AS i",
        "INSERT INTO second.t VALUES (3)",
        "USE second",
        "INSERT INTO t VALUES (4)",
        "CREATE TABLE u(i INT)",
        "CREATE TRIGGER beside AFTER INSERT ON u FOR EACH STATEMENT INSERT INTO log SELECT s FROM src",
        "INSERT INTO u VALUES (1)",
        "USE memory",
    ] {
        text(&mut c, sql);
    }
    check(
        &mut c,
        &[
            (
                "FROM second.main.log ORDER BY x",
                "second\nsecond1\nsecond2\nsecond3\nsecond4",
            ),
            ("SELECT count(*) FROM temp.log", "0"),
            ("SELECT count(*) FROM memory.main.log", "0"),
        ],
    );
    // one that is not temporary can't use a temporary table
    text(&mut c, "CREATE TEMP TABLE only_temp(i INT)");
    fails(
        &mut c,
        &[
            (
                "CREATE TRIGGER no AFTER INSERT ON second.t FOR EACH STATEMENT INSERT INTO only_temp VALUES (1)",
                "only_temp",
            ),
            (
                "CREATE TRIGGER no AFTER INSERT ON second.t FOR EACH STATEMENT INSERT INTO log SELECT i FROM only_temp",
                "only_temp",
            ),
        ],
    );
    drop(c);
    let _ = std::fs::remove_file(&file);
}

/// `shop.t` in what a file has saved means the schema `shop` of that file, also where a database has that name: the file
/// itself, once it is called `shop.db`, or another one.
#[test]
fn saved_definitions_mean_the_schema_of_their_database() {
    let folder = std::env::temp_dir().join(format!("pintail_saved_{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let path = |name: &str| folder.join(name).to_str().unwrap().to_string();
    let database = Database::open(path("written.db"), false).unwrap();
    let mut c = database.connect().unwrap();
    for sql in [
        "CREATE SCHEMA shop",
        "CREATE TABLE shop.t AS SELECT 'schema' AS x",
        "CREATE TABLE main.t AS SELECT 'main' AS x",
        "CREATE MACRO shop.f(a) AS a * 2",
        "CREATE MACRO main.f(a) AS a * 100",
        "CREATE TYPE shop.mood AS ENUM ('s')",
        "CREATE SEQUENCE shop.s START 50",
        "CREATE TABLE shop.log(x VARCHAR)",
        "CREATE TABLE main.log(x VARCHAR)",
        "CREATE TABLE base(i INT)",
        "CREATE VIEW v AS SELECT x, shop.f(3) AS f, 's'::shop.mood AS m FROM shop.t",
        "CREATE VIEW numbers AS SELECT nextval('shop.s') AS n",
        "CREATE MACRO m() AS (SELECT x || shop.f(1) FROM shop.t)",
        "CREATE MACRO tm() AS TABLE SELECT x, 's'::shop.mood AS m, shop.f(2) AS f FROM shop.t",
        "CREATE TRIGGER tr AFTER INSERT ON base FOR EACH STATEMENT \
         INSERT INTO shop.log SELECT x || shop.f(2) FROM shop.t",
        "CREATE TABLE shop.d(a INT, n BIGINT DEFAULT nextval('shop.s'), e INT DEFAULT shop.f(7), \
         CHECK (shop.f(a) < 100))",
        "CREATE TABLE shop.g(a INT, b INT GENERATED ALWAYS AS (shop.f(a)))",
        "INSERT INTO shop.g VALUES (1)",
        "CHECKPOINT",
    ] {
        text(&mut c, sql);
    }
    drop((c, database));
    let attach = |name: &str, alias: &str| format!("ATTACH '{}' AS {alias}", path(name));
    let ways: [(&str, Vec<String>); 4] = [
        ("shop", vec![]),
        ("shop", vec![attach("shop.db", "shop")]),
        (
            "shop",
            vec![
                attach("shop.db", "shop"),
                "CREATE SCHEMA memory.shop".into(),
                "CREATE TABLE memory.shop.t AS SELECT 'memory' AS x".into(),
                "CREATE MACRO memory.shop.f(a) AS -1".into(),
                "CREATE TABLE memory.shop.log(x VARCHAR)".into(),
            ],
        ),
        (
            "other",
            vec![
                attach("shop.db", "other"),
                "ATTACH ':memory:' AS shop".into(),
                "CREATE TABLE shop.t AS SELECT 'database' AS x".into(),
                "CREATE MACRO shop.main.f(a) AS -5".into(),
                "CREATE TABLE shop.log(x VARCHAR)".into(),
                "CREATE SEQUENCE shop.s START 900".into(),
            ],
        ),
    ];
    for (name, setup) in ways {
        std::fs::copy(path("written.db"), path("shop.db")).unwrap();
        let database = match setup.is_empty() {
            true => Database::open(path("shop.db"), false).unwrap(),
            false => Database::open_in_memory().unwrap(),
        };
        let mut c = database.connect().unwrap();
        for sql in &setup {
            text(&mut c, sql);
        }
        for (sql, expected) in [
            ("FROM DB.main.v", "schema|6|s"),
            ("SELECT DB.main.m()", "schema2"),
            ("FROM DB.main.tm()", "schema|s|4"),
            ("INSERT INTO DB.main.base VALUES (1)", "1"),
            ("FROM DB.shop.log", "schema4"),
            ("FROM DB.main.log", ""),
            ("INSERT INTO DB.shop.d(a) VALUES (1)", "1"),
            ("FROM DB.shop.d", "1|50|14"),
            ("FROM DB.main.numbers", "51"),
            ("INSERT INTO DB.shop.g VALUES (2)", "1"),
            ("SELECT a FROM DB.shop.g WHERE b = 4", "2"),
            ("FROM DB.shop.g", "1|2\n2|4"),
        ] {
            let sql = sql.replace("DB", name);
            assert_eq!(text(&mut c, &sql), expected, "{sql} after {setup:?}");
        }
        fails(
            &mut c,
            &[(
                &format!("INSERT INTO {name}.shop.d(a) VALUES (60)"),
                "CHECK constraint failed",
            )],
        );
        drop((c, database));
    }
    let _ = std::fs::remove_dir_all(&folder);
}

/// The open file is a database too: what is typed must say which of the two it means.
#[test]
fn a_schema_with_the_name_of_the_open_file() {
    let folder = std::env::temp_dir().join(format!("pintail_open_{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let database = Database::open(folder.join("shop.db").to_str().unwrap(), false).unwrap();
    let mut c = database.connect().unwrap();
    for sql in [
        "CREATE SCHEMA shop",
        "CREATE TABLE shop.shop.t AS SELECT 'schema' AS x",
        "CREATE TABLE shop.main.t AS SELECT 'main' AS x",
        "CREATE TABLE base(i INT)",
    ] {
        text(&mut c, sql);
    }
    check(
        &mut c,
        &[
            ("FROM t", "main"),
            ("FROM shop.main.t", "main"),
            ("FROM shop.shop.t", "schema"),
        ],
    );
    for sql in [
        "INSERT INTO shop.shop.t VALUES ('a'), ('b')",
        "UPDATE shop.shop.t SET x = 'c' WHERE x = 'a'",
        "DELETE FROM shop.shop.t WHERE x = 'b'",
        "MERGE INTO shop.shop.t USING (SELECT 'c' AS x) n ON t.x = n.x WHEN MATCHED THEN UPDATE SET x = 'd'",
        "PREPARE p AS UPDATE shop.shop.t SET x = $1 WHERE x = 'd'",
        "EXECUTE p('e')",
        "ALTER TABLE shop.shop.t ADD COLUMN y INT DEFAULT 1",
        "CREATE INDEX ix ON shop.shop.t(x)",
        "CREATE TABLE shop.shop.u AS FROM shop.shop.t",
        "TRUNCATE shop.shop.u",
        "DROP TABLE shop.shop.u",
    ] {
        text(&mut c, sql);
    }
    check(
        &mut c,
        &[("FROM shop.shop.t ORDER BY x", "e|1\nschema|1"), ("FROM t", "main")],
    );
    for sql in [
        "FROM shop.t",
        "INSERT INTO shop.t VALUES ('x')",
        "UPDATE shop.t SET x = 'x'",
        "DELETE FROM shop.t",
        "TRUNCATE shop.t",
        "CREATE VIEW v AS FROM shop.t",
        "CREATE MACRO m() AS TABLE FROM shop.t",
        "CREATE TRIGGER tr AFTER INSERT ON base FOR EACH STATEMENT INSERT INTO shop.t VALUES ('x')",
    ] {
        fails(&mut c, &[(sql, "use a fully qualified path like 'shop.shop'")]);
    }
    drop((c, database));
    let _ = std::fs::remove_dir_all(&folder);
}

/// What a trigger finds is the same with and without temporary entries of the same names.
#[test]
fn a_trigger_reads_past_temporary_entries() {
    for with_temporary in [false, true] {
        let mut c = Database::open_in_memory().unwrap().connect().unwrap();
        for sql in [
            "ATTACH ':memory:' AS second",
            "CREATE TABLE only_memory AS SELECT 'memory' AS x",
            "CREATE MACRO second.m() AS 'macro'",
            "CREATE VIEW second.w AS SELECT 'view' AS x",
            "CREATE TABLE second.base AS SELECT 'base' AS x",
            "CREATE VIEW second.reads_base AS SELECT x FROM base",
            "CREATE TABLE second.log(x VARCHAR)",
            "CREATE TABLE second.t(i INT)",
            "CREATE TRIGGER tr AFTER INSERT ON second.t FOR EACH STATEMENT INSERT INTO log \
             SELECT x || ' ' || m() FROM (FROM w UNION ALL FROM reads_base)",
        ] {
            text(&mut c, sql);
        }
        if with_temporary {
            for sql in [
                "CREATE TEMP TABLE only_memory AS SELECT 'temp' AS x",
                "CREATE TEMP TABLE w AS SELECT 'temp' AS x",
                "CREATE TEMP TABLE base AS SELECT 'temp' AS x",
                "CREATE TEMP TABLE log(x VARCHAR)",
                "CREATE TEMP MACRO m() AS 'temp macro'",
            ] {
                text(&mut c, sql);
            }
        }
        text(&mut c, "INSERT INTO second.t VALUES (1)");
        check(&mut c, &[("FROM second.main.log ORDER BY x", "base macro\nview macro")]);
        // a table of the default database is none of the trigger's
        let sql = "CREATE TRIGGER no AFTER INSERT ON second.t FOR EACH STATEMENT INSERT INTO log FROM only_memory";
        fails(&mut c, &[(sql, "Table with name only_memory does not exist")]);
    }
}

/// `s.t` where `s` is a database, and a schema of others.
#[test]
fn a_name_that_is_a_database_and_a_schema() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in [
        "ATTACH ':memory:' AS one",
        "ATTACH ':memory:' AS two",
        "ATTACH ':memory:' AS s",
        "CREATE SCHEMA one.s",
        "CREATE SCHEMA two.s",
        "CREATE TABLE one.s.t AS SELECT 'one.s' AS x",
        "CREATE TABLE two.s.t AS SELECT 'two.s' AS x",
        "CREATE TABLE s.main.t AS SELECT 's.main' AS x",
        "CREATE TABLE one.anchor AS SELECT 1 AS i",
        "CREATE TABLE two.anchor AS SELECT 2 AS i",
        "CREATE MACRO one.s.f() AS 'one.s'",
        "CREATE MACRO s.main.f() AS 's.main'",
    ] {
        text(&mut c, sql);
    }
    // the database that is searched has no such schema: it is the database
    check(
        &mut c,
        &[
            ("SELECT x FROM s.t", "s.main"),
            ("SELECT x, i FROM s.t, one.anchor", "s.main|1"),
            ("SELECT x, i FROM two.anchor, s.t", "s.main|2"),
            ("SELECT s.f(), i FROM one.anchor", "s.main|1"),
            ("SELECT x, i FROM two.s.t, one.anchor", "two.s|1"),
        ],
    );
    let ambiguous = "Ambiguous reference to catalog or schema \"s\"";
    for (setting, database) in [
        ("USE one", "one"),
        ("SET search_path = 'two,one'", "two"),
        ("SET search_path = 'memory,one.s'", "one"),
    ] {
        text(&mut c, setting);
        let expected = format!("{ambiguous} - use a fully qualified path like '{database}.s'");
        for sql in [
            "SELECT x FROM s.t",
            "SELECT x, i FROM s.t, two.anchor",
            "INSERT INTO s.t VALUES ('w')",
            "UPDATE s.t SET x = 'w'",
            "DELETE FROM s.t",
            "ALTER TABLE s.t ADD COLUMN y INT",
            "DROP TABLE s.t",
            "CREATE TABLE s.n(i INT)",
            "CREATE VIEW s.v AS SELECT 1 AS i",
        ] {
            fails(&mut c, &[(sql, &expected)]);
        }
    }
    text(&mut c, "RESET search_path");
    text(&mut c, "USE memory");
    check(
        &mut c,
        &[(
            "SELECT x FROM one.s.t UNION ALL SELECT x FROM two.s.t UNION ALL SELECT x FROM s.main.t ORDER BY x",
            "one.s\ns.main\ntwo.s",
        )],
    );
}

/// A prepared statement looks its names up when it runs, as if it were written then.
#[test]
fn prepared_statements_look_names_up_when_they_run() {
    let mut c = connection();
    for sql in [
        "CREATE OR REPLACE TABLE second.t AS SELECT 'second' AS x",
        "CREATE TABLE t AS SELECT 'memory' AS x",
        "PREPARE mixed AS SELECT x, abs(-1) FROM t, second.anchor",
        "PREPARE plain AS SELECT x FROM t",
        "PREPARE named AS SELECT x FROM second.t",
        "PREPARE beside AS SELECT x FROM second.anchor, t WHERE i = ?",
        "PREPARE writes AS INSERT INTO second.t VALUES (?)",
        "PREPARE changes AS UPDATE second.t SET x = ? WHERE x = ?",
        "PREPARE removes AS DELETE FROM second.t WHERE x = ?",
    ] {
        text(&mut c, sql);
    }
    let run = |c: &mut Connection, both: &str, plain: &str| {
        let expected = [
            ("EXECUTE mixed", both),
            ("EXECUTE plain", plain),
            ("EXECUTE named", "second"),
            ("EXECUTE beside(1)", plain),
        ];
        check(c, &expected);
    };
    run(&mut c, "memory|1", "memory");
    text(&mut c, "USE second");
    run(&mut c, "second|second", "second");
    text(&mut c, "USE memory");
    run(&mut c, "memory|1", "memory");
    text(&mut c, "SET search_path = 'second,memory'");
    run(&mut c, "second|second", "second");
    text(&mut c, "RESET search_path");
    run(&mut c, "memory|1", "memory");
    text(&mut c, "CREATE TEMP TABLE t AS SELECT 'temp' AS x");
    run(&mut c, "temp|1", "temp");
    text(&mut c, "EXECUTE writes('new')");
    text(&mut c, "EXECUTE changes('newer', 'new')");
    check(
        &mut c,
        &[
            ("SELECT x FROM second.main.t ORDER BY x", "newer\nsecond"),
            ("FROM temp.t", "temp"),
        ],
    );
    text(&mut c, "EXECUTE removes('newer')");
    text(&mut c, "DROP TABLE temp.t");
    run(&mut c, "memory|1", "memory");
}

/// What is built in is found by the name of any database, as tools ask for it so. DuckDB 2.0.1 refuses these.
#[test]
fn built_in_views_and_types_by_the_name_of_a_database() {
    let mut c = connection();
    for (first, database) in [
        ("USE memory", "second"),
        ("USE memory", "memory"),
        ("USE second", "second"),
    ] {
        text(&mut c, first);
        for view in [
            "sqlite_master",
            "main.sqlite_master",
            "pg_tables",
            "pintaildb_types",
            "pintaildb_functions",
            "main.pintaildb_tables",
            "information_schema.tables",
            "pg_catalog.pg_class",
        ] {
            let sql = format!("SELECT count(*) > 0 FROM {database}.{view}");
            assert_eq!(text(&mut c, &sql), "true", "{first}; {sql}");
        }
        text(&mut c, &format!("SELECT count(*) FROM {database}.pintaildb_logs"));
        let sql = format!("SELECT '1'::{database}.INTEGER + 1, '[1]'::{database}.JSON");
        assert_eq!(text(&mut c, &sql), "2|[1]");
        fails(
            &mut c,
            &[
                (&format!("FROM {database}.not_there"), "not_there does not exist"),
                (
                    &format!("FROM {database}.information_schema.not_there"),
                    "does not exist",
                ),
                (&format!("SELECT 1::{database}.not_there"), "not_there does not exist"),
            ],
        );
    }
    text(&mut c, "USE memory");
    check(
        &mut c,
        &[
            (
                "SELECT tables.table_name FROM second.information_schema.tables WHERE table_name = 'anchor'",
                "anchor",
            ),
            (
                "WITH q AS (FROM second.sqlite_master) SELECT count(*) > 0 FROM q",
                "true",
            ),
            ("SELECT count(*) > 0 FROM second.anchor, second.sqlite_master", "true"),
        ],
    );
    text(
        &mut c,
        "CREATE TABLE second.listed AS SELECT name FROM second.sqlite_master",
    );
    // but not by those of the temporary and the system database, whose schemas have to be named
    fails(
        &mut c,
        &[
            ("FROM temp.sqlite_master", "sqlite_master does not exist"),
            ("FROM temp.information_schema.tables", "tables does not exist"),
            ("SELECT 1::temp.INTEGER", "INTEGER does not exist"),
            ("FROM system.sqlite_master", "does not exist"),
        ],
    );
    check(
        &mut c,
        &[("SELECT count(*) > 0 FROM system.main.sqlite_master", "true")],
    );
    // a temporary table is not one of `second`
    text(&mut c, "CREATE TEMP TABLE pg_views AS SELECT 7 AS i");
    check(
        &mut c,
        &[
            ("SELECT count(*) > 1 FROM second.pg_views", "true"),
            ("FROM pg_views", "7"),
        ],
    );
    // an entry of the database itself comes first
    text(&mut c, "CREATE TABLE second.pg_tables AS SELECT 7 AS i");
    check(&mut c, &[("FROM second.pg_tables", "7")]);
}

/// `CASE x WHEN ...` of a volatile `x` is bound as a call of `list_transform`, which nobody wrote: it works in a saved
/// view and macro of another database too.
#[test]
fn a_simple_case_of_a_volatile_operand_in_a_view_of_an_attached_database() {
    let mut c = connection();
    let case = "CASE (random() * 2)::INTEGER % 2 WHEN 0 THEN 'known' WHEN 1 THEN 'known' ELSE 'other' END";
    for sql in [
        &format!("CREATE VIEW second.sides AS SELECT {case} AS side FROM range(500)"),
        &format!("CREATE MACRO second.side() AS {case}"),
        "CREATE TABLE list_transform AS SELECT 1 AS i",
    ] {
        text(&mut c, sql);
    }
    check(
        &mut c,
        &[
            ("SELECT DISTINCT side FROM second.sides", "known"),
            ("SELECT DISTINCT second.side() FROM second.anchor, range(500)", "known"),
            (
                &format!("SELECT DISTINCT {case} FROM second.anchor, range(500)"),
                "known",
            ),
        ],
    );
}

/// The comments of a file's columns, after opening it again.
fn stored_comments(path: &str) -> String {
    let mut c = Database::open(path, false).unwrap().connect().unwrap();
    text(
        &mut c,
        "SELECT schema_name, table_name, column_name, comment FROM pintaildb_columns() WHERE comment IS NOT NULL ORDER BY ALL",
    )
}

/// `COMMENT ON COLUMN` of a view in an attached database: the view's query is bound where the view is.
#[test]
fn comments_on_columns_of_views_in_an_attached_database() {
    let directory = std::env::temp_dir().join(format!("pintaildb-attached-comments-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("other.db").to_str().unwrap().to_string();
    {
        let mut c = Database::open_in_memory().unwrap().connect().unwrap();
        for sql in [
            &format!("ATTACH '{path}' AS other"),
            "CREATE TABLE other.t (i INTEGER, n INTEGER)",
            "CREATE VIEW other.v AS SELECT i, n AS m, n AS o FROM t",
            "CREATE SCHEMA other.s",
            "CREATE TABLE other.s.t (k INTEGER)",
            "CREATE VIEW other.s.w AS SELECT k FROM s.t",
            // the current database has the same names, with other columns
            "CREATE TABLE t (z INTEGER)",
            "CREATE VIEW v AS SELECT z FROM t",
            "COMMENT ON COLUMN other.v.i IS 'no schema'",
            "COMMENT ON COLUMN other.main.v.m IS 'with its schema'",
            "COMMENT ON COLUMN other.s.w.k IS 'in another schema'",
            "COMMENT ON COLUMN other.s.t.k IS 'of a table'",
            "COMMENT ON COLUMN v.z IS 'here'",
            // a schema in a schema, in both databases; only the attached one has the table that its view reads
            "CREATE SCHEMA other.s.deep",
            "CREATE TABLE other.s.deep.only_there (d INTEGER)",
            "CREATE VIEW other.s.deep.x AS SELECT d FROM s.deep.only_there",
            "COMMENT ON COLUMN other.s.deep.x.d IS 'nested'",
            "CREATE SCHEMA near",
            "CREATE SCHEMA near.deep",
            "CREATE VIEW near.deep.y AS SELECT z FROM t",
            "COMMENT ON COLUMN near.deep.y.z IS 'nested here'",
            "BEGIN",
            "COMMENT ON COLUMN other.v.i IS 'rolled back'",
            "ROLLBACK",
            "BEGIN",
            "CREATE VIEW other.made AS SELECT n FROM t",
            "COMMENT ON COLUMN other.made.n IS 'in a transaction'",
            "COMMIT",
            "USE other",
            "COMMENT ON COLUMN v.o IS 'after USE'",
            "CREATE TEMP VIEW short AS SELECT i FROM t",
            "COMMENT ON COLUMN short.i IS 'temporary'",
        ] {
            text(&mut c, sql);
        }
        fails(
            &mut c,
            &[(
                "COMMENT ON COLUMN other.v.z IS 'x'",
                "View \"v\" does not have a column with name \"z\"",
            )],
        );
        check(
            &mut c,
            &[(
                "SELECT table_name, column_name, comment FROM pintaildb_columns() WHERE comment IN ('here', 'nested here', 'temporary') ORDER BY 1",
                "short|i|temporary\nv|z|here\ny|z|nested here",
            )],
        );
    }
    let expected = "deep|x|d|nested\nmain|made|n|in a transaction\nmain|v|i|no schema\nmain|v|m|with its schema\nmain|v|o|after USE\n\
                    s|t|k|of a table\ns|w|k|in another schema";
    assert_eq!(stored_comments(&path), expected);

    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    text(&mut c, &format!("ATTACH '{path}' AS other"));
    text(&mut c, "COMMENT ON COLUMN other.v.i IS NULL");
    text(&mut c, "CHECKPOINT other");
    drop(c);
    assert_eq!(stored_comments(&path), expected.replace("main|v|i|no schema\n", ""));
    std::fs::remove_dir_all(&directory).unwrap();
}
