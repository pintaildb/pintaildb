//! A NULL cast to a UNION is a value of its first member and not NULL, so a filter on it keeps the rows that an outer join fills up.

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
fn rows_without_a_match_stay() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    for sql in [
        "CREATE TABLE l AS SELECT * FROM (VALUES (1), (2), (3)) t(id)",
        "CREATE TABLE r AS SELECT * FROM (VALUES (1, 10), (2, NULL)) t(id, x)",
    ] {
        connection.query(sql).unwrap();
    }
    for join in ["l LEFT JOIN r ON l.id = r.id", "r RIGHT JOIN l ON l.id = r.id"] {
        let mut ids = |filter: &str| {
            rows(
                &mut connection,
                &format!("SELECT l.id FROM {join} WHERE {filter} ORDER BY 1"),
            )
        };
        let is_union = ids("CAST(r.x AS UNION(a INTEGER, b VARCHAR)) IS NOT NULL");
        let is_null = ids("CAST(r.x AS UNION(a INTEGER, b VARCHAR)) IS NULL");
        assert_eq!(is_union.len() + is_null.len(), 3, "{join}");
        // as the same cast gives in the select list, where no join is simplified
        let sql = format!(
            "SELECT id FROM (SELECT l.id, CAST(r.x AS UNION(a INTEGER, b VARCHAR)) IS NOT NULL AS u FROM {join} OFFSET 0) \
             WHERE u ORDER BY 1"
        );
        assert_eq!(is_union, rows(&mut connection, &sql), "{join}");
    }
}
