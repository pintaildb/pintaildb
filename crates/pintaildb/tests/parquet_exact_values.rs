//! Values that a Parquet file has to give back as they were written, and columns that its readers find.

use pintaildb::{Connection, Database};
use std::path::PathBuf;

fn connection() -> Connection {
    Database::open_in_memory().unwrap().connect().unwrap()
}

fn rows(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let row = |row| {
        let values = (0..result.column_count()).map(|column| result.try_value(column, row).unwrap());
        values
            .map(|value| value.try_to_string().unwrap())
            .collect::<Vec<_>>()
            .join("|")
    };
    (0..result.row_count()).map(row).collect::<Vec<_>>().join(" ")
}

fn path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("pintaildb-parquet-exact-{}-{name}", std::process::id()))
}

#[test]
fn far_apart_integers_of_32_bits_can_be_read_back() {
    let mut connection = connection();
    for (ty, values, bytes) in [
        (
            "INTEGER",
            "-2147483648, 2147483647",
            "80100802FFFFFFFF0F010000000000000000",
        ),
        (
            "INTEGER",
            "-2147483648, 1881417620, -297",
            "80100803FFFFFFFF0FF9A2A1820E1F00000000000000",
        ),
        ("UINTEGER", "2147483648, 0, 4294967295", "80100803FFFFFFFF0F"),
        ("BIGINT", "-9223372036854775808, 9223372036854775807", "801008"),
    ] {
        let file = path("delta");
        let file = file.display();
        connection
            .query(&format!(
                "COPY (SELECT unnest([{values}])::{ty} AS v) TO '{file}' (FORMAT parquet, COMPRESSION uncompressed, \
                 PARQUET_VERSION v2, DICTIONARY_SIZE_LIMIT 0)"
            ))
            .unwrap();
        let read = rows(&mut connection, &format!("FROM read_parquet('{file}')"));
        assert_eq!(read, values.replace(',', ""), "{ty}");
        let sql = format!("SELECT contains(hex(content), '{bytes}') FROM read_blob('{file}')");
        assert_eq!(rows(&mut connection, &sql), "true", "{ty}: {values}");
        std::fs::remove_file(file.to_string()).unwrap();
    }
}

#[test]
fn a_nan_keeps_its_sign() {
    let mut connection = connection();
    for ty in ["FLOAT", "DOUBLE"] {
        let file = path("nan");
        let file = file.display();
        connection
            .query(&format!(
                "COPY (SELECT i, (CASE WHEN i % 2 = 0 THEN 'NaN' ELSE '-NaN' END)::{ty} AS x FROM range(4096) t(i)) \
                 TO '{file}' (FORMAT parquet)"
            ))
            .unwrap();
        let sql = format!("SELECT count_if(signbit(x) = (i % 2 = 1)) FROM read_parquet('{file}')");
        assert_eq!(rows(&mut connection, &sql), "4096", "{ty}");
        let sql = format!("SELECT count(*) FROM read_parquet('{file}') WHERE x = 'NaN'::{ty}");
        assert_eq!(rows(&mut connection, &sql), "4096", "{ty}");
        std::fs::remove_file(file.to_string()).unwrap();
    }
}

#[test]
fn a_max_is_a_value_of_the_column_where_a_nan_is_only_possible() {
    let file = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/float_bounds_without_nan_count.parquet");
    let mut connection = connection();
    let sql = format!(
        "SELECT max(doubles), max(floats) FROM read_parquet('{}', can_have_nan := true)",
        file.display()
    );
    assert_eq!(rows(&mut connection, &sql), "98.98346963218356|99.441986");
}

#[test]
fn a_schema_finds_the_element_of_a_list_by_any_name() {
    let mut connection = connection();
    let file = path("lists");
    let file = file.display();
    connection
        .query(&format!(
            "COPY (SELECT [[1, 2], [], NULL] AS l) TO '{file}' (FORMAT parquet)"
        ))
        .unwrap();
    for (outer, inner) in [("element", "list"), ("item", "array"), ("bag", "x")] {
        let sql = format!(
            "FROM read_parquet('{file}', schema = MAP {{'l': {{name: 'l', type: 'INTEGER[][]', default_value: NULL, \
             children: MAP {{'{outer}': {{name: 'element', type: 'INTEGER[]', default_value: NULL, \
             children: MAP {{'{inner}': {{name: 'element', type: 'INTEGER', default_value: 7, children: NULL}}}}}}}}}}}})"
        );
        assert_eq!(rows(&mut connection, &sql), "[[1, 2], [], NULL]", "{outer}, {inner}");
    }
    std::fs::remove_file(file.to_string()).unwrap();
}

#[test]
fn escaped_partition_values_get_their_types() {
    let mut connection = connection();
    let directory = path("partitions");
    let directory = directory.display();
    connection
        .query(&format!(
            "COPY (SELECT TIMESTAMP '2024-01-01 12:30:00' AS ts, TIME '12:30:00' AS t, 1 AS v) TO '{directory}' \
             (FORMAT parquet, PARTITION_BY (ts, t))"
        ))
        .unwrap();
    let sql = format!("SELECT typeof(ts), typeof(t), ts, t, v FROM read_parquet('{directory}/**/*.parquet')");
    assert_eq!(
        rows(&mut connection, &sql),
        "TIMESTAMP|TIME|2024-01-01 12:30:00|12:30:00|1"
    );
    let sql = format!("SELECT typeof(ts), typeof(t), ts, t FROM read_blob('{directory}/**/*.parquet')");
    assert_eq!(
        rows(&mut connection, &sql),
        "TIMESTAMP|TIME|2024-01-01 12:30:00|12:30:00"
    );
    std::fs::remove_dir_all(directory.to_string()).unwrap();
}

/// The footer of this file says that it has no rows, and that its row group has six.
#[test]
fn a_file_has_the_rows_of_its_row_groups() {
    let file = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rows_only_in_row_groups.parquet");
    let sql = format!("SELECT id FROM '{}' ORDER BY id", file.display());
    assert_eq!(rows(&mut connection(), &sql), "1 2 3 4 5 6");
    // a column of structs is read another way
    let sql = format!(
        "SELECT id, len(phoneNumbers.phone) FROM '{}' WHERE phoneNumbers IS NOT NULL ORDER BY id",
        file.display()
    );
    assert_eq!(rows(&mut connection(), &sql), "3|0 4|1 5|1 6|3");
}
