//! Names without a qualification in a statement that also names an attached database: they follow the connection's
//! search path, which that database is not on unless it was put there. Views find the entries of their own database.
//! The expected results are those of DuckDB 2.0.1.

use pintaildb::{Connection, Database};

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
    text(&mut c, "ALTER TABLE second.anchor ALTER i TYPE VARCHAR USING abs(i)");
    check(&mut c, &[("SELECT i FROM second.anchor", "1")]);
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
