//! The files of a CSV scan read by threads, a file each, read as they do on one thread: the rows in the order of the
//! files, each file's name and row numbers, and the error of the first file that has one.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;

use pintaildb::udf::*;
use pintaildb::{Connection, DataChunk, Database, LogicalType, Result};
use pintaildb_common::vector::Vector;

/// `seen(x)`: `x`, noting the thread it runs on (a thread of the scan, in the scan's pipeline).
struct Seen(Arc<Mutex<HashSet<ThreadId>>>);

impl ScalarUdf for Seen {
    fn bind(&self, _: &ScalarUdfBindInput<'_>) -> Result<Arc<dyn ScalarUdfExecutor>> {
        Ok(Arc::new(Seen(Arc::clone(&self.0))))
    }
}

impl ScalarUdfExecutor for Seen {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> Result<()> {
        self.0.lock().unwrap().insert(std::thread::current().id());
        // a while for each chunk, so that every thread gets files to read
        std::thread::sleep(std::time::Duration::from_millis(2));
        let column = arguments.column(0);
        let data = result.data_mut::<i64>();
        for (row, slot) in data.iter_mut().take(arguments.len()).enumerate() {
            *slot = column.get_value(row).as_i128().unwrap_or(0) as i64;
        }
        Ok(())
    }
}

fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

fn error(connection: &mut Connection, sql: &str) -> String {
    connection.query(sql).map(|_| ()).unwrap_err().to_string()
}

#[test]
fn csv_files_read_by_threads_read_as_on_one_thread() {
    let dir = std::env::temp_dir().join(format!("pintail-csv-files-threads-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // files of a few rows to a few thousand, so that threads finish them out of order
    for file in 0..40 {
        let mut text = String::from("a,b\n");
        for row in 0..(file % 7) * 700 + 3 {
            text.push_str(&format!("{},{}\n", file * 100_000 + row, file));
        }
        std::fs::write(dir.join(format!("f{file:02}.csv")), text).unwrap();
    }
    let glob = format!("{}/f*.csv", dir.display());
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let queries = [
        format!("SELECT * FROM read_csv('{glob}')"),
        format!("SELECT a, filename, file_row_number, file_index FROM read_csv('{glob}', filename = true)"),
        format!("SELECT b, count(*), sum(a) FROM read_csv('{glob}') GROUP BY b ORDER BY b"),
        format!("SELECT * FROM read_csv('{glob}', union_by_name = true)"),
    ];
    connection.query("SET threads = 1").unwrap();
    let one: Vec<Vec<String>> = queries.iter().map(|q| rows(&mut connection, q)).collect();
    connection.query("SET threads = 4").unwrap();
    for _ in 0..3 {
        for (query, expected) in queries.iter().zip(&one) {
            assert_eq!(&rows(&mut connection, query), expected, "{query}");
        }
    }
    // the files are read on more than one thread
    let threads = Arc::new(Mutex::new(HashSet::new()));
    connection
        .register_scalar_functions(ScalarUdfSet {
            name: "seen".to_string(),
            functions: vec![ScalarUdfOverload {
                name: "seen".to_string(),
                arguments: vec![LogicalType::BIGINT],
                varargs: None,
                return_type: LogicalType::BIGINT,
                special_handling: false,
                volatile: false,
                function: Arc::new(Seen(Arc::clone(&threads))),
            }],
        })
        .unwrap();
    let total = rows(
        &mut connection,
        &format!("SELECT sum(seen(a::BIGINT)) FROM read_csv('{glob}')"),
    );
    assert_eq!(
        total,
        rows(&mut connection, &format!("SELECT sum(a) FROM read_csv('{glob}')"))
    );
    let seen = threads.lock().unwrap().len();
    assert!(seen > 1, "the files were read on {seen} thread");
    // two files with errors: the first one's, as one thread finds it
    std::fs::write(dir.join("f10.csv"), "a,b\n1,1\nx,1\n").unwrap();
    std::fs::write(dir.join("f30.csv"), "a,b\n1,1\n2,1,3,4\n").unwrap();
    let query = format!(
        "SELECT * FROM read_csv('{glob}', auto_detect = false, columns = {{'a': 'INTEGER', 'b': 'INTEGER'}}, header = true)"
    );
    connection.query("SET threads = 1").unwrap();
    let expected = error(&mut connection, &query);
    assert!(expected.contains("f10.csv"), "{expected}");
    connection.query("SET threads = 4").unwrap();
    for _ in 0..3 {
        assert_eq!(error(&mut connection, &query), expected);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
