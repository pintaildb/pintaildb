//! UNNEST over aggregates in a correlated subquery.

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

#[test]
fn every_outer_row_has_its_own_result() {
    let mut conn = connect(&[
        "CREATE TABLE o AS FROM (VALUES (1), (2), (3)) v(k)",
        "CREATE TABLE i AS FROM (VALUES (1, 10), (1, 20), (2, 5)) v(k, x)",
    ]);
    for (unnest, expected) in [
        ("unnest([coalesce(sum(i.x), 0)])", "1|30, 2|5, 3|0"),
        ("unnest([[sum(i.x)]])", "1|[30], 2|[5], 3|[NULL]"),
        (
            "unnest([{'a': coalesce(sum(i.x), 0)}], recursive := true)",
            "1|30, 2|5, 3|0",
        ),
        ("unnest({'a': coalesce(max(i.x), 0)})", "1|20, 2|5, 3|0"),
    ] {
        let sql = format!("SELECT o.k, (SELECT {unnest} FROM i WHERE i.k = o.k) FROM o ORDER BY o.k");
        assert_eq!(rows(&mut conn, &sql), expected, "{sql}");
    }
}
