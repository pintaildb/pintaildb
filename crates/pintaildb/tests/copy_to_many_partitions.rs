//! A COPY to more partitions than a process can have files open.

use pintaildb::Database;

#[test]
fn a_file_is_closed_once_it_has_its_rows() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in [
        "SET partitioned_write_flush_threshold = 1000000",
        "SET partitioned_write_max_open_files = 100000",
        "CREATE TABLE t AS SELECT (i % 5000)::INTEGER AS p, i::INTEGER AS v FROM range(50000) t(i)",
    ] {
        connection.query(sql).unwrap();
    }
    for format in ["parquet", "csv"] {
        let directory = std::env::temp_dir().join(format!("pintaildb-many-partitions-{}-{format}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let path = directory.display();
        connection
            .query(&format!("COPY t TO '{path}' (FORMAT {format}, PARTITION_BY (p))"))
            .unwrap_or_else(|e| panic!("{format}: {e}"));
        let sql = format!(
            "SELECT count(*), count(DISTINCT p), sum(v), count(DISTINCT filename) \
             FROM read_{format}('{path}/**/*.{format}', hive_partitioning = true, filename = true)"
        );
        let result = connection.query(&sql).unwrap();
        let values: Vec<String> = (0..4)
            .map(|column| result.try_value(column, 0).unwrap().try_to_string().unwrap())
            .collect();
        assert_eq!(values, ["50000", "5000", "1249975000", "5000"], "{format}");
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
