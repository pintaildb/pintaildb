//! Joins and IN over UNION columns: a member that is NULL equals nothing, as `=` says.

use pintaildb::{Connection, Database};

fn one(conn: &mut Connection, sql: &str) -> String {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

#[test]
fn a_null_member_matches_nothing() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in [
        "CREATE TABLE l(id INTEGER, k UNION(i INTEGER, s VARCHAR))",
        "INSERT INTO l VALUES (1, union_value(i := 1)), (2, union_value(i := NULL)), (3, NULL), (4, union_value(s := 'x')),
           (5, union_value(s := NULL)), (6, union_value(i := 2))",
        "CREATE TABLE a(k UNION(i INTEGER, s VARCHAR))",
        "INSERT INTO a VALUES (union_value(i := 1)), (union_value(i := NULL)), (NULL)",
        "CREATE TABLE b(k UNION(i INTEGER, s VARCHAR))",
        "INSERT INTO b VALUES (union_value(s := 'x')), (union_value(s := NULL))",
    ] {
        conn.query(sql).unwrap();
    }
    for (condition, expected) in [
        ("k IN (SELECT k FROM a)", "[1]"),
        ("k IN (SELECT k FROM b)", "[4]"),
        ("k IN (SELECT k FROM a) OR k IN (SELECT k FROM b)", "[1, 4]"),
        ("EXISTS (SELECT 1 FROM b WHERE b.k = l.k)", "[4]"),
        // NULL is as good as another NULL here
        ("EXISTS (SELECT 1 FROM b WHERE b.k IS NOT DISTINCT FROM l.k)", "[4, 5]"),
        ("NOT EXISTS (SELECT 1 FROM b WHERE b.k = l.k)", "[1, 2, 3, 5, 6]"),
    ] {
        let sql = format!("SELECT list(id ORDER BY id) FROM l WHERE {condition}");
        assert_eq!(one(&mut conn, &sql), expected, "{sql}");
    }
    assert_eq!(one(&mut conn, "SELECT count(*) FROM l JOIN b ON l.k = b.k"), "1");
    assert_eq!(one(&mut conn, "SELECT count(*) FROM l LEFT JOIN b ON l.k = b.k"), "6");
}
