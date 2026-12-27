//! Tables keep the macros that their expressions call.

use pintaildb::{Connection, Database, ErrorKind};

fn run(conn: &mut Connection, sql: &str) {
    conn.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
}

#[test]
fn a_macro_of_a_table_is_kept() {
    for table in [
        "CREATE TABLE t(i INTEGER, j INTEGER DEFAULT (one(1)))",
        "CREATE TABLE t(i INTEGER, CHECK (two(i) > 0))",
        "CREATE TABLE t(i INTEGER, g AS (one(i)))",
    ] {
        let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
        run(&mut conn, "CREATE MACRO one(x) AS x");
        run(&mut conn, "CREATE MACRO two(x) AS one(x)");
        run(&mut conn, table);
        let error = conn.query("DROP MACRO one").unwrap_err();
        assert_eq!(error.kind, ErrorKind::Dependency, "{table}: {error}");
        let used = if table.contains("two(") { "two" } else { "one" };
        let error = conn
            .query(&format!("CREATE OR REPLACE MACRO {used}(x) AS x + 1"))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Dependency, "{table}: {error}");
        run(&mut conn, "INSERT INTO t(i) VALUES (1)");
        run(&mut conn, "DROP MACRO one CASCADE");
        assert!(conn.query("FROM t").is_err(), "{table}");
    }
}

#[test]
fn a_macro_of_the_same_name_elsewhere_is_free() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    run(&mut conn, "CREATE SCHEMA s");
    run(&mut conn, "CREATE MACRO one(x) AS x");
    run(&mut conn, "CREATE MACRO s.one(x) AS x");
    run(
        &mut conn,
        "CREATE TABLE s.t(i INTEGER, g AS (s.one(i)), CHECK (one(i) > 0))",
    );
    run(&mut conn, "DROP MACRO main.one");
    assert!(conn.query("DROP MACRO s.one").is_err());
    run(&mut conn, "DROP TABLE s.t");
    run(&mut conn, "DROP MACRO s.one");
}

/// CASCADE deletes a table with its rows, so only one that uses the macro.
#[test]
fn cascade_keeps_tables_that_do_not_use_the_macro() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    run(&mut conn, "CREATE SCHEMA s");
    run(&mut conn, "CREATE SCHEMA s2");
    run(&mut conn, "CREATE MACRO s.lower(x) AS 'a'");
    run(
        &mut conn,
        "CREATE TABLE built_in(i INTEGER, j VARCHAR DEFAULT lower('A'), k VARCHAR AS (lower(j)))",
    );
    run(&mut conn, "DROP MACRO s.lower CASCADE");
    run(&mut conn, "FROM built_in");

    run(&mut conn, "CREATE MACRO s.m(x) AS x + 1");
    run(&mut conn, "CREATE MACRO main.m(x) AS x + 2");
    run(&mut conn, "CREATE MACRO s2.m(x) AS x + 3");
    run(&mut conn, "CREATE TABLE qualified(i INTEGER DEFAULT s.m(1))");
    run(&mut conn, "CREATE TABLE near(i INTEGER DEFAULT m(1))");
    run(&mut conn, "DROP MACRO s2.m CASCADE");
    run(&mut conn, "FROM qualified");
    run(&mut conn, "FROM near");
    run(&mut conn, "DROP MACRO s.m CASCADE");
    assert!(conn.query("FROM qualified").is_err());
    run(&mut conn, "FROM near");
    run(&mut conn, "DROP MACRO m CASCADE");
    assert!(conn.query("FROM near").is_err());
}

/// The table has the name of the macro as it was written: where that can be more than one, CASCADE deletes nothing.
#[test]
fn cascade_refuses_when_the_macro_is_not_certain() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    run(&mut conn, "CREATE SCHEMA s");
    run(&mut conn, "CREATE SCHEMA s2");
    run(&mut conn, "CREATE MACRO s.m(x) AS x + 1");
    run(&mut conn, "SET search_path = 's,main'");
    run(&mut conn, "CREATE TABLE main.t(i INTEGER DEFAULT m(1))");
    run(&mut conn, "RESET search_path");
    run(&mut conn, "CREATE MACRO s2.m(x) AS x + 2");
    for name in ["s.m", "s2.m"] {
        let error = conn.query(&format!("DROP MACRO {name} CASCADE")).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Dependency, "{error}");
        assert!(error.to_string().contains("more than one schema"), "{error}");
        run(&mut conn, &format!("SELECT {name}(1)"));
    }
    run(&mut conn, "FROM t");
    // also through another macro
    run(&mut conn, "DROP TABLE t");
    run(&mut conn, "SET search_path = 's,main'");
    run(&mut conn, "CREATE MACRO main.outside(x) AS m(x)");
    run(&mut conn, "CREATE TABLE main.t(i INTEGER DEFAULT outside(1))");
    run(&mut conn, "RESET search_path");
    let error = conn.query("DROP MACRO s2.m CASCADE").unwrap_err();
    assert!(error.to_string().contains("more than one schema"), "{error}");
    run(&mut conn, "DROP TABLE t");
    run(&mut conn, "DROP MACRO s2.m");
    run(&mut conn, "DROP MACRO s.m");
}

#[test]
fn cascade_after_the_database_was_opened_again() {
    let dir = std::env::temp_dir().join(format!("pintaildb-macro-dependents-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("t.db");
    let path = path.to_str().unwrap();
    {
        let mut conn = Database::open(path, false).unwrap().connect().unwrap();
        run(&mut conn, "CREATE SCHEMA s");
        run(&mut conn, "CREATE MACRO one(x) AS x");
        run(&mut conn, "CREATE MACRO two(x) AS one(x)");
        run(&mut conn, "CREATE MACRO s.two(x) AS x");
        run(&mut conn, "CREATE TABLE used(i INTEGER DEFAULT main.two(1))");
        run(&mut conn, "CREATE TABLE other(i INTEGER DEFAULT s.two(1))");
    }
    {
        let mut conn = Database::open(path, false).unwrap().connect().unwrap();
        assert_eq!(conn.query("DROP MACRO one").unwrap_err().kind, ErrorKind::Dependency);
        run(&mut conn, "DROP MACRO one CASCADE");
        assert!(conn.query("FROM used").is_err());
        run(&mut conn, "FROM other");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
