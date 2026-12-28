//! Parameters of macros in the FROM clause of their body.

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
fn a_parameter_is_read_in_nearest_pivot_and_match_recognize() {
    let mut conn = connect(&[
        "CREATE MACRO closest(x) AS (
           SELECT t.v FROM (VALUES (0)) q(z) JOIN (VALUES (1), (10)) t(v) NEAREST 1 BY DISTANCE abs(t.v - x))",
        "CREATE MACRO pivoted(x) AS (
           SELECT * FROM (PIVOT (SELECT 1 AS k, 2 AS v) ON (k + x) IN (3) USING sum(v)))",
        "CREATE MACRO matched(x) AS TABLE
           SELECT c FROM (SELECT unnest(range(x)) AS v)
           MATCH_RECOGNIZE (ORDER BY v MEASURES count(*) AS c PATTERN (A+) DEFINE A AS v < x - 1)",
    ]);
    assert_eq!(rows(&mut conn, "SELECT closest(9), closest(2)"), "10|1");
    assert_eq!(rows(&mut conn, "SELECT pivoted(2), pivoted(5)"), "2|NULL");
    assert_eq!(rows(&mut conn, "FROM matched(4)"), "3");
}
