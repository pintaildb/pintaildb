//! Several Parquet files that store a column as different types of numbers. The first file sets the types, so a fraction
//! in a later file is rounded to the whole numbers of the first; `union_by_name` takes a type that holds the values of
//! every file. Either way, filters and aggregates see the values that the scan gives.

use pintaildb::{Connection, Database};

/// A directory of files removed when it is dropped.
struct Dir(std::path::PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = Dir(std::env::temp_dir().join(format!("pintaildb_files_differ_{name}_{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        std::fs::create_dir_all(&dir.0).unwrap();
        dir
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The rows of `sql`, in order, with the values of a row separated by spaces.
fn rows(conn: &mut Connection, sql: &str) -> Vec<String> {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap_or("NULL".into()))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

/// Three files of `id` and `n`, where `n` is INTEGER in the first, DOUBLE in the second and DECIMAL in the third.
fn write_files(conn: &mut Connection, dir: &Dir) {
    for (file, kind, values) in [
        ("f1", "INTEGER", "(1, 10), (2, 20)"),
        ("f2", "DOUBLE", "(3, 2.4), (4, 2.6), (5, -2.6), (6, 7), (7, NULL)"),
        ("f3", "DECIMAL(4, 1)", "(8, 2.5), (9, -2.5)"),
    ] {
        conn.query(&format!(
            "COPY (SELECT id, n::{kind} AS n FROM (VALUES {values}) v(id, n)) TO '{}'",
            dir.0.join(format!("{file}.parquet")).display()
        ))
        .unwrap();
    }
}

#[test]
fn the_first_file_sets_the_type_of_numbers() {
    let dir = Dir::new("first");
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    write_files(&mut conn, &dir);
    let scan = format!("read_parquet('{}/f*.parquet')", dir.0.display());
    for threads in [1, 4] {
        conn.query(&format!("SET threads = {threads}")).unwrap();
        assert_eq!(
            rows(&mut conn, &format!("SELECT DISTINCT typeof(n) FROM {scan}")),
            ["INTEGER"]
        );
        assert_eq!(
            rows(&mut conn, &format!("SELECT id, n FROM {scan} ORDER BY id")),
            ["1 10", "2 20", "3 2", "4 3", "5 -3", "6 7", "7 NULL", "8 3", "9 -3"]
        );
        // the filters go by the rounded values, also where a file's statistics have the fractions
        for (filter, ids) in [
            ("n = 3", vec!["4", "8"]),
            ("n < 3", vec!["3", "5", "9"]),
            ("n > 2", vec!["1", "2", "4", "6", "8"]),
            ("n IS NULL", vec!["7"]),
        ] {
            assert_eq!(
                rows(&mut conn, &format!("SELECT id FROM {scan} WHERE {filter} ORDER BY id")),
                ids,
                "{filter} with {threads} threads"
            );
        }
        assert_eq!(
            rows(&mut conn, &format!("SELECT sum(n), min(n), max(n) FROM {scan}")),
            ["39 -3 20"]
        );
    }
}

#[test]
fn union_by_name_keeps_the_fractions() {
    let dir = Dir::new("union");
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    write_files(&mut conn, &dir);
    let scan = format!("read_parquet('{}/f*.parquet', union_by_name = true)", dir.0.display());
    for threads in [1, 4] {
        conn.query(&format!("SET threads = {threads}")).unwrap();
        assert_eq!(
            rows(&mut conn, &format!("SELECT DISTINCT typeof(n) FROM {scan}")),
            ["DOUBLE"]
        );
        assert_eq!(
            rows(&mut conn, &format!("SELECT id, n FROM {scan} ORDER BY id")),
            [
                "1 10.0", "2 20.0", "3 2.4", "4 2.6", "5 -2.6", "6 7.0", "7 NULL", "8 2.5", "9 -2.5"
            ]
        );
        for (filter, ids) in [
            ("n = 3", vec![]),
            ("n > 2 AND n < 3", vec!["3", "4", "8"]),
            ("n = 2.5", vec!["8"]),
        ] {
            assert_eq!(
                rows(&mut conn, &format!("SELECT id FROM {scan} WHERE {filter} ORDER BY id")),
                ids,
                "{filter} with {threads} threads"
            );
        }
        assert_eq!(
            rows(&mut conn, &format!("SELECT min(n), max(n) FROM {scan}")),
            ["-2.6 20.0"]
        );
    }
}

#[test]
fn a_number_too_large_for_the_first_file_is_an_error() {
    let dir = Dir::new("large");
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    write_files(&mut conn, &dir);
    conn.query(&format!(
        "COPY (SELECT 10 AS id, 1e12::DOUBLE AS n) TO '{}'",
        dir.0.join("g.parquet").display()
    ))
    .unwrap();
    let files = format!("['{0}/f1.parquet', '{0}/g.parquet']", dir.0.display());
    let error = match conn.query(&format!("SELECT * FROM read_parquet({files})")) {
        Ok(_) => panic!("no error"),
        Err(error) => error.to_string(),
    };
    assert!(
        error.contains("failed to cast column \"n\" from type DOUBLE to INTEGER"),
        "{error}"
    );
    assert!(
        error.contains("g.parquet") && error.contains("union_by_name"),
        "{error}"
    );
    assert_eq!(
        rows(
            &mut conn,
            &format!("SELECT max(n) = 1e12 FROM read_parquet({files}, union_by_name = true)")
        ),
        ["true"]
    );
}
