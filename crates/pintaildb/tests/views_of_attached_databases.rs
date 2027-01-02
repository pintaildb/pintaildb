//! A view of a database keeps working when that is attached under another name.

use pintaildb::Database;

#[test]
fn a_view_finds_its_tables_under_another_name_of_the_database() {
    let file = std::env::temp_dir().join(format!("pintaildb-view-alias-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let queries = [
        ("PIVOT db1.t ON x IN (42) USING count(*)", 1),
        ("UNPIVOT db1.t ON x INTO NAME n VALUE val", 1),
        ("SELECT * FROM (UNPIVOT db1.t ON x INTO NAME n VALUE val) q, db1.t", 1),
        (
            "SELECT (SELECT count(*) FROM (UNPIVOT db1.t ON x INTO NAME n VALUE val)) AS c",
            1,
        ),
        ("PIVOT db1.t ON x IN (42) USING sum(db1.main.same(x))", 1),
        (
            "WITH RECURSIVE r AS (SELECT x FROM db1.t UNION ALL SELECT r.x + 1 FROM r, db1.t WHERE r.x < 45) FROM r",
            4,
        ),
    ];
    let mut statements = vec![
        format!("ATTACH '{}' AS db1", file.display()),
        "CREATE TABLE db1.t (x INTEGER)".to_string(),
        "INSERT INTO db1.t VALUES (42)".to_string(),
        "CREATE MACRO db1.same(v) AS v".to_string(),
    ];
    for (number, (query, _)) in queries.iter().enumerate() {
        statements.push(format!("CREATE VIEW db1.v{number} AS {query}"));
    }
    statements.push("DETACH db1".to_string());
    statements.push(format!("ATTACH '{}' AS db2", file.display()));
    for sql in &statements {
        connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    for (number, (query, rows)) in queries.iter().enumerate() {
        let result = connection
            .query(&format!("FROM db2.v{number}"))
            .unwrap_or_else(|e| panic!("{query}: {e}"));
        assert_eq!(result.row_count(), *rows, "{query}");
    }
    drop(connection);
    std::fs::remove_file(&file).unwrap();
}
