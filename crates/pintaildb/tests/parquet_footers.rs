//! A scan parses each file's footer once for the query, and a query run again reads the files as they are then:
//! a prepared statement, run after its file was written again, sees the new file.

use pintaildb::{Connection, Database};

/// A file removed when it is dropped.
struct File(std::path::PathBuf);

impl Drop for File {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn rows(conn: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = conn.query(sql).unwrap();
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.try_value(column, row).unwrap().try_to_string().unwrap())
                .collect()
        })
        .collect()
}

#[test]
fn a_prepared_statement_reads_the_file_as_it_is_when_it_runs() {
    let db = Database::open_in_memory().unwrap();
    let mut conn = db.connect().unwrap();
    let file = File(std::env::temp_dir().join(format!("pintaildb_footers_{}.parquet", std::process::id())));
    let path = file.0.display().to_string();
    conn.query(&format!("COPY (SELECT range AS a FROM range(10)) TO '{path}'"))
        .unwrap();
    conn.query(&format!(
        "PREPARE q AS SELECT count(*), sum(a) FROM '{path}' WHERE a >= ?"
    ))
    .unwrap();
    assert_eq!(rows(&mut conn, "EXECUTE q(0)"), [["10", "45"]]);
    // another file at the path, of more rows and row groups, and another schema
    conn.query(&format!(
        "COPY (SELECT range AS a, range * 2 AS b FROM range(1000, 1500)) TO '{path}' (ROW_GROUP_SIZE 100)"
    ))
    .unwrap();
    assert_eq!(rows(&mut conn, "EXECUTE q(0)"), [["500", "624750"]]);
    assert_eq!(
        rows(
            &mut conn,
            &format!("SELECT count(*), max(b) FROM '{path}' WHERE a >= 1400")
        ),
        [["100", "2998"]]
    );
}
