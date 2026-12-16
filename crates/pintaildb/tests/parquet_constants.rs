//! Scans of hive-partitioned Parquet files: results that keep the constant columns of the paths as they are, and scans
//! that read no column of the files.

use pintaildb::{Connection, Database};

/// A directory of files of `rows` rows in two partitions, removed when it is dropped.
struct Files(std::path::PathBuf);

impl Files {
    fn write(conn: &mut Connection, name: &str, rows: usize) -> Self {
        let path = std::env::temp_dir().join(format!("pintaildb_constants_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        conn.query(&format!(
            "COPY (SELECT i, 'value ' || i AS s, 'a partition with a long name ' || (i % 2) AS part FROM range({rows}) \
             t(i)) TO '{}' (FORMAT parquet, PARTITION_BY (part), ROW_GROUP_SIZE 3000)",
            path.display()
        ))
        .unwrap();
        Self(path)
    }

    fn scan(&self) -> String {
        format!("read_parquet('{}/**/*.parquet')", self.0.display())
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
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
fn a_result_has_the_values_of_its_constant_columns() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    let files = Files::write(&mut conn, "result", 20_000);
    for threads in [1, 4] {
        conn.query(&format!("SET threads = {threads}")).unwrap();
        let sql = format!("SELECT i, s, part, filename, NULL AS n, 7 AS c FROM {}", files.scan());
        let result = conn.query(&sql).unwrap();
        assert_eq!(result.row_count(), 20_000);
        let mut seen = vec![false; 20_000];
        let mut row = 0;
        // by value, and by the chunks, whose vectors a reader takes to be flat
        for chunk in result.collection.chunks() {
            let chunk = chunk.unwrap();
            for column in chunk.columns() {
                assert_eq!(column.vector_type(), pintaildb_common::vector::VectorType::Flat);
            }
            for at in 0..chunk.len() {
                for column in 0..result.column_count() {
                    assert_eq!(chunk.get_value(column, at), result.try_value(column, row).unwrap());
                }
                let i = chunk.get_value(0, at).as_i128().unwrap();
                let part = format!("a partition with a long name {}", i % 2);
                assert_eq!(chunk.get_value(1, at).try_to_string().unwrap(), format!("value {i}"));
                assert_eq!(chunk.get_value(2, at).try_to_string().unwrap(), part);
                let file = chunk.get_value(3, at).try_to_string().unwrap();
                assert!(
                    file.contains(&format!("name%20{}", i % 2)) || file.contains(&part),
                    "{file}"
                );
                assert!(chunk.get_value(4, at).is_null());
                assert_eq!(chunk.get_value(5, at).as_i128(), Some(7));
                assert!(!std::mem::replace(&mut seen[i as usize], true));
                row += 1;
            }
        }
        assert_eq!(row, 20_000);
    }
}

#[test]
fn scans_that_read_no_column_of_the_files() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    let files = Files::write(&mut conn, "count", 20_001);
    let scan = files.scan();
    let name = |part: usize| format!("a partition with a long name {part}");
    for threads in [1, 4] {
        for prefetch in ["", "SET disable_parquet_prefetching = true"] {
            conn.query(&format!("SET threads = {threads}; {prefetch}")).unwrap();
            let mut one = |sql: String| rows(&mut conn, &sql).remove(0).remove(0);
            assert_eq!(one(format!("SELECT count(*) FROM {scan}")), "20001");
            assert_eq!(one(format!("SELECT count(part) FROM {scan}")), "20001");
            assert_eq!(
                one(format!("SELECT count(*) FROM (SELECT 1 FROM {scan} LIMIT 12345)")),
                "12345"
            );
            assert_eq!(
                one(format!("SELECT count(*) FROM {scan} WHERE part LIKE '%1'")),
                "10000"
            );
            assert_eq!(one(format!("SELECT count(*) FROM {scan} WHERE i < 5000")), "5000");
            assert_eq!(one(format!("SELECT max(file_row_number) FROM {scan}")), "10000");
            assert_eq!(
                one(format!("SELECT count(DISTINCT file_row_number) FROM {scan}")),
                "10001"
            );
            assert_eq!(
                one(format!("SELECT count(*) FROM {scan} WHERE file_row_number >= 9000")),
                "2001"
            );
            assert_eq!(
                rows(
                    &mut conn,
                    &format!("SELECT part, count(*) FROM {scan} GROUP BY part ORDER BY part")
                ),
                [[name(0), "10001".to_string()], [name(1), "10000".to_string()]]
            );
            let groups = format!("SELECT file_row_group_number, count(*) FROM {scan} GROUP BY ALL ORDER BY ALL");
            let counted: usize = rows(&mut conn, &groups)
                .iter()
                .map(|row| row[1].parse::<usize>().unwrap())
                .sum();
            assert_eq!(counted, 20_001);
            assert!(rows(&mut conn, &groups).len() > 1);
        }
    }
}

#[test]
fn row_numbers_follow_the_row_groups_read() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    let path = std::env::temp_dir().join(format!("pintaildb_row_numbers_{}.parquet", std::process::id()));
    conn.query(&format!(
        "COPY (SELECT i, i % 7 AS g FROM range(20000) t(i)) TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 3000)",
        path.display()
    ))
    .unwrap();
    let scan = format!("read_parquet('{}')", path.display());
    for threads in [1, 4] {
        for prefetch in ["", "SET disable_parquet_prefetching = true"] {
            conn.query(&format!("SET threads = {threads}; {prefetch}")).unwrap();
            let mut one = |sql: String| rows(&mut conn, &sql).remove(0).remove(0);
            // the rows of a file are numbered as they are in it, whichever row groups the filter leaves
            assert_eq!(
                one(format!("SELECT count(*) FROM {scan} WHERE file_row_number <> i")),
                "0"
            );
            assert_eq!(
                one(format!(
                    "SELECT count(*), min(file_row_number) FROM {scan} WHERE i >= 6500 AND file_row_number = i"
                )),
                "13500"
            );
            // and the queries that don't read them get the same rows
            assert_eq!(one(format!("SELECT sum(i) FROM {scan} WHERE i >= 6500")), "178868250");
            assert_eq!(
                one(format!(
                    "SELECT count(*) FROM {scan} WHERE i >= 6500 GROUP BY g ORDER BY 1 LIMIT 1"
                )),
                "1928"
            );
        }
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn functions_of_constant_columns_run_once_per_chunk() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    let files = Files::write(&mut conn, "functions", 20_001);
    let scan = format!(
        "read_parquet('{}/**/*.parquet', filename = true, hive_partitioning = false)",
        files.0.display()
    );
    for threads in [1, 4] {
        conn.query(&format!("SET threads = {threads}")).unwrap();
        // the name of each file, for all its rows
        let sql = format!(
            "SELECT parse_filename(filename) = parse_filename(filename, false, 'system'), \
             parse_dirname(filename) = parse_dirname(filename), count(*) FROM {scan} GROUP BY ALL ORDER BY ALL"
        );
        assert_eq!(rows(&mut conn, &sql), [["true", "true", "20001"]]);
        let sql = format!("SELECT parse_filename(filename, true), count(*) FROM {scan} GROUP BY 1 ORDER BY 1");
        assert_eq!(
            rows(&mut conn, &format!("SELECT count(DISTINCT filename) FROM {scan}")),
            [["2"]]
        );
        let names = rows(&mut conn, &sql);
        // both partitions' files have the same name
        assert_eq!(names.len(), 1);
        assert!(
            names
                .iter()
                .all(|row| !row[0].contains('/') && !row[0].ends_with(".parquet"))
        );
        assert_eq!(
            names.iter().map(|row| row[1].parse::<usize>().unwrap()).sum::<usize>(),
            20_001
        );
        // the result of a function of constants is a constant
        let sql = format!("SELECT DISTINCT vector_type(parse_filename(filename)) FROM {scan}");
        assert_eq!(rows(&mut conn, &sql), [["CONSTANT_VECTOR"]]);
        // a function of a constant and a column still runs on every row
        let sql = format!("SELECT count(DISTINCT concat(parse_filename(filename), i)) FROM {scan}");
        assert_eq!(rows(&mut conn, &sql), [["20001"]]);
        // a volatile function of a constant does too
        let sql = format!("SELECT count(DISTINCT gen_random_uuid()::VARCHAR || filename) > 20000 FROM {scan}");
        assert_eq!(rows(&mut conn, &sql), [["true"]]);
    }
}

#[test]
fn a_group_by_of_constant_keys_takes_each_chunk_whole() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    let files = Files::write(&mut conn, "group_by", 20_001);
    let scan = format!(
        "read_parquet('{}/**/*.parquet', filename = true, hive_partitioning = false)",
        files.0.display()
    );
    // the rows of a file are those of one `i % 2`: 0, 2, .., 20000 in one, 1, 3, .., 19999 in the other
    let expected = [
        ["10000", "100000000", "1", "19999", "10000.0", "10000", "10000"],
        ["10001", "100010000", "0", "20000", "10000.0", "10001", "10001"],
    ];
    for threads in [1, 4] {
        conn.query(&format!("SET threads = {threads}")).unwrap();
        for key in ["filename", "parse_filename(parse_dirpath(filename))"] {
            let sql = format!(
                "SELECT count(*), sum(i), min(i), max(i), avg(i), count(DISTINCT s), count(s) FILTER (WHERE i >= 0) \
                 FROM {scan} GROUP BY {key} ORDER BY 1"
            );
            assert_eq!(rows(&mut conn, &sql), expected, "{key}, {threads} threads");
        }
        // a constant key beside a column: the rows still go to the groups of their column
        let sql = format!("SELECT count(*), sum(c) FROM (SELECT count(*) AS c FROM {scan} GROUP BY filename, i % 3)");
        assert_eq!(rows(&mut conn, &sql), [["6", "20001"]]);
        // a NULL key is a group as any other
        let sql = "SELECT k, count(*), sum(i) FROM (SELECT CAST(NULL AS INTEGER) AS k, i FROM range(5000) t(i)) \
                   GROUP BY k";
        assert_eq!(rows(&mut conn, sql), [["NULL", "5000", "12497500"]]);
    }
}
