//! INSERT, UPDATE and DELETE inside WITH: they run once, beside every statement that may have them, or the statement is
//! refused.

use pintaildb::{Connection, Database};

fn connect() -> Connection {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    conn.query("CREATE TABLE t(i INTEGER)").unwrap();
    conn.query("INSERT INTO t VALUES (0), (100)").unwrap();
    conn
}

fn one(conn: &mut Connection, sql: &str) -> String {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

fn rows(conn: &mut Connection) -> String {
    one(conn, "SELECT list(i ORDER BY i) FROM t")
}

const INSERT: &str = "WITH ins AS (INSERT INTO t VALUES (300) RETURNING i)";

#[test]
fn an_insert_beside_a_merge_is_kept() {
    // read by the MERGE or not
    for (merge, expected) in [
        (
            "MERGE INTO t USING (VALUES (5)) s(i) ON t.i = s.i WHEN NOT MATCHED THEN INSERT VALUES (5)",
            "[0, 5, 100, 300]",
        ),
        (
            "MERGE INTO t USING (VALUES (300)) s(i) ON t.i = s.i WHEN MATCHED THEN UPDATE SET i = 301",
            "[0, 100, 301]",
        ),
        (
            "MERGE INTO t USING ins s ON t.i = s.i WHEN MATCHED THEN UPDATE SET i = 302",
            "[0, 100, 302]",
        ),
    ] {
        let mut conn = connect();
        conn.query(&format!("{INSERT} {merge}")).unwrap();
        assert_eq!(rows(&mut conn), expected, "{merge}");
    }
    let mut conn = connect();
    let returned = one(
        &mut conn,
        &format!("{INSERT} MERGE INTO t USING ins s ON t.i = s.i WHEN MATCHED THEN UPDATE SET i = 303 RETURNING t.i"),
    );
    assert_eq!(returned, "303");
}

#[test]
fn a_merge_that_fails_takes_the_insert_back() {
    let mut conn = connect();
    let merge = "MERGE INTO t USING (VALUES (300)) s(i) ON t.i = s.i WHEN MATCHED THEN UPDATE SET i = 'x'::INTEGER";
    assert!(conn.query(&format!("{INSERT} {merge}")).is_err());
    assert_eq!(rows(&mut conn), "[0, 100]");
}

#[test]
fn a_table_is_made_from_what_an_insert_returns() {
    let mut conn = connect();
    conn.query(&format!("CREATE TABLE copied AS {INSERT} SELECT i + 1 AS j FROM ins"))
        .unwrap();
    assert_eq!(one(&mut conn, "SELECT list(j) FROM copied"), "[301]");
    assert_eq!(rows(&mut conn), "[0, 100, 300]");
}

#[test]
fn a_write_that_would_not_run_is_refused() {
    let mut conn = connect();
    for sql in [
        format!("SELECT * FROM ({INSERT} SELECT 1)"),
        format!("INSERT INTO t {INSERT} SELECT 1"),
        format!("CREATE VIEW v AS {INSERT} SELECT 1"),
        format!("WITH a AS ({INSERT} SELECT 1) SELECT * FROM a"),
    ] {
        assert!(conn.query(&sql).is_err(), "{sql}");
    }
    assert_eq!(rows(&mut conn), "[0, 100]");
}
