//! Scans of a few columns of a wide Parquet file, whose chunks hold only the columns something reads: with and without
//! filters, counts that read no column, `min`/`max` of every kind of number, and the virtual and hive columns after the
//! file's own. Each query is checked against the same rows in a table.

use pintaildb::{Connection, Database};

/// A directory of files removed when it is dropped.
struct Dir(std::path::PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn rows(conn: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut rows: Vec<Vec<String>> = (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.try_value(column, row).unwrap().try_to_string().unwrap())
                .collect()
        })
        .collect();
    rows.sort();
    rows
}

/// The table `t` and a file of it at `dir/wide.parquet`, of 20 columns of several types, with NULLs, NaN and -0.0.
fn wide(conn: &mut Connection, dir: &Dir) -> String {
    conn.query(
        "CREATE TABLE t AS SELECT i AS c0, (i % 7)::TINYINT AS c1, (i % 300)::SMALLINT AS c2, \
         CASE WHEN i % 11 = 0 THEN NULL ELSE (i % 1000)::INTEGER END AS c3, (i * 3)::BIGINT AS c4, \
         (i % 5)::UTINYINT AS c5, (i % 60000)::USMALLINT AS c6, i::UINTEGER AS c7, i::UBIGINT AS c8, \
         CASE WHEN i % 13 = 0 THEN 'nan'::DOUBLE WHEN i % 17 = 0 THEN -0.0 ELSE i / 7.0 END AS c9, \
         (i / 3.0)::FLOAT AS c10, i % 2 = 0 AS c11, DATE '2020-01-01' + (i % 400)::INTEGER AS c12, \
         'name ' || (i % 50) AS c13, (i % 9)::INTEGER AS c14, (i % 4)::SMALLINT AS c15, (i / 3)::DECIMAL(38, 2) AS c16, \
         (i % 100)::DECIMAL(9, 2) AS c17, TIME '00:00:00' + INTERVAL (i % 3600) SECOND AS c18, \
         (i % 3)::INTEGER AS c19 FROM range(20000) r(i)",
    )
    .unwrap();
    let path = dir.0.join("wide.parquet").display().to_string();
    conn.query(&format!("COPY t TO '{path}' (ROW_GROUP_SIZE 3000)"))
        .unwrap();
    path
}

#[test]
fn scans_of_a_few_columns_give_what_a_table_does() {
    let db = Database::open_in_memory().unwrap();
    let mut conn = db.connect().unwrap();
    let dir = Dir(std::env::temp_dir().join(format!("pintaildb_wide_scans_{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    std::fs::create_dir_all(&dir.0).unwrap();
    let path = wide(&mut conn, &dir);
    let file = format!("'{path}'");
    let queries = [
        "SELECT count(*) FROM {}",
        "SELECT count(*) FROM {} WHERE c2 <> 0",
        "SELECT count(*) FROM {} WHERE c3 > 500 AND c14 = 2",
        "SELECT count(*), sum(c4) FROM {} WHERE c13 = 'name 7'",
        "SELECT sum(c2), sum(c5), sum(c6) FROM {}",
        "SELECT min(c1), max(c1), min(c2), max(c2), min(c3), max(c3), min(c4), max(c4) FROM {}",
        "SELECT min(c5), max(c5), min(c6), max(c6), min(c7), max(c7), min(c8), max(c8) FROM {}",
        "SELECT min(c9), max(c9), min(c10), max(c10), min(c11), max(c11), min(c12), max(c12) FROM {}",
        "SELECT min(c16), max(c16), min(c17), max(c17), min(c18), max(c18) FROM {}",
        "SELECT min(c3), max(c9) FROM {} WHERE c19 = 1",
        "SELECT min(c3), max(c3) FROM {} WHERE c3 IS NULL",
        "SELECT c19, count(*), min(c12), max(c4) FROM {} GROUP BY c19",
        "SELECT c15, sum(c2) FROM {} WHERE c1 < 3 GROUP BY c15",
        "SELECT c13, c19 FROM {} WHERE c0 BETWEEN 100 AND 130",
        "SELECT c0 + c14 FROM {} WHERE c13 LIKE '%9' AND c0 < 500",
    ];
    for query in queries {
        let from_file = rows(&mut conn, &query.replace("{}", &file));
        let from_table = rows(&mut conn, &query.replace("{}", "t"));
        assert_eq!(from_file, from_table, "{query}");
    }
    // the virtual columns, which come after the file's own in a chunk
    assert_eq!(
        rows(
            &mut conn,
            &format!(
                "SELECT file_row_number, c2 FROM read_parquet({file}, file_row_number = true) \
                 WHERE c0 IN (5, 6000, 19999)"
            )
        ),
        [["19999", "199"], ["5", "5"], ["6000", "0"]]
    );
    assert_eq!(
        rows(
            &mut conn,
            &format!(
                "SELECT count(*), min(c4) FROM read_parquet({file}, filename = true) WHERE filename LIKE \
                 '%wide.parquet' AND c1 = 3"
            )
        ),
        rows(&mut conn, "SELECT count(*), min(c4) FROM t WHERE c1 = 3")
    );
}

#[test]
fn a_hive_partition_that_is_a_column_of_the_files_reads_as_its_path() {
    let db = Database::open_in_memory().unwrap();
    let mut conn = db.connect().unwrap();
    let dir = Dir(std::env::temp_dir().join(format!("pintaildb_wide_hive_{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    for part in [1, 2] {
        let sub = dir.0.join(format!("c19={part}"));
        std::fs::create_dir_all(&sub).unwrap();
        // the files hold c19 as well, with values other than their path's
        conn.query(&format!(
            "COPY (SELECT i AS c0, (i % 7)::INTEGER AS c1, 9 AS c19, i * 2 AS c2 FROM range({part} * 1000) r(i)) TO \
             '{}'",
            sub.join("data.parquet").display()
        ))
        .unwrap();
    }
    let scan = format!(
        "read_parquet('{}/*/*.parquet', hive_partitioning = true)",
        dir.0.display()
    );
    assert_eq!(
        rows(
            &mut conn,
            &format!("SELECT c19, count(*), sum(c2) FROM {scan} GROUP BY c19")
        ),
        [["1", "1000", "999000"], ["2", "2000", "3998000"]]
    );
    assert_eq!(
        rows(
            &mut conn,
            &format!("SELECT count(*), max(c0) FROM {scan} WHERE c19 = 2 AND c1 = 0")
        ),
        [["286", "1995"]]
    );
}

#[test]
fn a_few_of_thousands_of_columns_are_read_by_name() {
    const COLUMNS: usize = 3000;
    let db = Database::open_in_memory().unwrap();
    let mut conn = db.connect().unwrap();
    let dir = Dir(std::env::temp_dir().join(format!("pintaildb_thousands_of_columns_{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    std::fs::create_dir_all(&dir.0).unwrap();
    // column k of row i is i + k; the second file has the columns in the opposite order, and one more
    let list = |columns: &mut dyn Iterator<Item = usize>| {
        columns
            .map(|k| format!("i + {k} AS c{k}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let first = list(&mut (0..COLUMNS));
    let second = list(&mut (0..=COLUMNS).rev());
    for (name, columns, range) in [("a", first, "0, 100"), ("b", second, "100, 200")] {
        conn.query(&format!(
            "COPY (SELECT {columns} FROM range({range}) r(i)) TO '{}' (ROW_GROUP_SIZE 50)",
            dir.0.join(format!("{name}.parquet")).display()
        ))
        .unwrap();
    }
    let scan = format!("read_parquet('{}/*.parquet')", dir.0.display());
    let by_name = format!("read_parquet('{}/*.parquet', union_by_name = true)", dir.0.display());
    for (scan, columns) in [(&scan, COLUMNS), (&by_name, COLUMNS + 1)] {
        assert_eq!(
            rows(
                &mut conn,
                &format!("SELECT count(*) FROM (DESCRIBE SELECT * FROM {scan})")
            ),
            [[columns.to_string()]]
        );
        assert_eq!(
            rows(
                &mut conn,
                &format!("SELECT count(*), sum(c0), min(c1500), max(c2999) FROM {scan}")
            ),
            [["200", "19900", "1500", "3198"]]
        );
        assert_eq!(
            rows(&mut conn, &format!("SELECT c7, c2998 FROM {scan} WHERE c1234 = 1384")),
            [["157", "3148"]]
        );
    }
    // the column that only the second file has
    assert_eq!(
        rows(
            &mut conn,
            &format!("SELECT count(*), count(c3000), min(c3000) FROM {by_name}")
        ),
        [["200", "100", "3100"]]
    );
}
