//! Partitions whose folders a file system takes for the same one, as `k=a` and `k=A` on most Macs: no row is lost, and
//! each reads with its own value.

use pintaildb::{Connection, Database};

fn value(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.value(0, 0).try_to_string().unwrap()
}

const ROWS: &str = "(VALUES ('a', 'x', 1), ('A', 'x', 2), ('é', 'x', 3), ('É', 'X', 4), (NULL, 'x', 5), \
                    ('A', 'X', 6), ('a b', 'x', 7), ('A B', 'x', 8)) v(k, l, i)";

#[test]
fn each_row_keeps_its_value() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    for (number, (format, options)) in [
        ("parquet", ""),
        ("csv", ""),
        ("json", ""),
        ("parquet", ", FILENAME_PATTERN 'part_{uuid}'"),
    ]
    .iter()
    .enumerate()
    {
        let directory = std::env::temp_dir().join(format!("pintaildb-case-{}-{number}", std::process::id()));
        let path = directory.display();
        let list = |source: &str| {
            format!("SELECT list({{k: k::VARCHAR, l: l::VARCHAR, i: i::INTEGER}} ORDER BY i)::VARCHAR FROM {source}")
        };
        connection
            .query(&format!(
                "COPY (FROM {ROWS}) TO '{path}' (FORMAT {format}, PARTITION_BY (k, l){options})"
            ))
            .unwrap();
        let files = format!("read_{format}('{path}/**/*.{format}', hive_partitioning = true)");
        let expected = value(&mut connection, &list(ROWS));
        assert_eq!(value(&mut connection, &list(&files)), expected, "{format}{options}");
        std::fs::remove_dir_all(&directory).unwrap();
    }
}

#[test]
fn rows_added_to_a_folder_of_another_case_keep_their_value() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let directory = std::env::temp_dir().join(format!("pintaildb-case-append-{}", std::process::id()));
    let path = directory.display();
    for key in ["a", "A", "a"] {
        connection
            .query(&format!(
                "COPY (SELECT '{key}' AS k, 1 AS i) TO '{path}' (FORMAT parquet, PARTITION_BY (k), APPEND)"
            ))
            .unwrap();
    }
    let sql = format!("SELECT list(k::VARCHAR ORDER BY k)::VARCHAR FROM read_parquet('{path}/**/*.parquet')");
    assert_eq!(value(&mut connection, &sql), "[A, a, a]");
    std::fs::remove_dir_all(&directory).unwrap();
}
