//! ORDER BY of set operations, struct UNNEST and positions.

use pintaildb::{Connection, Database};

fn connect(setup: &[&str]) -> Connection {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in setup {
        conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    conn
}

/// The rows of `sql`, their values separated by `|` and the rows by `, `.
fn rows(conn: &mut Connection, sql: &str) -> String {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let text = |row: usize, column: usize| result.try_value(column, row).unwrap().try_to_string().unwrap();
    let row = |row: usize| {
        (0..result.names.len())
            .map(|c| text(row, c))
            .collect::<Vec<_>>()
            .join("|")
    };
    (0..result.row_count()).map(row).collect::<Vec<_>>().join(", ")
}

fn error(conn: &mut Connection, sql: &str) -> String {
    match conn.query(sql) {
        Ok(_) => panic!("{sql}: not refused"),
        Err(error) => error.to_string(),
    }
}

#[test]
fn a_set_operation_is_ordered_by_expressions_of_its_select_lists() {
    let mut conn = connect(&[
        "CREATE TABLE t1 AS FROM (VALUES (1, 'a'), (NULL, 'b'), (3, 'c')) v(i, s)",
        "CREATE TABLE t2 AS FROM (VALUES (2, 'd'), (4, 'e')) v(i, s)",
    ]);
    let union = "SELECT i, s FROM t1 UNION ALL SELECT i, s FROM t2 ORDER BY";
    for (order, expected) in [
        ("i IS NULL, i DESC", "4|e, 3|c, 2|d, 1|a, NULL|b"),
        ("CASE WHEN s = 'e' THEN 0 ELSE 1 END, s LIMIT 2", "4|e, 1|a"),
        ("t1.s DESC LIMIT 1", "4|e"),
    ] {
        assert_eq!(rows(&mut conn, &format!("{union} {order}")), expected, "{order}");
    }
    // the columns after a star, or a struct with several fields, are further along
    let sql = "SELECT *, -i FROM t2 UNION ALL SELECT *, -i FROM t1 ORDER BY -i LIMIT 2";
    assert_eq!(rows(&mut conn, sql), "4|e|-4, 3|c|-3");
    let sql =
        "SELECT unnest({'a': 0, 'b': i}), -i FROM t2 UNION ALL SELECT unnest({'a': 0, 'b': i}), -i FROM t2 WHERE i = 2
               ORDER BY -i";
    assert_eq!(rows(&mut conn, sql), "0|4|-4, 0|2|-2, 0|2|-2");
    // an expression of the select lists beside one over the result
    let sql = "SELECT i + 1 AS x, s FROM t1 UNION ALL SELECT i + 1 AS x, s FROM t2 ORDER BY x IS NULL, i + 1 DESC";
    assert_eq!(rows(&mut conn, sql), "5|e, 4|c, 3|d, 2|a, NULL|b");
}

#[test]
fn a_position_is_a_column_of_the_result() {
    let mut conn = connect(&[
        "CREATE TABLE m(s STRUCT(a VARCHAR, b VARCHAR), x VARCHAR)",
        "INSERT INTO m VALUES ({'a': 'p1', 'b': 'n3'}, 'B'), ({'a': 'p2', 'b': 'n1'}, 'a')",
    ]);
    for (order, expected) in [
        ("2", "p2|n1|a, p1|n3|B"),
        ("#2", "p2|n1|a, p1|n3|B"),
        ("#3", "p1|n3|B, p2|n1|a"),
        ("#3 COLLATE NOCASE", "p2|n1|a, p1|n3|B"),
    ] {
        let sql = format!("SELECT unnest(s), x FROM m ORDER BY {order}");
        assert_eq!(rows(&mut conn, &sql), expected, "{sql}");
    }
    assert_eq!(
        rows(&mut conn, "SELECT unnest(s) AS u FROM m ORDER BY u DESC"),
        "p2|n1, p1|n3"
    );
    let sql = "SELECT ARRAY(SELECT * FROM (SELECT x, s.b FROM m) ORDER BY x || 'a' = '', 2)";
    assert_eq!(rows(&mut conn, sql), "[a, B]");
    for sql in [
        "SELECT unnest(s), x FROM m ORDER BY #4",
        "SELECT x FROM m ORDER BY x || 'a', 2",
        "SELECT ARRAY(SELECT x FROM m ORDER BY x || 'a', 2)",
        "SELECT ARRAY(SELECT DISTINCT ON (2) x FROM m ORDER BY x || 'a')",
    ] {
        assert!(error(&mut conn, sql).contains("ORDER term out of range"), "{sql}");
    }
}
