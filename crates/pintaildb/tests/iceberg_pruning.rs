//! `iceberg_scan` leaves out the manifests and data files the WHERE rules out by their partitions: a table
//! partitioned by `day(d)` whose second manifest and one data file are missing on disk reads as long as the filter
//! rules them out, and fails where it doesn't.

use pintaildb::Database;

fn count(connection: &mut pintaildb::Connection, sql: &str) -> Result<String, String> {
    match connection.query(sql) {
        Ok(result) => Ok(result.value(0, 0).try_to_string().unwrap()),
        Err(error) => Err(error.to_string()),
    }
}

#[test]
fn manifests_and_files_outside_the_filter_are_not_read() {
    let dir = std::env::temp_dir().join(format!("pintail-iceberg-pruning-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("metadata")).unwrap();
    std::fs::create_dir_all(dir.join("data")).unwrap();
    let dir = dir.to_str().unwrap().to_string();
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // 2020-01-01 is day 18262 (0x4756), 2020-01-02 day 18263, 2020-02-08 day 18300 (0x477C)
    let data_file = |name: &str, day: &str| {
        format!(
            "COPY (SELECT range::BIGINT AS id, DATE '{day}' AS d FROM range(3)) TO '{dir}/data/{name}' \
             (FORMAT parquet, FIELD_IDS {{id: 1, d: 2}});"
        )
    };
    let entry = |name: &str, day: i32| {
        format!(
            "SELECT 1 AS status, NULL::BIGINT AS snapshot_id, NULL::BIGINT AS sequence_number, \
             NULL::BIGINT AS file_sequence_number, {{'content': 0, 'file_path': '{dir}/data/{name}', \
             'file_format': 'PARQUET', 'partition': {{'d_day': {day}}}, 'record_count': 3::BIGINT, \
             'file_size_in_bytes': 100::BIGINT}} AS data_file"
        )
    };
    let manifest = |name: &str, lower: &str, upper: &str| {
        format!(
            "SELECT '{dir}/metadata/{name}' AS manifest_path, 100::BIGINT AS manifest_length, 0 AS partition_spec_id, \
             0 AS content, 1::BIGINT AS sequence_number, 1::BIGINT AS min_sequence_number, \
             1::BIGINT AS added_snapshot_id, [{{'contains_null': false, 'lower_bound': '{lower}'::BLOB, \
             'upper_bound': '{upper}'::BLOB}}] AS partitions"
        )
    };
    let setup = [
        data_file("a.parquet", "2020-01-01"),
        data_file("b.parquet", "2020-01-02"),
        format!(
            "COPY ({} UNION ALL {}) TO '{dir}/metadata/m1.avro' (FORMAT avro);",
            entry("a.parquet", 18262),
            entry("b.parquet", 18263)
        ),
        format!(
            "COPY ({} UNION ALL {}) TO '{dir}/metadata/list.avro' (FORMAT avro);",
            manifest("m1.avro", "\\x56\\x47\\x00\\x00", "\\x57\\x47\\x00\\x00"),
            manifest("m2.avro", "\\x7C\\x47\\x00\\x00", "\\x7C\\x47\\x00\\x00")
        ),
    ];
    for statement in &setup {
        connection.query(statement).unwrap();
    }
    // the manifest m2 was never written, and b.parquet goes now
    std::fs::remove_file(format!("{dir}/data/b.parquet")).unwrap();
    let metadata = format!(
        r#"{{"format-version": 2, "table-uuid": "8f9a3e1c-0000-4000-8000-000000000001", "location": "{dir}",
  "last-sequence-number": 1, "last-updated-ms": 1, "last-column-id": 2, "current-schema-id": 0,
  "schemas": [{{"type": "struct", "schema-id": 0, "fields": [
    {{"id": 1, "name": "id", "required": false, "type": "long"}},
    {{"id": 2, "name": "d", "required": false, "type": "date"}}]}}],
  "default-spec-id": 0, "last-partition-id": 1000,
  "partition-specs": [{{"spec-id": 0, "fields": [{{"name": "d_day", "transform": "day", "source-id": 2, "field-id": 1000}}]}}],
  "default-sort-order-id": 0, "sort-orders": [{{"order-id": 0, "fields": []}}],
  "current-snapshot-id": 1, "properties": {{}},
  "snapshots": [{{"snapshot-id": 1, "sequence-number": 1, "timestamp-ms": 1, "schema-id": 0,
    "manifest-list": "{dir}/metadata/list.avro", "summary": {{"operation": "append"}}}}]}}"#
    );
    std::fs::write(format!("{dir}/metadata/v1.metadata.json"), metadata).unwrap();
    let scan = format!("iceberg_scan('{dir}/metadata/v1.metadata.json')");

    // m2 (2020-02-08) and b.parquet (2020-01-02) are left out
    for filter in [
        "d = DATE '2020-01-01'",
        "d = '2020-01-01'",
        "DATE '2020-01-01' = d",
        "d < DATE '2020-01-02'",
        "d <= DATE '2020-01-01'",
        "d BETWEEN DATE '2019-12-01' AND DATE '2020-01-01'",
        "d IN (DATE '2020-01-01', DATE '2019-01-01')",
        "d = DATE '2020-01-01' AND id >= 0",
        "t.d = DATE '2020-01-01'",
    ] {
        assert_eq!(
            count(
                &mut connection,
                &format!("SELECT count(*) FROM {scan} t WHERE {filter}")
            ),
            Ok("3".to_string()),
            "{filter}"
        );
    }
    // what the filters can't rule out is read, and the missing files are missed
    for filter in [
        "true",
        "d = DATE '2020-01-02'",
        "d > DATE '2020-01-01'",
        "d >= DATE '2020-02-08'",
        "d + 0 = DATE '2020-01-01'",
        "d = DATE '2020-01-01' OR id = 1",
        "d = TIMESTAMP '2020-01-01 12:00:00'",
    ] {
        let result = count(&mut connection, &format!("SELECT count(*) FROM {scan} WHERE {filter}"));
        assert!(result.is_err(), "{filter}: {result:?}");
    }
    // a filter in another SELECT than the one the scan is the table of is not used
    let result = count(
        &mut connection,
        &format!("SELECT count(*) FROM (SELECT * FROM {scan}) WHERE d = DATE '2020-01-01'"),
    );
    assert!(result.is_err(), "{result:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
