//! The optimizer works out the statistics of only the columns of a Parquet scan that the query reads; those it reads
//! still have them, through a view of all of a file's columns too, and a filter they rule out empties the plan.

use pintaildb::{Connection, Database};

fn text(conn: &mut Connection, sql: &str) -> String {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .flat_map(|row| (0..result.column_count()).map(move |column| (row, column)))
        .map(|(row, column)| result.try_value(column, row).unwrap().try_to_string().unwrap())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_filter_the_statistics_of_a_read_column_rule_out_empties_the_plan() {
    let db = Database::open_in_memory().unwrap();
    let mut conn = db.connect().unwrap();
    let path = std::env::temp_dir().join(format!("pintaildb_read_statistics_{}.parquet", std::process::id()));
    let file = path.display().to_string();
    conn.query(&format!(
        "COPY (SELECT range AS a, range % 300 AS b, 'x' || range AS c FROM range(10000)) TO '{file}'"
    ))
    .unwrap();
    conn.query(&format!("CREATE VIEW v AS SELECT * REPLACE (b + 0 AS b) FROM '{file}'"))
        .unwrap();
    for query in [
        format!("SELECT count(*) FROM '{file}' WHERE a > 100000"),
        "SELECT a FROM v WHERE a > 100000".to_string(),
        "SELECT c FROM v WHERE b > 1000".to_string(),
    ] {
        let plan = text(&mut conn, &format!("EXPLAIN {query}"));
        assert!(
            plan.contains("EMPTY_RESULT") || plan.contains("Empty Result"),
            "{query}:\n{plan}"
        );
        assert_eq!(
            text(&mut conn, &query),
            format!("{}", if query.contains("count") { "0" } else { "" })
        );
    }
    assert_eq!(
        text(&mut conn, "SELECT count(*), max(b) FROM v WHERE a > 9990"),
        "9\n99"
    );
    let _ = std::fs::remove_file(&path);
}
