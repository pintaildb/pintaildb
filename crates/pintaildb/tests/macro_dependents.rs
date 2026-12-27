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
