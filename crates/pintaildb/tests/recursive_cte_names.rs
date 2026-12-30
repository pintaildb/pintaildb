//! A CTE inside of a recursive CTE can have the name of the outer one, and then hides it.

use pintaildb::{Connection, Database};

/// The rows of `sql`, each with its values between bars.
fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            let values: Vec<String> = (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect();
            values.join("|")
        })
        .collect()
}

#[test]
fn an_inner_cte_hides_the_recursive_one() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    let inner = "WITH RECURSIVE cte(i) AS (SELECT 0 AS i UNION ALL SELECT 1234 AS i) SELECT max(i) FROM cte";
    connection
        .query(&format!("CREATE FUNCTION fun() AS TABLE ({inner})"))
        .unwrap();
    for subquery in [inner, "FROM fun()", "WITH cte(i) AS (SELECT 1234) SELECT i FROM cte"] {
        let sql = format!(
            "WITH RECURSIVE cte(i, j) AS (SELECT 0, 0 UNION ALL SELECT i + 1, ({subquery}) FROM cte WHERE i = 0) \
             SELECT * FROM cte ORDER BY ALL"
        );
        assert_eq!(rows(&mut connection, &sql), ["0|0", "1|1234"], "{subquery}");
    }
    // the inner one can read the outer one
    let sql = "WITH RECURSIVE t(i) AS (SELECT 1 UNION ALL (WITH t AS (SELECT i + 1 AS i FROM t WHERE i < 3) SELECT i FROM t)) \
               SELECT * FROM t ORDER BY ALL";
    assert_eq!(rows(&mut connection, sql), ["1", "2", "3"]);
}
