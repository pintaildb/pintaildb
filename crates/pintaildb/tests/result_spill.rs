//! A materialized result past the memory limit keeps its first rows in memory and writes the others to a temporary
//! file, as C++'s buffer-managed `ColumnDataCollection` does: the rows are those of the result without a limit, in
//! their order, read through chunks and single values, on one thread and on several, with strings and lists. The
//! file goes away with the result.

use pintaildb::{Connection, Database};

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

const QUERY: &str = "SELECT i, 'a string that is not inlined, number ' || i AS s, [i % 7, i % 3] AS l, i * 2.5 AS d \
                     FROM range(600000) r(i) ORDER BY i";
const UNORDERED: &str = "SELECT i, 'a string that is not inlined, number ' || i AS s FROM t";

/// The values of every row, read a chunk at a time.
fn rows(result: &pintaildb::QueryResult) -> Vec<Vec<pintaildb::Value>> {
    let mut rows = Vec::new();
    for chunk in result.collection.chunks() {
        let chunk = chunk.unwrap();
        for i in 0..chunk.len() {
            rows.push((0..chunk.column_count()).map(|c| chunk.get_value(c, i)).collect());
        }
    }
    rows
}

fn spill_files(directory: &std::path::Path) -> usize {
    std::fs::read_dir(directory).map_or(0, |entries| entries.count())
}

#[test]
fn rows_past_the_memory_limit_are_those_without_one() {
    let directory = std::env::temp_dir().join(format!("pintail-result-spill-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    run(&mut c, &format!("SET temp_directory = '{}'", directory.display()));
    run(
        &mut c,
        "CREATE TABLE t AS SELECT i, 'a string that is not inlined, number ' || i AS s FROM range(600000) r(i)",
    );
    for threads in [1, 8] {
        run(&mut c, &format!("SET threads = {threads}"));
        for query in [QUERY, UNORDERED] {
            run(&mut c, "RESET memory_limit");
            let unlimited = c.query(query).unwrap();
            assert!(!unlimited.collection.is_offloaded(), "{query}");
            run(&mut c, "SET memory_limit = '20MB'");
            let limited = c.query(query).unwrap();
            assert!(
                limited.collection.is_offloaded(),
                "{query} on {threads} threads kept every row in memory"
            );
            assert!(spill_files(&directory) > 0);
            assert_eq!(limited.row_count(), 600000);
            // every row, chunk by chunk: the chunks in a file are those the query gave, which need not be full
            assert_eq!(rows(&limited), rows(&unlimited), "{query} on {threads} threads");
            // single values, in memory and in the file, in any order
            for row in [599999, 0, 300001, 2047, 2048, 599998, 1] {
                assert_eq!(
                    limited.collection.row(row).unwrap(),
                    unlimited.collection.row(row).unwrap()
                );
            }
            drop(limited);
            assert_eq!(spill_files(&directory), 0, "the file goes away with the result");
        }
    }
    run(&mut c, "RESET memory_limit");
    let _ = std::fs::remove_dir_all(&directory);
}

/// A Parquet column whose pages are all dictionary-encoded is scanned into dictionary vectors, which the result
/// keeps as they are while it has room and writes to its file past that: its rows read back the same, NULLs
/// included, through chunks (which are flat to their readers), single values and a result kept whole.
#[test]
fn dictionary_columns_of_a_parquet_file() {
    let directory = std::env::temp_dir().join(format!("pintail-result-dictionary-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let file = directory.join("dictionary.parquet");
    let spill = directory.join("spill");
    std::fs::create_dir_all(&spill).unwrap();
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    run(&mut c, &format!("SET temp_directory = '{}'", spill.display()));
    run(
        &mut c,
        &format!(
            "COPY (SELECT i, CASE WHEN i % 11 = 0 THEN NULL ELSE ['TAKE BACK RETURN', 'AIR', 'DELIVER IN PERSON'][i % 3 + 1] \
             END AS mode, 'x' || (i % 5) AS flag, 'a string that is not inlined, number ' || i AS s \
             FROM range(400000) r(i)) TO '{}' (ROW_GROUP_SIZE 100000)",
            file.display()
        ),
    );
    let query = format!("SELECT * FROM read_parquet('{}')", file.display());
    let types = format!(
        "SELECT encodings FROM parquet_metadata('{}') WHERE path_in_schema = 'mode'",
        file.display()
    );
    let encodings = c.query(&types).unwrap();
    for row in 0..encodings.row_count() {
        assert!(
            encodings.collection.row(row).unwrap()[0]
                .try_to_string()
                .unwrap()
                .contains("DICTIONARY"),
            "the strings are dictionary-encoded"
        );
    }
    let expected = c.query(&format!("{query} ORDER BY i")).unwrap();
    // eight readers of row groups do not fit in 20MB, results or not
    for threads in [1, 2] {
        run(&mut c, &format!("SET threads = {threads}"));
        for limit in [None, Some("20MB")] {
            match limit {
                Some(limit) => run(&mut c, &format!("SET memory_limit = '{limit}'")),
                None => run(&mut c, "RESET memory_limit"),
            }
            let unordered = c.query(&query).unwrap();
            assert_eq!(unordered.row_count(), 400000);
            assert_eq!(
                unordered.collection.is_offloaded(),
                limit.is_some(),
                "{limit:?} on {threads} threads"
            );
            let mut got = rows(&unordered);
            got.sort_by_key(|row| row[0].try_to_string().unwrap().parse::<i64>().unwrap());
            assert_eq!(got, rows(&expected), "{limit:?} on {threads} threads, unordered");
            for row in [0, 11, 2047, 2048, 399999] {
                let values = unordered.collection.row(row).unwrap();
                let i: i64 = values[0].try_to_string().unwrap().parse().unwrap();
                assert_eq!(values, expected.collection.row(i as usize).unwrap(), "row {row}");
            }
            // rows a statement keeps whole, and work on the strings
            let counted = c
                .query(&format!(
                    "SELECT mode, count(*), min(flag) FROM ({query}) GROUP BY mode ORDER BY mode NULLS FIRST"
                ))
                .unwrap();
            let counted: Vec<String> = (0..counted.row_count())
                .map(|row| format!("{:?}", counted.collection.row(row).unwrap()))
                .collect();
            assert_eq!(counted.len(), 4, "{counted:?}");
        }
    }
    run(&mut c, "RESET memory_limit");
    let _ = std::fs::remove_dir_all(&directory);
}
