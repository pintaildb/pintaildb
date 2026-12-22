//! A table in its file with fewer row groups than threads is read in parts of a row group, each by the thread that
//! takes it. The parts start in the middle of the group's columns, so together they must give the rows of the group,
//! each once and in order, whatever the columns are compressed with.

use pintaildb::{Connection, Database};

const ROWS: usize = 150_000;

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect()
        })
        .collect()
}

#[test]
fn parts_of_row_groups_give_the_rows_of_the_groups() {
    let directory = std::env::temp_dir().join(format!("pintail-scan-in-parts-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("parts.db");
    let _ = std::fs::remove_file(&path);
    {
        let db = Database::open(&path, false).unwrap();
        let mut connection = db.connect().unwrap();
        // strings of many segments a group (one with NULLs), of a few and of one segment, bit-packed numbers with NULLs, floats,
        // runs and a constant
        connection
            .query(&format!(
                "CREATE TABLE t AS SELECT i, repeat(md5(i::VARCHAR), 1 + (i % 5)::INTEGER) AS text, \
                 CASE WHEN i % 11 = 0 THEN NULL ELSE sha256(i::VARCHAR) END AS maybe_text, \
                 'group ' || (i % 7) AS label, 'name ' || i AS name, 'word ' || (i % 9000) AS word, CASE WHEN i % 13 = 0 THEN NULL ELSE i * 3 END AS maybe, \
                 ((i * 7919) % 100000)::DOUBLE / 100 AS float, i // 5000 AS run, 42 AS same FROM range({ROWS}) r(i)"
            ))
            .unwrap();
        // a list is only read whole
        connection
            .query(&format!(
                "CREATE TABLE nested AS SELECT i, md5(i::VARCHAR) AS text, [i, i + 1] AS list FROM range({ROWS}) r(i)"
            ))
            .unwrap();
        connection
            .query("CREATE TABLE deleted AS SELECT i, text, maybe FROM t")
            .unwrap();
        connection.query("DELETE FROM deleted WHERE i % 1000 = 7").unwrap();
        connection.query("CHECKPOINT").unwrap();
    }
    let file = Database::open(&path, true).unwrap();
    let queries = [
        // every row, in the order of the table
        "SELECT * FROM t",
        "SELECT text, i FROM t",
        "SELECT i, maybe, float, run FROM t",
        "SELECT label, same FROM t",
        // strings of fewer segments than a group has parts, mostly distinct and not
        "SELECT name, i FROM t",
        "SELECT word, name, label FROM t",
        "SELECT max(name), min(word), count(DISTINCT name), count(DISTINCT word) FROM t",
        "SELECT name, word FROM t WHERE i % 3 > 0",
        "SELECT name, i FROM t WHERE word < 'word 5' AND maybe IS NOT NULL",
        "SELECT rowid, maybe_text FROM t",
        // filters, that keep most rows and few
        "SELECT i, text, maybe FROM t WHERE maybe_text > '2'",
        "SELECT i, text, float FROM t WHERE i % 997 = 3 AND label <> 'group 1'",
        "SELECT i, label FROM t WHERE run BETWEEN 20 AND 30 AND maybe IS NOT NULL",
        "SELECT * FROM nested",
        "SELECT * FROM deleted",
        "SELECT i FROM deleted WHERE text LIKE 'a%'",
        "SELECT count(*), count(maybe), sum(i), sum(length(text)), count(DISTINCT maybe_text) FROM t",
    ];
    let mut one = file.connect().unwrap();
    one.query("SET threads=1").unwrap();
    let expected: Vec<_> = queries.iter().map(|sql| rows(&mut one, sql)).collect();
    assert_eq!(expected[0].len(), ROWS);
    for threads in [2, 3, 8] {
        one.query(&format!("SET threads={threads}")).unwrap();
        for (sql, expected) in queries.iter().zip(&expected) {
            let found = rows(&mut one, sql);
            assert_eq!(found.len(), expected.len(), "{threads} threads: {sql}");
            if let Some(row) = (0..found.len()).find(|&row| found[row] != expected[row]) {
                panic!(
                    "{threads} threads: {sql}: row {row}: {:?}, not {:?}",
                    found[row], expected[row]
                );
            }
        }
    }
    std::fs::remove_dir_all(&directory).unwrap();
}
