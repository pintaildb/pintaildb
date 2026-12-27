//! Serialized statements that no query is written as.

use pintaildb::{Connection, Database};

fn connect(setup: &[&str]) -> Connection {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in setup {
        conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    conn
}

fn error(conn: &mut Connection, sql: &str) -> String {
    match conn.query(sql) {
        Ok(_) => panic!("{sql}: not refused"),
        Err(error) => error.to_string(),
    }
}

#[test]
fn a_statement_with_missing_parts_is_refused() {
    let mut conn = connect(&["CREATE TABLE t AS SELECT 1 AS a, 'x' AS b, 2 AS c"]);
    let unpivot = "SELECT * FROM (SELECT 1 AS id, 2 AS a1, 3 AS a2) UNPIVOT (v FOR n IN (a1, a2))";
    let pivot = "SELECT * FROM t PIVOT (sum(a) FOR b IN (''x'') GROUP BY c)";
    for (query, path, value, expected) in [
        (
            "SELECT a FROM t ORDER BY a",
            "node.modifiers[0].orders",
            "[]",
            "ORDER BY without expressions",
        ),
        (
            pivot,
            "node.from_table.pivots[0].unpivot_names",
            r#"["n"]"#,
            "UNPIVOT names",
        ),
        (
            unpivot,
            "node.from_table.pivots[0].unpivot_names",
            "[]",
            "exactly one unpivot clause",
        ),
        (
            unpivot,
            "node.from_table.groups",
            r#"["id"]"#,
            "exactly one unpivot clause",
        ),
    ] {
        let whole = format!("SELECT * FROM json_execute_serialized_sql(json_serialize_sql('{query}'))");
        conn.query(&whole).unwrap_or_else(|e| panic!("{whole}: {e}"));
        let sql = format!(
            "SELECT * FROM json_execute_serialized_sql(
               json_set(json_serialize_sql('{query}'), '$.statements[0].{path}', '{value}'))"
        );
        let error = error(&mut conn, &sql);
        assert!(error.contains(expected), "{sql}: {error}");
    }
}
