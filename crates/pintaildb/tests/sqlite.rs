//! SQLite databases read with `sqlite_scan` and `ATTACH`. The files are made by the `sqlite3` shell and are in
//! `tests/data/sqlite` with the script that makes them, so that the tests need no SQLite.

use std::path::{Path, PathBuf};

use pintaildb::{Connection, Database};

fn data(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data/sqlite")
        .join(name)
}

/// A folder of the test's own with a copy of `files`.
fn copies(test: &str, files: &[&str]) -> PathBuf {
    let directory = std::env::temp_dir().join(format!("pintail-sqlite-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    for file in files {
        std::fs::copy(data(file), directory.join(file)).unwrap();
    }
    directory
}

fn connect() -> Connection {
    Database::open_in_memory().unwrap().connect().unwrap()
}

/// The rows of `sql`, the values of each as text with `|` between them.
fn rows(con: &mut Connection, sql: &str) -> Vec<String> {
    let result = con.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            let values = (0..result.names.len()).map(|column| {
                let value = result.value(column, row);
                if value.is_null() {
                    "NULL".to_string()
                } else {
                    value.try_to_string().unwrap()
                }
            });
            values.collect::<Vec<_>>().join("|")
        })
        .collect()
}

fn error(con: &mut Connection, sql: &str) -> String {
    match con.query(sql) {
        Ok(_) => panic!("{sql} did not fail"),
        Err(error) => error.to_string(),
    }
}

fn scan(file: &Path, table: &str) -> String {
    format!("sqlite_scan('{}', '{}')", file.display(), table.replace('\'', "''"))
}

#[test]
fn types_and_values() {
    let mut con = connect();
    let from = scan(&data("types.db"), "kinds");
    assert_eq!(
        rows(
            &mut con,
            &format!("SELECT column_name, column_type FROM (DESCRIBE FROM {from})")
        ),
        [
            "id|BIGINT",
            "i|BIGINT",
            "r|DOUBLE",
            "t|VARCHAR",
            "b|BLOB",
            "n|DOUBLE",
            "yes|BOOLEAN",
            "d|DATE",
            "ts|TIMESTAMP",
            "bare|BLOB"
        ]
    );
    assert_eq!(
        rows(&mut con, &format!("FROM {from} ORDER BY id")),
        [
            "-5|-9223372036854775808|1.5|héllo|\\x00\\xFF|12.25|true|2024-02-29|2024-02-29 13:14:15.5|7",
            "1|0|3.0|||3.0|false|1969-12-31|1969-12-31 00:00:00|text",
            "2|NULL|NULL|NULL|NULL|NULL|NULL|NULL|NULL|NULL",
            "300|9223372036854775807|-1e+100|it's|A|-1.0|true|0001-01-01|2024-01-01 00:00:00|1.5",
        ]
    );
    // columns in another order, one twice, and none
    assert_eq!(
        rows(&mut con, &format!("SELECT t, id, t FROM {from} WHERE i = 0")),
        ["|1|"]
    );
    assert_eq!(rows(&mut con, &format!("SELECT count(*) FROM {from}")), ["4"]);
}

#[test]
fn integers_of_every_width() {
    let mut con = connect();
    let from = scan(&data("types.db"), "widths");
    assert_eq!(
        rows(
            &mut con,
            &format!("SELECT count(*), count(*) FILTER (v = expected::BIGINT) FROM {from}")
        ),
        ["30|30"]
    );
}

#[test]
fn many_rows_and_long_values() {
    let mut con = connect();
    let from = scan(&data("large.db"), "numbers");
    // made as i, i * 7 % 1000, and 'row ' || i
    assert_eq!(
        rows(
            &mut con,
            &format!(
                "SELECT count(*), sum(i), sum(k), count(*) FILTER (t = 'row ' || i AND k = i * 7 % 1000) FROM {from}"
            )
        ),
        ["20000|200010000|9990000|20000"]
    );
    assert_eq!(rows(&mut con, &format!("SELECT count(*) FROM {from}")), ["20000"]);
    assert_eq!(rows(&mut con, &format!("SELECT i FROM {from} LIMIT 2")), ["1", "2"]);
    // values that go over several pages: the column before, the long one and the one after
    assert_eq!(
        rows(
            &mut con,
            &format!(
                "SELECT id, length(long), long = repeat(chr(96 + id::INT), id * 5000), after FROM {} ORDER BY id",
                scan(&data("large.db"), "long_values")
            )
        ),
        ["1|5000|true|after 1", "2|10000|true|after 2", "3|15000|true|after 3"]
    );
}

#[test]
fn without_rowid() {
    let mut con = connect();
    // the rows are in the inner pages as well, and the key is stored first
    assert_eq!(
        rows(
            &mut con,
            &format!(
                "SELECT count(*), count(DISTINCT k), count(*) FILTER (v = k * 2 AND name = 'key ' || k) FROM {}",
                scan(&data("large.db"), "keyed")
            )
        ),
        ["5000|5000|5000"]
    );
}

#[test]
fn columns_added_and_generated() {
    let mut con = connect();
    let file = data("types.db");
    assert_eq!(
        rows(&mut con, &format!("FROM {} ORDER BY a", scan(&file, "grown"))),
        ["1|5|x y|NULL|2.0", "2|6|new|1|0.5"]
    );
    // a VIRTUAL column is not in the file
    assert_eq!(
        rows(&mut con, &format!("FROM {}", scan(&file, "generated"))),
        ["2|6|end"]
    );
    assert_eq!(
        rows(&mut con, &format!("FROM {}", scan(&file, "odd \"name\"'s"))),
        ["1"]
    );
}

#[test]
fn utf16_databases() {
    let mut con = connect();
    for file in ["utf16le.db", "utf16be.db"] {
        assert_eq!(
            rows(&mut con, &format!("FROM {}", scan(&data(file), "täble"))),
            ["1|grüße 🦆|dflt"],
            "{file}"
        );
    }
}

#[test]
fn attach() {
    let mut con = connect();
    let file = data("types.db");
    let path = file.display();
    for sql in [
        format!("ATTACH '{path}' AS s (TYPE sqlite)"),
        format!("ATTACH '{path}' AS s"),
        format!("ATTACH 'sqlite:{path}' AS s (READ_ONLY)"),
    ] {
        con.query("INSTALL sqlite").unwrap();
        con.query("LOAD sqlite").unwrap();
        con.query(&sql).unwrap();
        assert_eq!(
            rows(
                &mut con,
                "SELECT table_name FROM information_schema.tables WHERE table_catalog = 's' ORDER BY 1"
            ),
            ["generated", "grown", "kinds", "loose", "odd \"name\"'s", "widths"],
            "{sql}"
        );
        assert_eq!(rows(&mut con, "SELECT count(*) FROM s.kinds"), ["4"]);
        // a table of the database joined with one of ours
        con.query("CREATE OR REPLACE TABLE own AS SELECT 300 AS id").unwrap();
        assert_eq!(rows(&mut con, "SELECT t FROM s.kinds JOIN own USING (id)"), ["it's"]);
        for write in [
            "CREATE TABLE s.x(i INT)",
            "INSERT INTO s.kinds(id) VALUES (9)",
            "DROP VIEW s.kinds",
        ] {
            error(&mut con, write);
        }
        con.query("DETACH s").unwrap();
    }
    let write = error(&mut con, &format!("ATTACH '{path}' AS s (TYPE sqlite, READ_WRITE)"));
    assert!(write.contains("can only be read"), "{write}");
}

#[test]
fn opened_as_the_database() {
    let directory = copies("open", &["types.db"]);
    let file = directory.join("types.db");
    let before = std::fs::read(&file).unwrap();
    {
        let mut con = Database::open(&file, false).unwrap().connect().unwrap();
        assert_eq!(rows(&mut con, "SELECT count(*) FROM kinds"), ["4"]);
        let write = error(&mut con, "CREATE TABLE x(i INT)");
        assert!(write.contains("read-only"), "{write}");
        con.query("CREATE TEMP TABLE x AS FROM kinds").unwrap();
        con.query("SET threads = 2").unwrap();
        con.query(&format!("ATTACH '{}' AS other", data("large.db").display()))
            .unwrap();
        con.query("ATTACH ':memory:' AS own").unwrap();
        con.query("CREATE TABLE own.t AS SELECT 300 AS id").unwrap();
        let joined = "SELECT x.t FROM kinds JOIN x USING (id) JOIN own.t AS o USING (id)";
        assert_eq!(rows(&mut con, joined), ["it's"]);
        let tables = "SELECT count(*) > 0 FROM information_schema.tables WHERE table_catalog = 'other'";
        assert_eq!(rows(&mut con, tables), ["true"]);
    }
    assert_eq!(std::fs::read(&file).unwrap(), before);
    assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn values_of_another_type() {
    let mut con = connect();
    let file = data("types.db");
    let from = scan(&file, "loose");
    for (column, found) in [
        ("i", "the text 'abc'"),
        ("d", "the integer 1700000000"),
        ("t", "a blob of 2 bytes"),
    ] {
        let message = error(&mut con, &format!("SELECT {column} FROM {from}"));
        assert!(message.contains(found) && message.contains("all_varchar"), "{message}");
    }
    let message = error(&mut con, &format!("SELECT ts FROM {from}"));
    assert!(
        message.contains("\"ts\"") && message.contains("all_varchar"),
        "{message}"
    );
    let expected = ["1|1700000000|\\xFF\\x00|not a time", "abc|2024-01-01|x|2024-01-01"];
    let all = format!("FROM sqlite_scan('{}', 'loose', all_varchar = true)", file.display());
    assert_eq!(rows(&mut con, &all), expected);
    con.query(&format!("ATTACH '{}' AS s (TYPE sqlite, ALL_VARCHAR)", file.display()))
        .unwrap();
    assert_eq!(rows(&mut con, "FROM s.loose"), expected);
}

#[test]
fn transactions_in_the_log() {
    // the log has a committed insert, update and new table, then a transaction without its commit
    let directory = copies("wal", &["wal.db", "wal.db-wal"]);
    let file = directory.join("wal.db");
    let mut con = connect();
    let from = scan(&file, "t");
    assert_eq!(
        rows(&mut con, &format!("FROM {from} ORDER BY a")),
        ["1|changed", "2|old", "3|in the log"]
    );
    assert_eq!(
        rows(&mut con, &format!("SELECT count(*) FROM {}", scan(&file, "later"))),
        ["1000"]
    );
    // a damaged frame ends what counts, as for SQLite: here the first one
    let log = directory.join("wal.db-wal");
    let mut bytes = std::fs::read(&log).unwrap();
    bytes[100] ^= 1;
    std::fs::write(&log, bytes).unwrap();
    assert_eq!(rows(&mut con, &format!("FROM {from} ORDER BY a")), ["1|old", "2|old"]);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn logs_that_are_damaged() {
    // what counts is the same as for SQLite, and nothing is repaired, truncated or deleted
    let directory = copies("damaged-log", &["wal.db", "wal.db-wal"]);
    let (file, log) = (directory.join("wal.db"), directory.join("wal.db-wal"));
    let (good_file, good) = (std::fs::read(&file).unwrap(), std::fs::read(&log).unwrap());
    let sql = format!("FROM {} ORDER BY a", scan(&file, "t"));
    let old: &[&str] = &["1|old", "2|old"];
    let inserted: &[&str] = &["1|old", "2|old", "3|in the log"];
    let all: &[&str] = &["1|changed", "2|old", "3|in the log"];
    // a header of 32 bytes, then frames of 24 bytes and a page; the first two frames are the insert and the update
    let frame = |number: usize| 32 + number * (24 + 4096);
    let last = good.len() / (24 + 4096) - 1;
    let mut con = connect();
    let mut check = |bytes: &[u8], expected: &[&str], what: &str| {
        std::fs::write(&log, bytes).unwrap();
        assert_eq!(rows(&mut con, &sql), expected, "{what}");
        assert!(std::fs::read(&log).unwrap() == bytes, "{what}: the log was written to");
        assert!(
            std::fs::read(&file).unwrap() == good_file,
            "{what}: the database was written to"
        );
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 2, "{what}");
    };
    check(&good, all, "whole");
    check(&[], old, "empty");
    for (at, expected, what) in [
        (1, old, "the mark of a log"),
        (16, old, "the salt of the log"),
        (24, old, "the checksum of the header"),
        (frame(0) + 8, old, "the salt of the first frame"),
        (frame(0) + 16, old, "the checksum of the first frame"),
        (frame(0) + 124, old, "the page of the first frame"),
        (frame(1) + 8, inserted, "the salt of the second frame"),
        (frame(1) + 16, inserted, "the checksum of the second frame"),
        (frame(1) + 124, inserted, "the page of the second frame"),
        (frame(last) + 124, all, "a transaction without its commit"),
    ] {
        let mut bytes = good.clone();
        bytes[at] ^= 1;
        check(&bytes, expected, what);
    }
    check(&good[..frame(1) + 50], inserted, "cut in the second frame");
    check(&good[..20], old, "cut in the header");
    std::fs::remove_dir_all(directory).unwrap();
}

#[cfg(unix)]
#[test]
fn log_beside_the_file_a_link_names() {
    let directory = copies("link", &["wal.db", "wal.db-wal"]);
    let link = directory.join("link.db");
    std::os::unix::fs::symlink(directory.join("wal.db"), &link).unwrap();
    assert_eq!(
        rows(&mut connect(), &format!("SELECT count(*) FROM {}", scan(&link, "t"))),
        ["3"]
    );
    std::fs::remove_dir_all(directory).unwrap();
}

/// The other process of [`locks_of_the_same_process_stay`]: run by itself it does nothing.
#[cfg(unix)]
#[test]
fn locks_other_process() {
    use rustix::fs::{FlockOperation, fcntl_lock};
    if let Some(path) = std::env::var_os("PINTAIL_TEST_LOCK") {
        let file = std::fs::File::options().read(true).write(true).open(path).unwrap();
        let locked = fcntl_lock(&file, FlockOperation::NonBlockingLockExclusive).is_ok();
        println!("{}", if locked { "GOT THE LOCK" } else { "IS LOCKED" });
    }
}

/// SQLite holds POSIX locks, which a process loses when it closes the file, however often it has it open.
#[cfg(unix)]
#[test]
fn locks_of_the_same_process_stay() {
    use rustix::fs::{FlockOperation, fcntl_lock};
    let directory = copies("locks", &["types.db"]);
    let file = directory.join("types.db");
    let link = directory.join("link.db");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    let is_locked = || {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "locks_other_process", "--nocapture"])
            .env("PINTAIL_TEST_LOCK", &file)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(text.contains("GOT THE LOCK") != text.contains("IS LOCKED"), "{text}");
        text.contains("IS LOCKED")
    };
    // as SQLite in a write transaction
    let sqlite = std::fs::File::options().read(true).write(true).open(&file).unwrap();
    fcntl_lock(&sqlite, FlockOperation::NonBlockingLockExclusive).unwrap();
    assert!(is_locked());

    assert!(!pintaildb::is_data_file(&file));
    assert!(is_locked(), "is_data_file");
    {
        let mut con = connect();
        for path in [&file, &link] {
            assert_eq!(
                rows(&mut con, &format!("SELECT count(*) FROM {}", scan(path, "kinds"))),
                ["4"]
            );
            assert!(is_locked(), "sqlite_scan");
            con.query(&format!("ATTACH '{}' AS s", path.display())).unwrap();
            assert_eq!(rows(&mut con, "SELECT count(*) FROM s.kinds"), ["4"]);
            con.query("DETACH s").unwrap();
            assert!(is_locked(), "ATTACH");
        }
    }
    assert!(is_locked(), "a closed database");
    drop(Database::open(&file, false).unwrap());
    assert!(is_locked(), "opened as the database");

    // the test sees a lock that is lost
    drop(std::fs::File::open(&file).unwrap());
    assert!(!is_locked());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn file_that_was_replaced() {
    let directory = copies("replaced", &["types.db", "utf16le.db"]);
    let file = directory.join("types.db");
    let mut con = connect();
    let tables = |con: &mut Connection| {
        con.query(&format!("ATTACH '{}' AS s", file.display())).unwrap();
        let names = "SELECT table_name FROM information_schema.tables WHERE table_catalog = 's' ORDER BY 1";
        let names = rows(con, names);
        con.query("DETACH s").unwrap();
        names
    };
    let before = tables(&mut con);
    std::fs::rename(directory.join("utf16le.db"), &file).unwrap();
    assert_ne!(tables(&mut con), before);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn unfinished_transaction() {
    let directory = copies("journal", &["types.db"]);
    let file = directory.join("types.db");
    let journal = directory.join("types.db-journal");
    let sql = format!("SELECT count(*) FROM {}", scan(&file, "kinds"));
    let mut con = connect();
    // what journal_mode = PERSIST leaves behind has nothing to roll back
    std::fs::write(&journal, [0u8; 512]).unwrap();
    assert_eq!(rows(&mut con, &sql), ["4"]);
    let mut bytes = vec![0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
    bytes.resize(512, 0);
    std::fs::write(&journal, bytes).unwrap();
    let message = error(&mut con, &sql);
    assert!(message.contains("unfinished transaction"), "{message}");
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn prepared_statement_sees_changes() {
    let directory = copies("prepared", &["wal.db", "wal.db-wal"]);
    let file = directory.join("wal.db");
    let mut con = connect();
    con.query(&format!("PREPARE q AS SELECT count(*) FROM {}", scan(&file, "t")))
        .unwrap();
    assert_eq!(rows(&mut con, "EXECUTE q"), ["3"]);
    std::fs::remove_file(directory.join("wal.db-wal")).unwrap();
    assert_eq!(rows(&mut con, "EXECUTE q"), ["2"]);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn files_that_are_damaged() {
    let directory = copies("damaged", &["large.db"]);
    let file = directory.join("large.db");
    let good = std::fs::read(&file).unwrap();
    let mut con = connect();
    let queries: Vec<String> = ["numbers", "long_values", "keyed"]
        .iter()
        .map(|table| format!("SELECT count(COLUMNS(*)) FROM {}", scan(&file, table)))
        .collect();
    // cut anywhere, or with bytes changed: an error or rows, but no crash and no endless loop
    let mut seed = 1u64;
    let mut next = |below: usize| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) as usize % below
    };
    for round in 0..60 {
        let mut bytes = good.clone();
        if round % 6 == 0 {
            bytes.truncate(next(good.len()));
        } else {
            for _ in 0..40 {
                // mostly the headers of pages, where it matters most
                let page = next(good.len() / 4096) * 4096;
                bytes[page + next(if round % 2 == 0 { 16 } else { 4096 })] = next(256) as u8;
            }
        }
        std::fs::write(&file, bytes).unwrap();
        for sql in &queries {
            let _ = con.query(sql);
        }
    }
    std::fs::write(&file, b"SQLite format 3\0").unwrap();
    let message = error(&mut con, &queries[0]);
    assert!(message.contains("is not a SQLite database"), "{message}");
    std::fs::remove_dir_all(directory).unwrap();
}

/// A SQLite database of pages of 512 bytes that says it has 2^32 - 1 of them. Its table `t(a)` starts on page 2, the first
/// of `pages`.
fn claims_many_pages(pages: &[Vec<u8>]) -> Vec<u8> {
    let mut first = vec![0u8; 512];
    first[..16].copy_from_slice(b"SQLite format 3\0");
    first[16..24].copy_from_slice(&[2, 0, 1, 1, 0, 64, 32, 32]);
    first[28..32].copy_from_slice(&u32::MAX.to_be_bytes());
    first[44..48].copy_from_slice(&4u32.to_be_bytes());
    first[56..60].copy_from_slice(&1u32.to_be_bytes());
    // one row of sqlite_schema: type, name, tbl_name, rootpage, sql
    let sql = "CREATE TABLE t(a TEXT)";
    let mut row = vec![6, 23, 15, 15, 1, 13 + 2 * sql.len() as u8];
    row.extend_from_slice(b"tablett\x02");
    row.extend_from_slice(sql.as_bytes());
    let cell = 512 - 2 - row.len();
    first[cell] = row.len() as u8;
    first[cell + 1] = 1;
    first[cell + 2..].copy_from_slice(&row);
    first[100..108].copy_from_slice(&[13, 0, 0, 0, 1, 0, 0, 0]);
    first[108..110].copy_from_slice(&(cell as u16).to_be_bytes());
    std::iter::once(&first).chain(pages).flatten().copied().collect()
}

#[test]
fn a_small_file_causes_no_endless_work() {
    let directory = copies("endless", &[]);
    let file = directory.join("small.db");
    let mut con = connect();
    let sql = format!("SELECT count(a) FROM {}", scan(&file, "t"));

    let mut empty = vec![0u8; 512];
    empty[0] = 13;
    std::fs::write(&file, claims_many_pages(&[empty.clone()])).unwrap();
    assert_eq!(rows(&mut con, &sql), ["0"]);

    // pages 2 to 9, each with the next one as a child 81 times, and page 10 without rows: 81^8 ways to it
    let inner = |child: u8| {
        let mut page = vec![0u8; 512];
        page[..12].copy_from_slice(&[5, 0, 0, 0, 80, 0, 0, 0, 0, 0, 0, child]);
        for index in 0..80 {
            page[12 + 2 * index..14 + 2 * index].copy_from_slice(&500u16.to_be_bytes());
        }
        page[500..505].copy_from_slice(&[0, 0, 0, child, 1]);
        page
    };
    let mut pages: Vec<Vec<u8>> = (3..=10).map(inner).collect();
    pages.push(empty);
    std::fs::write(&file, claims_many_pages(&pages)).unwrap();
    let message = error(&mut con, &sql);
    assert!(message.contains("form a circle"), "{message}");

    // two rows whose long value goes on on page 3, and from there on page 3 again: of some hundred GB, which the
    // claimed pages would have room for, and of a size that fits into the file once
    for size in [300_000_000_000u64, 1_400] {
        let varint = |value: u64| -> Vec<u8> {
            let groups = (1..9).find(|&n| value >> (7 * n) == 0).unwrap();
            (0..groups)
                .rev()
                .map(|n| (value >> (7 * n)) as u8 & 0x7f | if n == 0 { 0 } else { 0x80 })
                .collect()
        };
        let text = varint(13 + 2 * size);
        let mut record = vec![1 + text.len() as u8];
        record.extend(text);
        let whole = record.len() as u64 + size;
        let fitting = 39 + (whole - 39) % 508;
        record.resize(if fitting <= 477 { fitting } else { 39 } as usize, b'x');
        let mut cell = varint(whole);
        cell.push(1);
        cell.extend(record);
        cell.extend(3u32.to_be_bytes());
        let at = 512 - cell.len();
        let mut leaf = vec![0u8; 512];
        leaf[..8].copy_from_slice(&[13, 0, 0, 0, 2, 0, 0, 0]);
        leaf[8..10].copy_from_slice(&(at as u16).to_be_bytes());
        leaf[10..12].copy_from_slice(&(at as u16).to_be_bytes());
        leaf[at..].copy_from_slice(&cell);
        let mut more = vec![b'x'; 512];
        more[..4].copy_from_slice(&3u32.to_be_bytes());
        std::fs::write(&file, claims_many_pages(&[leaf, more])).unwrap();
        // the length needs the value itself
        let message = error(&mut con, &sql.replace("count(a)", "max(length(a))"));
        let expected = if size > 1_400 { "is cut off" } else { "share the pages" };
        assert!(message.contains(expected), "{size}: {message}");
    }
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn prepared_before_access_was_turned_off() {
    for allowed in [false, true] {
        let mut con = connect();
        let file = data("types.db");
        con.query(&format!("ATTACH '{}' AS s (TYPE sqlite)", file.display()))
            .unwrap();
        let from = scan(&file, "kinds");
        con.query(&format!("PREPARE scan AS SELECT count(*) FROM {from}"))
            .unwrap();
        con.query("PREPARE view AS SELECT count(*) FROM s.kinds").unwrap();
        for name in ["scan", "view"] {
            assert_eq!(rows(&mut con, &format!("EXECUTE {name}")), ["4"]);
        }
        let statement = con.prepare(&format!("SELECT count(*) FROM {from}")).unwrap();
        if allowed {
            con.query(&format!("SET allowed_paths = ['{}']", file.display()))
                .unwrap();
        }
        con.query("SET enable_external_access = false").unwrap();
        let mut results = vec![con.query("EXECUTE scan"), con.query("EXECUTE view")];
        results.push(con.execute(&statement, &[]));
        for result in results {
            match result {
                Ok(_) => assert!(allowed, "the file was read"),
                Err(error) => assert!(!allowed && error.to_string().contains("Permission"), "{error}"),
            }
        }
    }
}

#[test]
fn errors() {
    let mut con = connect();
    let message = error(&mut con, &format!("FROM {}", scan(&data("types.db"), "nothing")));
    assert!(
        message.contains("no table \"nothing\"") && message.contains("kinds"),
        "{message}"
    );
    error(&mut con, "FROM sqlite_scan('/no/such/file.db', 't')");
    error(&mut con, "ATTACH '/no/such/file.db' AS s (TYPE sqlite)");
    error(&mut con, "ATTACH ':memory:' AS s (TYPE sqlite)");
    error(&mut con, "ATTACH ':memory:' AS s (ALL_VARCHAR)");
}

#[test]
fn log_of_a_file_that_may_be_read() {
    // only the database is allowed: its log is read with it, never left out
    let directory = copies("allowed", &["wal.db", "wal.db-wal", "types.db"]);
    let file = directory.join("wal.db");
    let mut con = connect();
    con.query(&format!("SET allowed_paths = ['{}']", file.display()))
        .unwrap();
    con.query("SET enable_external_access = false").unwrap();
    let rows_of = |con: &mut Connection, from: &str| rows(con, &format!("SELECT count(*) FROM {from}"));
    assert_eq!(rows_of(&mut con, &scan(&file, "t")), ["3"]);
    con.query(&format!("ATTACH '{}' AS s", file.display())).unwrap();
    assert_eq!(rows_of(&mut con, "s.t"), ["3"]);
    let message = error(
        &mut con,
        &format!("FROM {}", scan(&directory.join("types.db"), "kinds")),
    );
    assert!(message.contains("Permission"), "{message}");
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn attached_before_access_was_turned_off() {
    let mut con = connect();
    con.query(&format!("ATTACH '{}' AS s", data("types.db").display()))
        .unwrap();
    con.query("SET enable_external_access = false").unwrap();
    // a view over a file reads it with each query, as one over a CSV file does
    for sql in ["FROM s.kinds", "DESCRIBE s.kinds", "DESCRIBE FROM s.kinds"] {
        let message = error(&mut con, sql);
        assert!(message.contains("Permission"), "{sql}: {message}");
    }

    // allowed_paths, which has to be set before access is turned off, keeps it readable
    let mut con = connect();
    let file = data("types.db");
    con.query(&format!("ATTACH '{}' AS s", file.display())).unwrap();
    con.query(&format!("SET allowed_paths = ['{}']", file.display()))
        .unwrap();
    con.query("SET enable_external_access = false").unwrap();
    assert_eq!(rows(&mut con, "SELECT count(*) FROM s.kinds"), ["4"]);
}

#[test]
fn files_that_may_not_be_read() {
    let mut con = connect();
    con.query("SET enable_external_access = false").unwrap();
    // one that is missing gives the same error, so that none tells which files there are
    for file in [data("types.db"), data("missing.db")] {
        let (from, path) = (scan(&file, "kinds"), file.display().to_string());
        for sql in [
            format!("FROM {from}"),
            format!("DESCRIBE FROM {from}"),
            format!("CREATE VIEW v AS FROM {from}"),
            format!("ATTACH '{path}' AS s"),
            format!("ATTACH '{path}' AS s (TYPE sqlite)"),
            format!("ATTACH '{path}' AS s (TYPE sqlite, ALL_VARCHAR, READ_ONLY)"),
            format!("ATTACH 'sqlite:{path}' AS s"),
        ] {
            let message = error(&mut con, &sql);
            let refused = format!("Permission Error: Cannot access file \"{path}\"");
            assert!(message.starts_with(&refused), "{sql}: {message}");
        }
    }
}
