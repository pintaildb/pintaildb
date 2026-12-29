//! A Parquet file that is replaced, or written over, while a query reads it: the query says so, where it opened the file
//! before and what it knows of it is no longer true.

use pintaildb::{Connection, Database, Result, StreamItem};
use std::path::{Path, PathBuf};

const ROWS: usize = 100_000;
/// the files read between the two times the query opens the one that is replaced: more than are opened ahead
const BETWEEN: usize = 12;

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("pintaildb_replaced_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write(conn: &mut Connection, select: &str, file: &Path) {
    conn.query(&format!("COPY ({select}) TO '{}' (FORMAT parquet)", file.display()))
        .unwrap();
}

/// The rows of a query that reads `t.parquet` first and last, with `replace` run once its first rows are there.
fn read_around(conn: &mut Connection, folder: &Folder, replace: impl FnOnce(&Path, &Path)) -> Result<usize> {
    let file = folder.0.join("t.parquet");
    let next = folder.0.join("next.parquet");
    let mut paths = vec![file.display().to_string()];
    for at in 0..BETWEEN {
        let between = folder.0.join(format!("between{at}.parquet"));
        write(
            conn,
            &format!("SELECT i AS a, 1 AS b FROM range({ROWS}) r(i)"),
            &between,
        );
        paths.push(between.display().to_string());
    }
    paths.push(file.display().to_string());
    let list: Vec<String> = paths.iter().map(|path| format!("'{path}'")).collect();
    let mut replace = Some(replace);
    let mut rows = 0;
    conn.query_stream(
        &format!("SELECT a, b FROM read_parquet([{}])", list.join(", ")),
        |item| {
            if let StreamItem::Chunk(chunk) = item {
                rows += chunk.len();
                if let Some(replace) = replace.take() {
                    replace(&next, &file);
                }
            }
            Ok(())
        },
    )?;
    Ok(rows)
}

#[test]
fn a_file_replaced_while_a_query_reads_it_is_an_error() {
    let db = Database::open_in_memory().unwrap();
    let mut conn = db.connect().unwrap();
    conn.query("SET threads = 1").unwrap();
    let folder = Folder::new("rename");
    let file = folder.0.join("t.parquet");
    let original = format!("SELECT i AS a, i % 100 AS b FROM range({ROWS}) r(i)");
    write(&mut conn, &original, &file);
    let all = (BETWEEN + 2) * ROWS;
    assert_eq!(read_around(&mut conn, &folder, |_, _| {}).unwrap(), all);
    for other in [
        // more rows, fewer, columns in another order, another type, and other values in pages of the same places
        format!("SELECT i AS a, i % 50 AS b FROM range({}) r(i)", ROWS * 3),
        format!("SELECT i AS a, i % 50 AS b FROM range({}) r(i)", ROWS / 3),
        format!("SELECT i % 50 AS b, i AS a FROM range({ROWS}) r(i)"),
        format!("SELECT i::VARCHAR AS a, i % 50 AS b FROM range({ROWS}) r(i)"),
        format!("SELECT i AS a, 99 - i % 100 AS b FROM range({ROWS}) r(i)"),
    ] {
        for (in_place, metadata_cache) in [(false, false), (true, false), (false, true), (true, true)] {
            conn.query(&format!("SET parquet_metadata_cache = {metadata_cache}"))
                .unwrap();
            write(&mut conn, &original, &file);
            write(&mut conn, &other, &folder.0.join("next.parquet"));
            let error = read_around(&mut conn, &folder, |next, file| {
                if in_place {
                    std::fs::copy(next, file).unwrap();
                } else {
                    std::fs::rename(next, file).unwrap();
                }
            })
            .unwrap_err();
            assert_eq!(
                error.message,
                format!(
                    "The file \"{}\" was changed or replaced while the query was reading it. Run the query again.",
                    file.display()
                ),
                "{other}, in place: {in_place}, metadata cache: {metadata_cache}"
            );
            // the next query reads the file as it is
            conn.query(&format!("SELECT count(b) FROM '{}'", file.display()))
                .unwrap();
        }
    }
}

/// A new time, or a new file with the same content, is no change: what the query knows of the file is still true.
#[test]
fn a_file_that_is_touched_or_written_again_as_it_was_is_no_error() {
    let db = Database::open_in_memory().unwrap();
    let mut conn = db.connect().unwrap();
    conn.query("SET threads = 1").unwrap();
    let folder = Folder::new("touched");
    let file = folder.0.join("t.parquet");
    write(
        &mut conn,
        &format!("SELECT i AS a, i % 100 AS b FROM range({ROWS}) r(i)"),
        &file,
    );
    let all = (BETWEEN + 2) * ROWS;
    for metadata_cache in [false, true] {
        conn.query(&format!("SET parquet_metadata_cache = {metadata_cache}"))
            .unwrap();
        let touched = read_around(&mut conn, &folder, |_, file| {
            let file = std::fs::File::options().write(true).open(file).unwrap();
            file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
                .unwrap();
        });
        assert_eq!(touched.unwrap(), all, "touched, metadata cache: {metadata_cache}");
        let copied = read_around(&mut conn, &folder, |next, file| {
            std::fs::copy(file, next).unwrap();
            std::fs::rename(next, file).unwrap();
        });
        assert_eq!(copied.unwrap(), all, "copied, metadata cache: {metadata_cache}");
    }
}

/// A file that is damaged, but was not changed, keeps the error that says what is wrong with it.
#[test]
fn a_damaged_file_that_did_not_change_keeps_its_error() {
    let db = Database::open_in_memory().unwrap();
    let mut conn = db.connect().unwrap();
    let folder = Folder::new("damaged");
    let file = folder.0.join("t.parquet");
    write(
        &mut conn,
        &format!("SELECT i AS a, i % 100 AS b FROM range({ROWS}) r(i)"),
        &file,
    );
    let mut bytes = std::fs::read(&file).unwrap();
    bytes[4..2000].fill(0xff);
    std::fs::write(&file, bytes).unwrap();
    let error = conn
        .query(&format!("SELECT sum(a), sum(b) FROM '{}'", file.display()))
        .unwrap_err();
    assert!(!error.message.contains("changed or replaced"), "{error}");
}
