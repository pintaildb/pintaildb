//! A file whose row groups are not of the table's row group size (written by inserts with a checkpoint after
//! each) still lets a scan skip the row groups that a filter rules out, from what the file says of them, and no
//! row that matches is lost.

use pintaildb::{Connection, Database};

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

fn one(connection: &mut Connection, sql: &str) -> String {
    rows(connection, sql).remove(0).remove(0)
}

/// The most row groups a table has in the plan of `sql`, and how many of them it scanned.
fn scanned(connection: &mut Connection, sql: &str) -> (usize, usize) {
    let plan = rows(connection, &format!("EXPLAIN ANALYZE {sql}")).concat().concat();
    plan.split("Row Groups Scanned: ")
        .skip(1)
        .map(|rest| {
            let mut numbers = rest
                .split(|c: char| !c.is_ascii_digit())
                .filter(|n| !n.is_empty())
                .map(|n| n.parse().unwrap());
            let scanned = numbers.next().unwrap();
            (numbers.next().unwrap(), scanned)
        })
        .max()
        .unwrap_or_else(|| panic!("no scan of row groups: {sql}\n{plan}"))
}

const PART: usize = 100_000;
const PARTS: usize = 6;

#[test]
fn unaligned_groups_are_skipped_by_the_file_zones() {
    let directory = std::env::temp_dir().join(format!("pintail_unaligned_{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("parts.db");
    let _ = std::fs::remove_file(&path);
    {
        let mut connection = Database::open(&path, false).unwrap().connect().unwrap();
        rows(&mut connection, "CREATE TABLE t (i BIGINT, s VARCHAR, n INTEGER)");
        for part in 0..PARTS {
            // NULLs in `n` of the third part only, and strings longer there too
            rows(
                &mut connection,
                &format!(
                    "INSERT INTO t SELECT i, CASE WHEN i // {PART} = 2 THEN 'long-' || i ELSE 'k' || (i % 10) END, \
                     CASE WHEN i // {PART} = 2 AND i % 2 = 0 THEN NULL ELSE i::INTEGER END \
                     FROM range({start}, {end}) r(i)",
                    start = part * PART,
                    end = (part + 1) * PART
                ),
            );
            rows(&mut connection, "CHECKPOINT");
        }
    }
    let mut connection = Database::open(&path, true).unwrap().connect().unwrap();
    // the file keeps groups of PART rows, which the table's groups of 122,880 rows cross
    assert_eq!(
        one(
            &mut connection,
            "SELECT count(DISTINCT row_group_id) FROM pragma_storage_info('t') WHERE column_id = 0"
        ),
        PARTS.to_string()
    );
    for threads in [1, 4] {
        rows(&mut connection, &format!("SET threads = {threads}"));
        for (filter, expected) in [
            ("i BETWEEN 250000 AND 260000", 10_001),
            ("i < 5", 5),
            ("i >= 590000", 10_000),
            ("n BETWEEN 400000 AND 400009", 10),
            ("n IS NULL", PART / 2),
            ("length(s) > 5", PART),
            ("s = 'long-212345'", 1),
            ("i = 450000", 1),
        ] {
            let sql = format!("SELECT count(*) FROM t WHERE {filter}");
            assert_eq!(one(&mut connection, &sql), expected.to_string(), "{sql}");
            let (groups, read) = scanned(&mut connection, &sql);
            // those of the file
            assert_eq!(groups, PARTS, "{sql}");
            assert!(read < groups, "{sql}: read {read} of {groups} row groups");
        }
        // the answers are those of the rows themselves, which the filter of the scan doesn't see
        for filter in ["i BETWEEN 250000 AND 260000", "n IS NULL", "s >= 'long-2'"] {
            let sql = format!("SELECT count(*), sum(i) FROM t WHERE {filter}");
            let unfiltered = format!("SELECT count(*) FILTER (WHERE {filter}), sum(i) FILTER (WHERE {filter}) FROM t");
            assert_eq!(rows(&mut connection, &sql), rows(&mut connection, &unfiltered), "{sql}");
        }
    }
    let _ = std::fs::remove_dir_all(&directory);
}
