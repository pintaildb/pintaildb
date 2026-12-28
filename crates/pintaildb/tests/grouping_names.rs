//! What GROUP BY, HAVING and USING KEY name.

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
fn a_subquery_reads_the_alias_of_a_group() {
    let mut conn = connect(&["CREATE TABLE t AS SELECT range AS a FROM range(5)"]);
    for groups in ["2, x", "x"] {
        let sql = format!("SELECT (SELECT x + 100), a % 2 AS x, count(*) FROM t GROUP BY {groups} ORDER BY 2");
        assert_eq!(rows(&mut conn, &sql), "100|0|3, 101|1|2", "{sql}");
    }
    let sql = "SELECT (SELECT (SELECT x + 100)), a % 2 AS x FROM t GROUP BY 2, x ORDER BY 2";
    assert_eq!(rows(&mut conn, sql), "100|0, 101|1");
    // a column of the subquery comes first
    let sql = "SELECT (SELECT max(x) FROM (VALUES (7)) v(x)), a % 2 AS x FROM t GROUP BY 2, x ORDER BY 2";
    assert_eq!(rows(&mut conn, sql), "7|0, 7|1");
}

#[test]
fn group_by_all_refuses_a_window_over_ungrouped_columns() {
    let mut conn = connect(&["CREATE TABLE t AS SELECT range % 3 AS g, range AS v FROM range(10)"]);
    let sql = "SELECT g, 10 * rank() OVER (ORDER BY sum(v)) + 1 FROM t GROUP BY ALL ORDER BY g";
    assert_eq!(rows(&mut conn, sql), "0|31, 1|11, 2|21");
    for sql in [
        "SELECT g, rank() OVER (ORDER BY v) FROM t GROUP BY ALL",
        "SELECT g, 1 + rank() OVER (ORDER BY v) FROM t GROUP BY ALL",
    ] {
        assert!(
            error(&mut conn, sql).contains("Cannot group on a window clause"),
            "{sql}"
        );
    }
}

#[test]
fn a_column_is_not_both_key_and_aggregate_of_using_key() {
    let mut conn = connect(&[]);
    for keys in ["a, c, max(c)", "a, max(c), c"] {
        let sql = format!(
            "WITH RECURSIVE r(a, b, c) USING KEY ({keys}) AS (
               SELECT 1, 1, 1 UNION ALL SELECT a, b - 1, c FROM r WHERE b > 0) FROM r"
        );
        assert!(
            error(&mut conn, &sql).contains("cannot be used as both key and aggregate"),
            "{sql}"
        );
    }
}
