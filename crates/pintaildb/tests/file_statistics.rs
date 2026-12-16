//! `read_parquet` with files given as STRUCTs that have `column_statistics`: a file whose statistics rule out a
//! filter is not read (what `iceberg_scan` gives from the bounds of its manifests).

use pintaildb::Database;

fn text(connection: &mut pintaildb::Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap();
    (0..result.row_count())
        .map(|row| result.value(0, row).try_to_string().unwrap())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn files_the_given_statistics_rule_out_are_skipped() {
    let dir = std::env::temp_dir().join(format!("pintail-file-statistics-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.to_str().unwrap().to_string();
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "COPY (SELECT range AS i FROM range(10)) TO '{dir}/a.parquet'; \
             COPY (SELECT range AS i FROM range(10)) TO '{dir}/b.parquet'"
        ))
        .unwrap();
    // b says its values are 1000 to 2000 and none is NULL: what it says is taken, not checked
    let files = format!(
        "[{{'filename': '{dir}/a.parquet', 'column_statistics': MAP {{}}::MAP(VARCHAR, MAP(VARCHAR, VARCHAR))}}, \
          {{'filename': '{dir}/b.parquet', 'column_statistics': MAP {{'i': MAP {{'min': '1000', 'max': '2000', \
          'null_count': '0'}}}}}}]"
    );
    assert_eq!(
        text(&mut connection, &format!("SELECT count(*) FROM read_parquet({files})")),
        "20"
    );
    assert_eq!(
        text(
            &mut connection,
            &format!("SELECT count(*) FROM read_parquet({files}) WHERE i < 5")
        ),
        "5"
    );
    assert_eq!(
        text(
            &mut connection,
            &format!("SELECT count(*) FROM read_parquet({files}) WHERE i IS NULL")
        ),
        "0"
    );
    let result = connection
        .query(&format!("EXPLAIN SELECT i FROM read_parquet({files}) WHERE i < 5"))
        .unwrap();
    let plan = result.value(1, 0).try_to_string().unwrap();
    assert!(plan.contains("Scanning Files: 1/2"), "{plan}");
    // a statistic that names no column of the scan is an error
    let error = connection
        .query(&format!(
            "SELECT * FROM read_parquet([{{'filename': '{dir}/a.parquet', 'column_statistics': \
             MAP {{'nope': MAP {{'min': '1'}}}}}}])"
        ))
        .unwrap_err();
    assert!(error.to_string().contains("names no column"), "{error}");
    let _ = std::fs::remove_dir_all(&dir);
}
