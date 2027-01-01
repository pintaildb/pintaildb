//! With `enable_external_access` off, the table functions that extensions register read the same files as the readers of
//! PintailDB itself: those of `allowed_paths` and `allowed_directories`, by whatever way they come to them.

use pintaildb::{Connection, Database};
use pintaildb_database::{ClientContext, DatabaseInstance};

const CLOSED: &str = "file system operations are disabled by configuration";

/// A SQLite database with the table `kinds`.
const SQLITE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/sqlite/types.db");

fn connection() -> Connection {
    Database::open_in_memory().unwrap().connect().unwrap()
}

fn text(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.value(0, 0).try_to_string().unwrap()
}

fn error(connection: &mut Connection, sql: &str) -> String {
    match connection.query(sql) {
        Ok(_) => panic!("{sql} did not fail"),
        Err(error) => error.to_string(),
    }
}

/// The error of `read_csv` for `path`.
fn refused(path: &str) -> String {
    format!("Permission Error: Cannot access file \"{path}\" - {CLOSED}")
}

/// An Iceberg table at `dir` of three rows, whose metadata names the files of `list`, `manifest` and `data`.
fn iceberg_table(connection: &mut Connection, dir: &str, list: &str, manifest: &str, data: &str) {
    for folder in ["metadata", "data"] {
        std::fs::create_dir_all(format!("{dir}/{folder}")).unwrap();
    }
    let write = [
        format!("COPY (SELECT range::BIGINT AS id FROM range(3)) TO '{data}' (FORMAT parquet, FIELD_IDS {{id: 1}})"),
        format!(
            "COPY (SELECT 1 AS status, NULL::BIGINT AS snapshot_id, NULL::BIGINT AS sequence_number, \
             NULL::BIGINT AS file_sequence_number, {{'content': 0, 'file_path': '{data}', 'file_format': 'PARQUET', \
             'partition': {{'id_part': 0}}, 'record_count': 3::BIGINT, 'file_size_in_bytes': 100::BIGINT}} \
             AS data_file) TO '{manifest}' (FORMAT avro)"
        ),
        format!(
            "COPY (SELECT '{manifest}' AS manifest_path, 100::BIGINT AS manifest_length, 0 AS partition_spec_id, \
             0 AS content, 1::BIGINT AS sequence_number, 1::BIGINT AS min_sequence_number, \
             1::BIGINT AS added_snapshot_id) TO '{list}' (FORMAT avro)"
        ),
    ];
    for sql in &write {
        connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let metadata = format!(
        r#"{{"format-version": 2, "table-uuid": "8f9a3e1c-0000-4000-8000-000000000001", "location": "{dir}",
  "last-sequence-number": 1, "last-updated-ms": 1, "last-column-id": 1, "current-schema-id": 0,
  "schemas": [{{"type": "struct", "schema-id": 0, "fields": [
    {{"id": 1, "name": "id", "required": false, "type": "long"}}]}}],
  "default-spec-id": 0, "last-partition-id": 1000,
  "partition-specs": [{{"spec-id": 0, "fields": [{{"name": "id_part", "transform": "void", "source-id": 1, "field-id": 1000}}]}}],
  "default-sort-order-id": 0, "sort-orders": [{{"order-id": 0, "fields": []}}],
  "current-snapshot-id": 1, "properties": {{}},
  "snapshots": [{{"snapshot-id": 1, "sequence-number": 1, "timestamp-ms": 1, "schema-id": 0,
    "manifest-list": "{list}", "summary": {{"operation": "append"}}}}]}}"#
    );
    std::fs::write(format!("{dir}/metadata/v1.metadata.json"), metadata).unwrap();
}

/// Folders `open` and `closed`, each with `a.xlsx`, `a.avro`, `a.csv`, the SQLite database `a.sqlite` and the Iceberg
/// table `table`; the path of the folder they are in.
fn files(test: &str) -> String {
    let dir = std::env::temp_dir().join(format!("pintail-function-files-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let dir = dir.to_str().unwrap().to_string();
    let mut connection = connection();
    for folder in ["open", "closed"] {
        let folder = format!("{dir}/{folder}");
        std::fs::create_dir_all(&folder).unwrap();
        for format in ["xlsx", "avro", "csv"] {
            let sql = format!("COPY (SELECT 42 AS i) TO '{folder}/a.{format}' (FORMAT {format})");
            connection.query(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        std::fs::copy(SQLITE, format!("{folder}/a.sqlite")).unwrap();
        let table = format!("{folder}/table");
        iceberg_table(
            &mut connection,
            &table,
            &format!("{table}/metadata/list.avro"),
            &format!("{table}/metadata/m.avro"),
            &format!("{table}/data/a.parquet"),
        );
    }
    dir
}

/// What reads the files of `folder`: the table expression, and the path it names.
fn readers(folder: &str) -> Vec<(String, String)> {
    let (xlsx, avro) = (format!("{folder}/a.xlsx"), format!("{folder}/a.avro"));
    let table = format!("{folder}/table");
    let metadata = format!("{table}/metadata/v1.metadata.json");
    let mut readers = vec![
        (format!("read_csv('{folder}/a.csv')"), format!("{folder}/a.csv")),
        (format!("read_xlsx('{xlsx}')"), xlsx.clone()),
        (format!("'{xlsx}'"), xlsx),
        (format!("read_avro('{avro}')"), avro.clone()),
        (format!("read_avro(['{avro}'])"), avro.clone()),
        (format!("read_avro([{{'filename': '{avro}'}}])"), avro.clone()),
        (format!("read_avro('{folder}/*.avro')"), format!("{folder}/*.avro")),
        (format!("'{avro}'"), avro.clone()),
        (format!("read_single_avro_file('{avro}')"), avro.clone()),
        (format!("read_single_avro_file({{'filename': '{avro}'}})"), avro.clone()),
        (format!("avro_metadata('{avro}')"), avro),
        (
            format!("sqlite_scan('{folder}/a.sqlite', 'kinds')"),
            format!("{folder}/a.sqlite"),
        ),
        (
            format!("sqlite_scan('{folder}/a.sqlite', 'kinds', all_varchar = true)"),
            format!("{folder}/a.sqlite"),
        ),
    ];
    for function in [
        "iceberg_scan",
        "iceberg_metadata",
        "iceberg_snapshots",
        "iceberg_history",
        "iceberg_refs",
        "iceberg_partition_specs",
        "iceberg_manifests",
        "iceberg_files",
    ] {
        readers.push((format!("{function}('{metadata}')"), metadata.clone()));
        readers.push((format!("{function}('{table}', version = '1')"), table.clone()));
        // without a version, the path is what is wrong first
        if folder.ends_with("closed") {
            readers.push((format!("{function}('{table}')"), table.clone()));
        }
    }
    readers
}

#[test]
fn without_external_access_no_function_reads_a_file() {
    let dir = files("none");
    let mut connection = connection();
    connection.query("SET enable_external_access = false").unwrap();
    for (reader, path) in readers(&format!("{dir}/closed")) {
        for sql in [
            format!("FROM {reader}"),
            format!("SELECT count(*) FROM (SELECT * FROM {reader})"),
            format!("DESCRIBE FROM {reader}"),
        ] {
            let error = error(&mut connection, &sql);
            assert!(error.starts_with(&refused(&path)), "{sql}: {error}");
        }
        let prepared = connection.prepare(&format!("FROM {reader}"));
        let error = prepared
            .err()
            .unwrap_or_else(|| panic!("{reader} was prepared"))
            .to_string();
        assert!(error.contains(CLOSED), "{reader}: {error}");
    }
    // a missing file gives the same error as one that is there
    for reader in ["read_xlsx", "read_avro", "avro_metadata", "iceberg_scan"] {
        let path = format!("{dir}/closed/missing.json");
        let error = error(&mut connection, &format!("FROM {reader}('{path}')"));
        assert!(error.starts_with(&refused(&path)), "{reader}: {error}");
    }
    connection.query("CREATE TABLE t (i DOUBLE)").unwrap();
    std::fs::write(format!("{dir}/closed/a.json"), "{\"i\": 42}\n").unwrap();
    for format in ["xlsx", "avro", "csv", "json"] {
        for file in ["a", "missing"] {
            let path = format!("{dir}/closed/{file}.{format}");
            for sql in [
                format!("FROM '{path}'"),
                format!("EXPLAIN FROM '{path}'"),
                format!("EXPLAIN ANALYZE FROM '{path}'"),
                format!("COPY t FROM '{path}'"),
                format!("COPY t FROM '{path}' (FORMAT {format})"),
                format!("INSERT INTO t FROM '{path}'"),
                format!("CREATE TABLE u AS FROM '{path}'"),
            ] {
                let error = error(&mut connection, &sql);
                assert!(error.starts_with(&refused(&path)), "{sql}: {error}");
            }
        }
    }
    assert_eq!(text(&mut connection, "SELECT count(*) FROM t"), "0");
    // a table of such a name is no file
    connection
        .query("CREATE TABLE \"t.csv\" AS SELECT 5 AS i; CREATE TABLE \"t.json\" AS SELECT 6 AS i")
        .unwrap();
    assert_eq!(text(&mut connection, "SELECT i FROM \"t.csv\""), "5");
    assert_eq!(text(&mut connection, "SELECT i FROM \"t.json\""), "6");
    assert_eq!(
        text(
            &mut connection,
            "WITH \"c.parquet\" AS (SELECT 7 AS i) SELECT i FROM \"c.parquet\""
        ),
        "7"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_allowed_directory_is_read_and_no_other() {
    let dir = files("directory");
    let (open, closed) = (format!("{dir}/open"), format!("{dir}/closed"));
    let mut connection = connection();
    connection
        .query(&format!(
            "SET allowed_directories = ['{open}']; SET enable_external_access = false"
        ))
        .unwrap();
    for (reader, _) in readers(&open) {
        connection
            .query(&format!("FROM {reader}"))
            .unwrap_or_else(|e| panic!("{reader}: {e}"));
    }
    assert_eq!(text(&mut connection, &format!("SELECT i FROM '{open}/a.avro'")), "42");
    assert_eq!(
        text(
            &mut connection,
            &format!("SELECT sum(id) FROM iceberg_scan('{open}/table', version = '1')")
        ),
        "3"
    );
    for (reader, path) in readers(&closed) {
        let error = error(&mut connection, &format!("FROM {reader}"));
        assert!(error.starts_with(&refused(&path)), "{reader}: {error}");
    }
    // out of it again, and one of a list
    for reader in [
        format!("read_xlsx('{open}/../closed/a.xlsx')"),
        format!("read_avro('{open}/../closed/a.avro')"),
        format!("read_avro(['{open}/a.avro', '{closed}/a.avro'])"),
    ] {
        let error = error(&mut connection, &format!("FROM {reader}"));
        assert!(error.contains(CLOSED), "{reader}: {error}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Paths are checked as they are written: a symbolic link in an allowed directory is followed out of it, by the readers
/// of extensions as by `read_csv`.
#[cfg(unix)]
#[test]
fn a_link_in_an_allowed_directory_is_followed_by_all_readers_alike() {
    let dir = files("link");
    let (open, closed) = (format!("{dir}/open"), format!("{dir}/closed"));
    for format in ["csv", "xlsx", "avro"] {
        std::os::unix::fs::symlink(format!("{closed}/a.{format}"), format!("{open}/link.{format}")).unwrap();
    }
    let mut connection = connection();
    connection
        .query(&format!(
            "SET allowed_directories = ['{open}']; SET enable_external_access = false"
        ))
        .unwrap();
    let read = ["csv", "xlsx", "avro"].map(|format| {
        connection
            .query(&format!("FROM '{open}/link.{format}'"))
            .map(|result| result.row_count())
            .map_err(|error| error.to_string())
    });
    assert_eq!(read, [Ok(1), Ok(1), Ok(1)]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_folder_of_an_iceberg_table_is_allowed_itself() {
    let dir = files("table");
    let table = format!("{dir}/open/table");
    let mut connection = connection();
    connection
        .query(&format!(
            "SET allowed_directories = ['{table}']; SET enable_external_access = false"
        ))
        .unwrap();
    let sql = format!("SELECT count(*) FROM iceberg_scan('{table}', version = '1')");
    assert_eq!(text(&mut connection, &sql), "3");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_allowed_path_is_one_file() {
    let dir = files("path");
    let open = format!("{dir}/open");
    let mut connection = connection();
    connection
        .query(&format!(
            "SET allowed_paths = ['{open}/a.xlsx', '{open}/a.avro']; SET enable_external_access = false"
        ))
        .unwrap();
    for reader in [
        format!("read_xlsx('{open}/a.xlsx')"),
        format!("'{open}/a.xlsx'"),
        format!("read_avro('{open}/a.avro')"),
        format!("'{open}/a.avro'"),
        format!("read_single_avro_file('{open}/a.avro')"),
        format!("avro_metadata('{open}/a.avro')"),
    ] {
        connection
            .query(&format!("FROM {reader}"))
            .unwrap_or_else(|e| panic!("{reader}: {e}"));
    }
    // writing them too, through whatever the writer puts beside them meanwhile
    for format in ["xlsx", "avro"] {
        connection
            .query(&format!(
                "COPY (SELECT 7 AS i) TO '{open}/a.{format}' (FORMAT {format})"
            ))
            .unwrap_or_else(|e| panic!("{format}: {e}"));
    }
    assert_eq!(text(&mut connection, &format!("SELECT i FROM '{open}/a.avro'")), "7");
    for (reader, path) in readers(&format!("{dir}/closed")) {
        let error = error(&mut connection, &format!("FROM {reader}"));
        assert!(error.starts_with(&refused(&path)), "{reader}: {error}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A pattern in `allowed_paths` lets a statement that names it as it is there read the files it finds, and nothing else.
#[test]
fn an_allowed_pattern_reads_what_it_finds_by_its_own_name_only() {
    let dir = files("pattern");
    let mut writer = connection();
    let formats = [
        ("csv", "read_csv"),
        ("parquet", "read_parquet"),
        ("json", "read_json"),
        ("avro", "read_avro"),
    ];
    let write = |writer: &mut Connection, format: &str, file: &str, value: i32| {
        let folder = format!("{dir}/patterns/{format}");
        std::fs::create_dir_all(&folder).unwrap();
        let sql = format!("COPY (SELECT {value} AS i) TO '{folder}/{file}.{format}' (FORMAT {format})");
        writer.query(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    };
    for (format, _) in formats {
        write(&mut writer, format, "a", 1);
        write(&mut writer, format, "b", 2);
    }
    let mut connection = connection();
    for (format, function) in formats {
        let pattern = format!("{dir}/patterns/{format}/*.{format}");
        connection
            .query(&format!("CREATE VIEW {format}_files AS FROM {function}('{pattern}')"))
            .unwrap();
    }
    let patterns = formats.map(|(format, _)| format!("'{dir}/patterns/{format}/*.{format}'"));
    connection
        .query(&format!(
            "SET allowed_paths = [{}]; SET enable_external_access = false",
            patterns.join(", ")
        ))
        .unwrap();
    for (format, function) in formats {
        let folder = format!("{dir}/patterns/{format}");
        let (pattern, file) = (format!("{folder}/*.{format}"), format!("{folder}/a.{format}"));
        let closed = |connection: &mut Connection, sql: &str| {
            let error = error(connection, sql);
            assert!(error.starts_with(&refused(&file)), "{sql}: {error}");
        };
        closed(&mut connection, &format!("FROM '{file}'"));
        let reads = [
            format!("SELECT sum(i)::INTEGER FROM {function}('{pattern}')"),
            format!("SELECT sum(i)::INTEGER FROM {function}(['{pattern}'])"),
            format!("SELECT sum(i)::INTEGER FROM {format}_files"),
            format!("SELECT sum(i)::INTEGER FROM '{pattern}'"),
        ];
        let prepared = reads
            .each_ref()
            .map(|sql| connection.prepare(sql).unwrap_or_else(|error| panic!("{sql}: {error}")));
        for (file, sum) in [("b", "3"), ("c", "6")] {
            // the files are found again by each run
            if file == "c" {
                write(&mut writer, format, "c", 3);
            }
            for (sql, prepared) in reads.iter().zip(&prepared) {
                assert_eq!(text(&mut connection, sql), sum, "{sql}");
                let run = connection
                    .execute(prepared, &[])
                    .unwrap_or_else(|e| panic!("{sql}: {e}"));
                assert_eq!(run.value(0, 0).try_to_string().unwrap(), sum, "{sql}");
            }
        }
        // one of the files by its own name: after the pattern, and beside it
        for sql in [
            format!("FROM '{file}'"),
            format!("FROM {function}('{file}')"),
            format!("FROM {function}(['{pattern}', '{file}'])"),
            format!("FROM {function}(['{file}', '{pattern}'])"),
            format!("FROM {function}('{pattern}') UNION ALL FROM {function}('{file}')"),
            format!("FROM {function}('{file}') UNION ALL FROM {function}('{pattern}')"),
            format!("FROM '{pattern}' UNION ALL FROM '{file}'"),
        ] {
            closed(&mut connection, &sql);
        }
        // another pattern that finds the same
        for other in [
            format!("{folder}/a*.{format}"),
            format!("{folder}/**/*.{format}"),
            folder.clone(),
        ] {
            let sql = format!("FROM {function}('{other}')");
            let error = error(&mut connection, &sql);
            assert!(error.starts_with(&refused(&other)), "{sql}: {error}");
        }
    }
    // the files found are read only by a reader; their names are no names to use
    let csv = format!("{dir}/patterns/csv");
    assert_eq!(
        text(&mut connection, &format!("SELECT count(*) FROM glob('{csv}/*.csv')")),
        "3"
    );
    for sql in [
        format!("SELECT count(*) FROM glob('{csv}/*.csv') g, read_text(g.file)"),
        format!("SELECT count(*) FROM read_csv('{csv}/*.csv'), read_text('{csv}/a.csv')"),
        format!("COPY (SELECT 1 AS i FROM '{csv}/*.csv') TO '{csv}/a.csv'"),
    ] {
        error(&mut connection, &sql);
    }
    assert_eq!(std::fs::read_to_string(format!("{csv}/a.csv")).unwrap(), "i\n1\n");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A folder in `allowed_paths` stands for the files of the reader's format below it, as a pattern does.
#[test]
fn an_allowed_folder_reads_what_is_below_it_by_its_own_name_only() {
    let dir = files("folder");
    let data = format!("{dir}/open/table/data");
    let mut connection = connection();
    connection
        .query(&format!(
            "SET allowed_paths = ['{data}']; SET enable_external_access = false"
        ))
        .unwrap();
    let sql = format!("SELECT count(*) FROM read_parquet('{data}')");
    assert_eq!(text(&mut connection, &sql), "3");
    let file = format!("{data}/a.parquet");
    let error = error(&mut connection, &format!("FROM read_parquet('{file}')"));
    assert!(error.starts_with(&refused(&file)), "{error}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// An Iceberg table whose manifest names a data file that an allowed pattern would find does not read it by that.
#[test]
fn an_allowed_pattern_does_not_open_the_data_files_of_a_table() {
    let dir = files("pattern-named");
    let (table, closed) = (format!("{dir}/open/named"), format!("{dir}/closed"));
    let data = format!("{closed}/data.parquet");
    iceberg_table(
        &mut connection(),
        &table,
        &format!("{table}/metadata/list.avro"),
        &format!("{table}/metadata/m.avro"),
        &data,
    );
    let mut connection = connection();
    connection
        .query(&format!(
            "SET allowed_directories = ['{table}']; SET allowed_paths = ['{closed}/*.parquet']; \
             SET enable_external_access = false"
        ))
        .unwrap();
    let pattern = format!("SELECT count(*) FROM read_parquet('{closed}/*.parquet')");
    let scan = format!("SELECT count(*) FROM iceberg_scan('{table}', version = '1')");
    for sql in [
        scan.clone(),
        format!("SELECT ({pattern}), ({scan})"),
        format!("SELECT ({scan}), ({pattern})"),
    ] {
        assert_eq!(text(&mut connection, &pattern), "3");
        let error = error(&mut connection, &sql);
        assert!(error.contains(&refused(&data)), "{sql}: {error}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The threads of a scan open the files, and row groups late in it, as the statement may.
#[test]
fn threads_read_the_files_of_an_allowed_pattern() {
    let dir = files("pattern-threads");
    let folder = format!("{dir}/many");
    std::fs::create_dir_all(&folder).unwrap();
    let mut writer = connection();
    for (format, options) in [
        ("parquet", ", ROW_GROUP_SIZE 10000"),
        ("csv", ""),
        ("json", ""),
        ("avro", ""),
    ] {
        for file in 0..8 {
            let sql = format!(
                "COPY (SELECT range + {file} * 50000 AS i, hash(range)::VARCHAR AS s FROM range(50000)) \
                 TO '{folder}/{file}.{format}' (FORMAT {format}{options})"
            );
            writer.query(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }
    let mut connection = connection();
    connection
        .query(&format!(
            "SET allowed_paths = ['{folder}/*.parquet', '{folder}/*.csv', '{folder}/*.json', '{folder}/*.avro']; \
             SET enable_external_access = false; SET threads = 8"
        ))
        .unwrap();
    for (format, function) in [
        ("parquet", "read_parquet"),
        ("csv", "read_csv"),
        ("json", "read_json"),
        ("avro", "read_avro"),
    ] {
        for _ in 0..2 {
            let sql = format!(
                "SELECT count(DISTINCT s) || ' ' || sum(i)::BIGINT FROM {function}('{folder}/*.{format}') WHERE i >= 7"
            );
            assert_eq!(text(&mut connection, &sql), "50000 79999799979", "{sql}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `file_search_path` does not take an allowed pattern, or the name of an allowed file, to another folder.
#[test]
fn a_search_path_does_not_lead_out_of_what_is_allowed() {
    let dir = files("search");
    let mut connection = connection();
    connection
        .query(&format!(
            "SET allowed_paths = ['*.csv', 'a.csv']; SET file_search_path = '{dir}/closed'; \
             SET enable_external_access = false"
        ))
        .unwrap();
    for path in ["*.csv", "a.csv"] {
        let error = error(&mut connection, &format!("FROM read_csv('{path}')"));
        assert!(error.contains(CLOSED), "{path}: {error}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn views_and_macros_read_no_more_than_their_queries() {
    let dir = files("views");
    let (open, closed) = (format!("{dir}/open"), format!("{dir}/closed"));
    let mut connection = connection();
    for (i, (reader, _)) in readers(&open).iter().chain(&readers(&closed)).enumerate() {
        // (the readers of an Iceberg table without a version do not bind)
        let _ = connection.query(&format!("CREATE VIEW v{i} AS FROM {reader}"));
    }
    connection
        .query(&format!(
            "CREATE MACRO xlsx(p) AS TABLE FROM read_xlsx(p); CREATE MACRO avro(p) AS TABLE FROM read_avro(p); \
             CREATE MACRO closed() AS TABLE FROM '{closed}/a.avro'; \
             SET allowed_directories = ['{open}']; SET enable_external_access = false"
        ))
        .unwrap();
    let views = connection
        .query("SELECT view_name, sql FROM pintaildb_views() WHERE NOT internal")
        .unwrap();
    assert!(views.row_count() > 40, "{}", views.row_count());
    for row in 0..views.row_count() {
        let name = views.value(0, row).try_to_string().unwrap();
        let sql = views.value(1, row).try_to_string().unwrap();
        let read = connection.query(&format!("FROM {name}"));
        match read {
            Ok(_) => assert!(!sql.contains(&closed), "{sql}"),
            Err(error) => assert!(
                sql.contains(&closed) && error.to_string().contains(CLOSED),
                "{sql}: {error}"
            ),
        }
    }
    for (function, file) in [("xlsx", "a.xlsx"), ("avro", "a.avro")] {
        connection.query(&format!("FROM {function}('{open}/{file}')")).unwrap();
        let error = error(&mut connection, &format!("FROM {function}('{closed}/{file}')"));
        assert!(error.starts_with(&refused(&format!("{closed}/{file}"))), "{error}");
    }
    assert!(error(&mut connection, "FROM closed()").contains(CLOSED));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The metadata of an Iceberg table can name files anywhere. Each step is taken only to files that may be read.
#[test]
fn files_that_iceberg_metadata_names_are_checked() {
    let dir = files("named");
    let (open, closed) = (format!("{dir}/open"), format!("{dir}/closed"));
    let mut writer = connection();
    let mut tables = Vec::new();
    for (name, at) in [("list", 0), ("manifest", 1), ("data", 2)] {
        let table = format!("{open}/{name}");
        let mut paths = [
            format!("{table}/metadata/list.avro"),
            format!("{table}/metadata/m.avro"),
            format!("{table}/data/a.parquet"),
        ];
        paths[at] = format!("{closed}/{name}-of-the-table");
        iceberg_table(&mut writer, &table, &paths[0], &paths[1], &paths[2]);
        tables.push((table, paths[at].clone()));
    }
    // a server that is not to be asked: the error would be another one
    let table = format!("{open}/remote");
    let local = format!("{table}/metadata/list.avro");
    iceberg_table(
        &mut writer,
        &table,
        &local,
        &format!("{table}/metadata/m.avro"),
        &format!("{table}/data/a.parquet"),
    );
    let metadata = format!("{table}/metadata/v1.metadata.json");
    for remote in ["http://127.0.0.1:1/list.avro", "s3://bucket/list.avro"] {
        let table = format!("{open}/remote-{}", &remote[..2]);
        std::fs::create_dir_all(format!("{table}/metadata")).unwrap();
        let named = std::fs::read_to_string(&metadata).unwrap().replace(&local, remote);
        std::fs::write(format!("{table}/metadata/v1.metadata.json"), named).unwrap();
        tables.push((table, remote.to_string()));
    }
    let scan = |table: &str| format!("SELECT count(*) FROM iceberg_scan('{table}', version = '1')");
    for (table, _) in &tables[..3] {
        assert_eq!(text(&mut writer, &scan(table)), "3");
    }
    let mut connection = connection();
    connection
        .query(&format!(
            "SET allowed_directories = ['{open}']; SET enable_external_access = false"
        ))
        .unwrap();
    for (table, path) in &tables {
        let error = error(&mut connection, &scan(table));
        assert!(error.contains(&refused(path)), "{table}: {error}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// What was read, and may be cached, before the setting was turned off is not read after it.
#[test]
fn turning_external_access_off_closes_files_read_before() {
    let dir = files("before");
    let database = Database::open(format!("{dir}/main.db"), false).unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "ATTACH '{dir}/other.db' AS other; CREATE TABLE other.t AS SELECT 1 AS i"
        ))
        .unwrap();
    let readers = readers(&format!("{dir}/closed"));
    let mut prepared = Vec::new();
    for (reader, _) in &readers {
        let sql = format!("FROM {reader}");
        if connection.query(&sql).is_ok() {
            prepared.push((sql.clone(), connection.prepare(&sql).unwrap()));
        }
    }
    assert!(prepared.len() > 20, "{}", prepared.len());
    connection.query("SET enable_external_access = false").unwrap();
    for (reader, path) in &readers {
        let error = error(&mut connection, &format!("FROM {reader}"));
        assert!(error.starts_with(&refused(path)), "{reader}: {error}");
    }
    for (sql, prepared) in &prepared {
        // rows that the bind kept are the statement's own; a file is not opened again
        if let Err(error) = connection.execute(prepared, &[]) {
            assert!(error.to_string().contains(CLOSED), "{sql}: {error}");
        }
    }
    // the databases that were open go on, with their logs, and what does not fit in memory still goes to disk
    connection
        .query(
            "INSERT INTO other.t VALUES (2); CHECKPOINT other; INSERT INTO other.t VALUES (3); \
             CREATE TABLE t AS SELECT 1 AS i; SET memory_limit = '60MB'; SET threads = 2",
        )
        .unwrap();
    assert_eq!(text(&mut connection, "SELECT sum(i) FROM other.t"), "6");
    let sorted = "SELECT count(*) FROM (SELECT range AS i, hash(range)::VARCHAR AS s FROM range(3000000) ORDER BY s \
                  LIMIT 2900000)";
    assert_eq!(text(&mut connection, sorted), "2900000");
    drop((prepared, connection, database));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The table functions that take a text and read no file of its name.
const READ_NO_FILE: &[&str] = &[
    "repeat",
    "repeat_row",
    "sql_auto_complete",
    "sql_tokenize",
    "test_vector_types",
    "unnest",
    // (looks for a secret whose scope the path is in, and not for the file)
    "which_secret",
];

/// Each table function there is, of PintailDB itself or registered, is called with files it may not read. One that is new
/// and answers fails this test: either it reads the file, or it belongs in [`READ_NO_FILE`].
#[test]
fn no_table_function_answers_about_a_closed_file() {
    let dir = files("all");
    let closed = format!("{dir}/closed");
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let mut paths = vec![
        format!("{closed}/table/metadata/v1.metadata.json"),
        format!("{closed}/a.db"),
    ];
    paths.extend(["xlsx", "avro", "csv", "parquet", "json", "txt"].map(|format| format!("{closed}/a.{format}")));
    std::fs::copy(format!("{closed}/table/data/a.parquet"), format!("{closed}/a.parquet")).unwrap();
    std::fs::write(format!("{closed}/a.json"), "{\"i\": 42}\n").unwrap();
    std::fs::write(format!("{closed}/a.txt"), "42\n").unwrap();
    connection
        .query(&format!(
            "ATTACH '{closed}/a.db' AS a; CREATE TABLE a.t AS SELECT 42 AS i; DETACH a"
        ))
        .unwrap();
    let listed = connection
        .query("SELECT DISTINCT function_name FROM pintaildb_functions() WHERE function_type = 'table' ORDER BY ALL")
        .unwrap();
    let mut names: Vec<String> = (0..listed.row_count())
        .map(|row| listed.value(0, row).try_to_string().unwrap())
        .collect();
    let registered = ClientContext::new(DatabaseInstance::new())
        .user_functions()
        .table_names();
    assert!(registered.contains(&"read_avro".to_string()), "{registered:?}");
    names.extend(registered);
    let mut calls = Vec::new();
    let mut arguments: Vec<String> = paths.iter().map(|path| format!("'{path}'")).collect();
    arguments.push(format!("'{closed}/a.sqlite', 'kinds'"));
    for name in &names {
        for arguments in &arguments {
            let sql = format!("FROM \"{name}\"({arguments})");
            let mut fresh = database.connect().unwrap();
            if fresh.query(&sql).is_ok() {
                calls.push((name, sql));
            }
        }
    }
    for name in [
        "read_csv",
        "read_parquet",
        "read_xlsx",
        "read_avro",
        "iceberg_scan",
        "sqlite_scan",
        "glob",
    ] {
        assert!(calls.iter().any(|(called, _)| *called == name), "{name} read nothing");
    }
    let mut connection = database.connect().unwrap();
    connection.query("SET enable_external_access = false").unwrap();
    let mut answered = std::collections::BTreeSet::new();
    for (name, sql) in &calls {
        match connection.query(sql) {
            Ok(_) => {
                answered.insert(name.as_str());
            }
            Err(error) => assert!(error.to_string().contains(CLOSED), "{sql}: {error}"),
        }
    }
    answered.retain(|name| !READ_NO_FILE.contains(name));
    assert!(answered.is_empty(), "{answered:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
