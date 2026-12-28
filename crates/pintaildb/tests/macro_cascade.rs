//! `DROP MACRO ... CASCADE` deletes tables with their rows, so only those that use the macro.

use pintaildb::{Connection, Database, ErrorKind};

fn run(conn: &mut Connection, sql: &str) {
    conn.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
}

#[test]
fn a_table_that_calls_a_built_in_function_stays() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    run(&mut conn, "CREATE SCHEMA s");
    run(&mut conn, "CREATE TABLE t(i VARCHAR, g VARCHAR AS (lower(i)))");
    run(&mut conn, "INSERT INTO t VALUES ('A')");
    run(&mut conn, "CREATE MACRO s.lower(x) AS 'a'");
    run(&mut conn, "DROP MACRO s.lower CASCADE");
    run(&mut conn, "FROM t");
}

#[test]
fn a_table_that_calls_a_macro_of_another_schema_stays() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    run(&mut conn, "CREATE SCHEMA s");
    run(&mut conn, "CREATE SCHEMA s2");
    run(&mut conn, "CREATE MACRO main.m(x) AS x + 1");
    run(&mut conn, "CREATE MACRO s.m(x) AS x + 2");
    run(&mut conn, "CREATE MACRO s2.m(x) AS x + 3");
    run(&mut conn, "CREATE TABLE near(i INTEGER, g INTEGER AS (m(i)))");
    run(&mut conn, "CREATE TABLE qualified(i INTEGER, g INTEGER AS (s.m(i)))");
    run(&mut conn, "DROP MACRO s2.m CASCADE");
    run(&mut conn, "FROM near");
    run(&mut conn, "FROM qualified");
    run(&mut conn, "DROP MACRO s.m CASCADE");
    run(&mut conn, "FROM near");
    assert!(conn.query("FROM qualified").is_err());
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
    run(&mut conn, "CREATE TABLE main.t(i INTEGER, g INTEGER AS (m(i)))");
    run(&mut conn, "RESET search_path");
    run(&mut conn, "CREATE MACRO s2.m(x) AS x + 2");
    for name in ["s.m", "s2.m"] {
        let error = conn.query(&format!("DROP MACRO {name} CASCADE")).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Dependency, "{error}");
        run(&mut conn, &format!("SELECT {name}(1)"));
    }
    run(&mut conn, "DROP TABLE t");
    run(&mut conn, "DROP MACRO s2.m CASCADE");
    run(&mut conn, "DROP MACRO s.m CASCADE");
}
