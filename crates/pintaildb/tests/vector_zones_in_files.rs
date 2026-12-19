//! A filtered scan of a table in its file skips the vectors that the statistics of the file's segments rule out. It
//! must read the statistics of the rows it skips: also where the row ids have gaps (a row group whose rows were all
//! deleted is gone from the file), where row groups don't start on a vector of the table, and where a segment's
//! bounds are not known. What it finds is compared with the same condition on rows that were not skipped.

use pintaildb::{Connection, Database};
use std::path::PathBuf;

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap_or("NULL".into()))
                .collect()
        })
        .collect()
}

/// A database file of its own, deleted with it.
struct File(PathBuf);

impl File {
    fn new(name: &str) -> Self {
        let directory = std::env::temp_dir().join(format!("pintail_vector_zones_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        Self(directory)
    }

    fn open(&self) -> Connection {
        Database::open(self.0.join("t.db"), false).unwrap().connect().unwrap()
    }

    /// Runs `statements`, the file closed after them.
    fn write(&self, statements: &[&str]) {
        let mut connection = self.open();
        for sql in statements {
            rows(&mut connection, sql);
        }
    }
}

impl Drop for File {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Whether a scan of `t` with each of `filters` finds the rows that the condition is true of in a scan without one,
/// on one thread and on several. `key` is another column, read for the rows that pass.
fn check(connection: &mut Connection, key: &str, filters: &[String]) {
    // all conditions in one scan that reads every row
    let columns: Vec<String> = filters
        .iter()
        .map(|f| format!("sum(CASE WHEN {f} THEN 1 ELSE 0 END), sum(CASE WHEN {f} THEN {key} END)"))
        .collect();
    let expected = rows(connection, &format!("SELECT {} FROM t", columns.join(", "))).remove(0);
    for threads in [1, 4] {
        rows(connection, &format!("SET threads = {threads}"));
        for (filter, expected) in filters.iter().zip(expected.chunks(2)) {
            let sql = format!("SELECT count(*), sum({key}) FROM t WHERE {filter}");
            assert_eq!(rows(connection, &sql), [expected], "{sql} on {threads} threads");
        }
    }
}

/// Row groups 0, 2 and 3 of 122,880 rows, 4 of 108,603 and 5 of 5,000 whose `v` is NULL: group 1 is deleted.
fn fill_with_a_gap(file: &File) {
    file.write(&[
        "CREATE TABLE t AS SELECT i, CASE WHEN i // 5000 % 2 = 0 THEN NULL ELSE (hash(i) % 100)::INTEGER END AS v, \
         CASE WHEN i // 5000 % 2 = 0 THEN NULL ELSE DATE '2000-01-01' + (i // 1000)::INTEGER END AS day, \
         {'a': i // 1000} AS st FROM range(600123) r(i)",
        "CHECKPOINT",
        "CREATE TABLE more AS SELECT * FROM t WHERE i < 5000",
        "INSERT INTO t SELECT * FROM more",
        "DELETE FROM t WHERE i BETWEEN 100000 AND 250000",
        "CHECKPOINT",
    ]);
}

#[test]
fn rows_after_a_dropped_row_group_are_found() {
    let file = File::new("gap");
    fill_with_a_gap(&file);
    let mut connection = file.open();
    let mut filters: Vec<String> = ["v < 50", "v >= 0", "v IS NULL", "v IS NOT NULL", "v = 7 AND i > 300000"]
        .map(String::from)
        .into();
    // conditions on values that only some vectors have, of every row group
    for thousand in (0..600).step_by(20).chain([479, 480, 490, 599]) {
        filters.push(format!("i BETWEEN {thousand}500 AND {thousand}900"));
        filters.push(format!("day = DATE '2000-01-01' + {thousand}"));
        filters.push(format!("st.a = {thousand}"));
    }
    check(&mut connection, "i", &filters);
    assert_eq!(
        rows(
            &mut connection,
            "SELECT i FROM t WHERE v >= 0 ORDER BY day DESC, i DESC LIMIT 2"
        ),
        [["599999"], ["599998"]]
    );
}

#[test]
fn update_and_delete_change_the_rows_after_a_dropped_row_group() {
    let file = File::new("gap_changes");
    fill_with_a_gap(&file);
    let count = |connection: &mut Connection, condition: &str| {
        let sql = format!("SELECT sum(CASE WHEN {condition} THEN 1 ELSE 0 END) FROM t");
        rows(connection, &sql).remove(0).remove(0)
    };
    {
        let mut connection = file.open();
        let wanted = count(&mut connection, "v < 50");
        assert_eq!(
            rows(&mut connection, "UPDATE t SET v = 1000 WHERE v < 50"),
            [[wanted.clone()]]
        );
        assert_eq!(count(&mut connection, "v < 50"), "0");
        assert_eq!(count(&mut connection, "v = 1000"), wanted);
        rows(&mut connection, "CHECKPOINT");
    }
    let mut connection = file.open();
    let wanted = count(&mut connection, "v >= 50");
    assert_eq!(rows(&mut connection, "DELETE FROM t WHERE v >= 50"), [[wanted]]);
    assert_eq!(count(&mut connection, "v IS NOT NULL"), "0");
}

/// Segments of strings end after any row, not at the end of a vector, and the row groups start within a vector of the
/// table: the rows a scan takes at once are then of two vectors of the table, and of two segments.
#[test]
fn rows_of_segments_that_end_within_a_vector_are_found() {
    let file = File::new("segments");
    file.write(&[
        "CREATE TABLE t AS SELECT i, lpad(i::VARCHAR, 8, '0') || md5(i::VARCHAR) || md5((i + 1)::VARCHAR) AS s \
         FROM range(50123) r(i)",
        "CHECKPOINT",
        "INSERT INTO t SELECT i, lpad(i::VARCHAR, 8, '0') || md5(i::VARCHAR) || md5((i + 1)::VARCHAR) \
         FROM range(50123, 150246) r(i)",
        "CHECKPOINT",
        // the rows that are left of a group don't line up with those stored
        "DELETE FROM t WHERE i BETWEEN 60000 AND 60700",
        "CHECKPOINT",
    ]);
    let mut connection = file.open();
    let filters: Vec<String> = (0..150_246)
        .step_by(1500)
        .map(|from| format!("s >= '{from:08}' AND s < '{:08}'", from + 700))
        .collect();
    check(&mut connection, "i", &filters);
}

#[test]
fn segments_without_known_bounds_are_read() {
    let file = File::new("bounds");
    file.write(&[
        // the statistics keep the first bytes of the largest string; none sorts after all that start with these
        "CREATE TABLE t AS SELECT i, CASE WHEN i % 2 = 0 THEN repeat('é', 10) || i ELSE 'a' || i END AS s, \
         [i % 3] AS l, CASE WHEN i < 5000 THEN NULL ELSE [i] END AS late, ('x' || i)::BLOB AS b, \
         {'a': repeat('é', 9) || i} AS st FROM range(10000) r(i)",
        "CHECKPOINT",
    ]);
    let mut connection = file.open();
    let filters = [
        "s >= 'é'",
        "s > 'b'",
        "s < 'b'",
        "s = repeat('é', 10) || '78'",
        "st.a = repeat('é', 9) || '78'",
        "l = [1]",
        "l IS NOT NULL",
        "late = [7000]",
        "late IS NULL",
        "b = 'x77'::BLOB",
    ];
    check(&mut connection, "i", &filters.map(String::from));
}

/// `fixtures/nested.db`, which C++ wrote (`fixtures/generate.sh`): the statistics of a segment of LISTs have no bounds
/// and don't say that it has values.
#[test]
fn lists_of_a_file_of_the_baseline_are_read() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/nested.db");
    let mut connection = Database::open(path, true).unwrap().connect().unwrap();
    for (table, filter) in [
        ("lists", "l = []"),
        ("lists", "l > [2900]"),
        ("lists", "s = ['a8', NULL, '']"),
        ("arrays", "a = [7, NULL, 9]::INTEGER[3]"),
    ] {
        let expected = format!("SELECT sum(CASE WHEN {filter} THEN 1 ELSE 0 END) FROM {table}");
        let expected = rows(&mut connection, &expected);
        assert_ne!(expected, [["0"]], "{filter}");
        let sql = format!("SELECT count(*) FROM {table} WHERE {filter}");
        assert_eq!(rows(&mut connection, &sql), expected, "{sql}");
    }
}
