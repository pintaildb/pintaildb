//! A CSV file read by threads in parts reads as it does on one thread: parts start where rows do, whether the
//! buffers the starts are found in have quotes in them, have values that hold line ends, or have neither.

use std::path::{Path, PathBuf};

use pintaildb::{Connection, Database};

fn one(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.column_count())
        .map(|column| result.value(column, 0).try_to_string().unwrap())
        .collect()
}

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// The file at `path` compressed, next to it: one that is read whole, and whose parts are found in that.
fn gzipped(connection: &mut Connection, path: &Path) -> PathBuf {
    let compressed = PathBuf::from(format!("{}.gz", path.display()));
    run(
        connection,
        &format!(
            "COPY (SELECT content FROM read_blob('{}')) TO '{}' (FORMAT blob, COMPRESSION gzip)",
            path.display(),
            compressed.display()
        ),
    );
    assert!(std::fs::read(&compressed).unwrap().starts_with(&[0x1f, 0x8b]));
    compressed
}

/// Rows of an id and a text, with stretches of rows whose text is quoted, some with a delimiter and a line end in
/// it, between stretches with no quote at all.
fn file(new_line: &str) -> (String, usize) {
    let mut text = format!("id,t,n{new_line}");
    let rows = 60_000;
    for i in 0..rows {
        let value = match (i / 5_000) % 3 {
            0 => format!("plain {i}"),
            1 if i % 7 == 0 => format!("\"two{new_line}lines, {i}\""),
            1 => format!("\"quoted {i}\""),
            _ if i % 11 == 0 => format!("\"say \"\"{i}\"\"\""),
            _ => format!("text {i}"),
        };
        text += &format!("{i},{value},{}{new_line}", i % 13);
    }
    (text, rows)
}

#[test]
fn parts_of_a_file_read_as_the_whole_of_it() {
    let directory = std::env::temp_dir().join(format!("pintail-csv-parts-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    for (name, new_line) in [("n.csv", "\n"), ("rn.csv", "\r\n")] {
        let (text, rows) = file(new_line);
        let path = directory.join(name);
        std::fs::write(&path, text).unwrap();
        // parts of 4 KB, found in buffers of 16 KB
        let query = |path: &Path| {
            format!(
                "SELECT count(*), sum(id), sum(n), sum(length(t)), sum(hash(id, t) % 1000003), \
             count(*) FILTER (WHERE t LIKE '%\n%') \
             FROM read_csv('{}', max_line_size = 1000, buffer_size = 16000)",
                path.display()
            )
        };
        let compressed = gzipped(&mut c, &path);
        run(&mut c, "SET threads = 1");
        let whole = one(&mut c, &query(&path));
        assert_eq!(whole[0], rows.to_string(), "{name}");
        assert_ne!(whole[5], "0", "{name}: values that hold a line end");
        run(&mut c, "SET threads = 4");
        assert_eq!(one(&mut c, &query(&path)), whole, "{name} in parts");
        assert_eq!(one(&mut c, &query(&compressed)), whole, "{name}.gz in parts");
    }
    std::fs::remove_dir_all(&directory).unwrap();
}

/// A row the state machine refuses, far into a file, fails the scan in parts with the error the scan on one thread
/// gives, line and all: the threads find the parts as they go, and come to it after scanning the parts before.
#[test]
fn a_bad_row_in_a_later_part_fails_as_on_one_thread() {
    let directory = std::env::temp_dir().join(format!("pintail-csv-parts-bad-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    let (text, _) = file("\n");
    // a quoted value with something after its closing quote
    let text = text.replacen("\"quoted 50002\"", "\"quoted\"x 50002", 1);
    let path = directory.join("bad.csv");
    std::fs::write(&path, text).unwrap();
    for path in [gzipped(&mut c, &path), path] {
        let query = format!(
            "SELECT count(*), sum(id) FROM read_csv('{}', max_line_size = 1000, buffer_size = 16000, \
             columns = {{'id': 'BIGINT', 't': 'VARCHAR', 'n': 'BIGINT'}}, header = true, quote = '\"', escape = '\"')",
            path.display()
        );
        let error = |c: &mut Connection| match c.query(&query) {
            Ok(_) => panic!("{query}: no error"),
            Err(error) => error.to_string(),
        };
        run(&mut c, "SET threads = 1");
        let whole = error(&mut c);
        assert!(whole.contains("quoted\"x 50002"), "{whole}");
        run(&mut c, "SET threads = 4");
        assert_eq!(error(&mut c), whole);
    }
    std::fs::remove_dir_all(&directory).unwrap();
}

/// Rows longer than what a part reads past where the next is meant to start, some of them values that hold line ends:
/// a part whose last row goes on past what it read reads on for it. (The file is read a part at a time, not whole.)
#[test]
fn long_rows_across_parts_read_as_on_one_thread() {
    let directory = std::env::temp_dir().join(format!("pintail-csv-parts-long-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    for (name, new_line) in [("n.csv", "\n"), ("rn.csv", "\r\n")] {
        let mut text = format!("id,t,n{new_line}");
        // short rows first, some quoted, for the sniffer's sample to fit in a buffer: the file is then read a part at a time
        let short = 25_000;
        for i in 0..short {
            let value = if i % 3 == 0 {
                format!("\"s, {i}\"")
            } else {
                "s".to_string()
            };
            text += &format!("{i},{value},{}{new_line}", i % 13);
        }
        let rows = short + 3_000;
        for i in short..rows {
            let value = match i % 50 {
                // 50 KB, with line ends in it
                7 => format!("\"{}\"", format!("long{new_line}text, {i} ").repeat(2_500)),
                // 9 KB and more
                21 => "x".repeat(9_000 + i),
                _ if i % 3 == 0 => format!("\"quoted, {i}\""),
                _ => format!("plain {i}"),
            };
            text += &format!("{i},{value},{}{new_line}", i % 13);
        }
        let path = directory.join(name);
        std::fs::write(&path, text).unwrap();
        // parts of 400 KB, with 6 KB read past each
        let query = |path: &Path| {
            format!(
                "SELECT count(*), sum(id), sum(n), sum(length(t)), sum(hash(id, t) % 1000003) \
             FROM read_csv('{}', max_line_size = 100000, buffer_size = 1000000)",
                path.display()
            )
        };
        let compressed = gzipped(&mut c, &path);
        run(&mut c, "SET threads = 1");
        let whole = one(&mut c, &query(&path));
        assert_eq!(whole[0], rows.to_string(), "{name}");
        run(&mut c, "SET threads = 4");
        assert_eq!(one(&mut c, &query(&path)), whole, "{name} in parts");
        assert_eq!(one(&mut c, &query(&compressed)), whole, "{name}.gz in parts");
    }
    std::fs::remove_dir_all(&directory).unwrap();
}
