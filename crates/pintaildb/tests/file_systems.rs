//! The readers go through the database's file system (docs/OBJECT_STORAGE_DESIGN.md, 4b): Parquet, CSV and JSON, on
//! the statement's thread and on the worker threads, so `disabled_filesystems` stops all of them, as in C++.

use pintaildb::Database;

fn text(connection: &mut pintaildb::Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap();
    result.value(0, 0).try_to_string().unwrap()
}

#[test]
fn a_disabled_local_file_system_stops_every_reader() {
    let dir = std::env::temp_dir().join(format!("pintail-file-systems-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.to_str().unwrap().to_string();
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "SET threads = 4; \
             COPY (SELECT range AS i, range::VARCHAR AS s FROM range(300000)) TO '{dir}/t.parquet' (ROW_GROUP_SIZE 10000); \
             COPY (SELECT range AS i FROM range(1000)) TO '{dir}/t.csv'; \
             COPY (SELECT range AS i FROM range(1000)) TO '{dir}/t.json'"
        ))
        .unwrap();
    // read on many threads, with the footer, statistics and bloom filters read through it
    assert_eq!(
        text(
            &mut connection,
            &format!("SELECT sum(i) FROM '{dir}/t.parquet' WHERE s <> '7'")
        ),
        "44999849993"
    );
    assert_eq!(
        text(&mut connection, &format!("SELECT count(*) FROM '{dir}/*.parquet'")),
        "300000"
    );
    assert_eq!(
        text(&mut connection, &format!("SELECT sum(i) FROM '{dir}/t.csv'")),
        "499500"
    );
    assert_eq!(
        text(&mut connection, &format!("SELECT sum(i) FROM '{dir}/t.json'")),
        "499500"
    );
    connection
        .query("SET disabled_filesystems = 'LocalFileSystem'")
        .unwrap();
    for sql in [
        format!("SELECT sum(i) FROM read_parquet('{dir}/t.parquet')"),
        format!("SELECT count(*) FROM parquet_metadata('{dir}/t.parquet')"),
        format!("SELECT sum(i) FROM read_csv('{dir}/t.csv')"),
        format!("SELECT sum(i) FROM read_json('{dir}/t.json')"),
    ] {
        let error = connection.query(&sql).err().unwrap_or_else(|| panic!("{sql} ran"));
        assert!(
            error
                .to_string()
                .contains("File system LocalFileSystem has been disabled by configuration"),
            "{sql}: {error}"
        );
    }
    drop((connection, database));
    let _ = std::fs::remove_dir_all(&dir);
}
