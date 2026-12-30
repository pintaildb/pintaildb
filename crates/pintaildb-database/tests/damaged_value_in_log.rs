//! A VARIANT in the write-ahead log that can't be read, under a checksum that is right: the database opens, with every
//! row, and can only be read. Writes and CHECKPOINT say why, and what can be read can be copied to a new database.

use pintaildb_core::storage::checksum::checksum;
use pintaildb_database::{ClientContext, DatabaseInstance};
use std::path::{Path, PathBuf};

fn file(name: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("damaged_value_in_log_{name}.db"));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(log_of(&path));
    path
}

fn log_of(path: &Path) -> PathBuf {
    path.with_extension("db.wal")
}

fn open(path: &Path) -> ClientContext {
    ClientContext::new(DatabaseInstance::open_file(path, false).unwrap())
}

fn run(connection: &mut ClientContext, sql: &str) {
    connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
}

fn value(connection: &mut ClientContext, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    result.value(0, 0).try_to_string().unwrap()
}

fn error(connection: &mut ClientContext, sql: &str) -> String {
    match connection.query(sql) {
        Ok(_) => panic!("{sql} should fail"),
        Err(error) => error.to_string(),
    }
}

/// The word of eight bytes at `at`.
fn word(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

/// The log with a byte of the type of the value that has `marker` made an unknown type. An entry of the log is its
/// size, its checksum and its bytes.
fn damaged(log: &[u8], marker: &[u8], try_open: impl Fn(&[u8]) -> bool) -> Vec<u8> {
    let at = log.windows(marker.len()).position(|bytes| bytes == marker).unwrap();
    let start = (0..at)
        .find(|&start| {
            let size = word(log, start) as usize;
            let end = start.saturating_add(16).saturating_add(size);
            start + 16 <= at && end > at && end <= log.len() && word(log, start + 8) == checksum(&log[start + 16..end])
        })
        .unwrap();
    let end = start + 16 + word(log, start) as usize;
    // which byte it is depends on the layout, so each is tried from the text backwards
    (start + 16..at)
        .rev()
        .map(|byte| {
            let mut changed = log.to_vec();
            changed[byte] = 255;
            let sum = checksum(&changed[start + 16..end]);
            changed[start + 8..start + 16].copy_from_slice(&sum.to_le_bytes());
            changed
        })
        .find(|changed| try_open(changed))
        .expect("a byte that makes the value unreadable")
}

/// A database of table `t` with 103 rows, of which that of id 1001 can't be read, and of table `u` with 3.
fn damaged_database(name: &str) -> PathBuf {
    let path = file(name);
    let mut connection = open(&path);
    run(
        &mut connection,
        "SET wal_autocheckpoint = '1GB'; PRAGMA disable_checkpoint_on_shutdown; CREATE TABLE u(a INTEGER); CREATE TABLE \
         t AS SELECT i AS id, {'n': i}::VARIANT AS v FROM range(100) r(i); CHECKPOINT; INSERT INTO u VALUES (1), (2)",
    );
    run(
        &mut connection,
        r#"INSERT INTO t VALUES (1000, [1]::VARIANT), (1001, '[["DAMAGED", 5], [6]]'::JSON::VARIANT),
           (1002, 'fine'::VARIANT); INSERT INTO u VALUES (3)"#,
    );
    drop(connection);
    let database = std::fs::read(&path).unwrap();
    let log = std::fs::read(log_of(&path)).unwrap();
    let put = |log: &[u8]| {
        std::fs::write(&path, &database).unwrap();
        std::fs::write(log_of(&path), log).unwrap();
    };
    let log = damaged(&log, b"DAMAGED", |log| {
        put(log);
        let Ok(database) = DatabaseInstance::open_file(&path, true) else {
            return false;
        };
        let mut connection = ClientContext::new(database);
        let counts = connection
            .query("SELECT count(*) FROM t")
            .is_ok_and(|result| result.value(0, 0).try_to_string().unwrap() == "103");
        counts
            && connection.query("SELECT v::VARCHAR FROM t WHERE id = 1001").is_err()
            && connection.query("SELECT v::VARCHAR FROM t WHERE id <> 1001").is_ok()
    });
    put(&log);
    path
}

#[test]
fn writes_say_why_the_database_can_only_be_read() {
    let path = damaged_database("reason");
    let mut sizes = Vec::new();
    for _ in 0..3 {
        let log = std::fs::read(log_of(&path)).unwrap();
        let mut connection = open(&path);
        for sql in [
            "INSERT INTO u VALUES (4)",
            "UPDATE t SET id = 5 WHERE id = 1002",
            "DELETE FROM t WHERE id = 1001",
            "CHECKPOINT",
            "FORCE CHECKPOINT",
        ] {
            let message = error(&mut connection, sql);
            assert!(message.contains("This database can only be read"), "{sql}: {message}");
            assert!(message.contains("Original error: \"Table \"t\": "), "{sql}: {message}");
            assert!(!message.contains("v2.0.0"), "{sql}: {message}");
        }
        assert_eq!(value(&mut connection, "SELECT count(*) FROM t"), "103");
        assert_eq!(value(&mut connection, "SELECT sum(a) FROM u"), "6");
        drop(connection);
        // the log keeps all it had; opening it adds the mark of the checkpoint that was tried, once
        assert!(std::fs::read(log_of(&path)).unwrap().starts_with(&log));
        sizes.push(std::fs::metadata(log_of(&path)).unwrap().len());
    }
    assert_eq!(sizes[1..], [sizes[0]; 2]);
}

/// The way out, as the documentation has it.
#[test]
fn what_can_be_read_is_copied_to_a_new_database() {
    let path = damaged_database("copied");
    let new = file("copied_to");
    let mut connection = open(&path);
    run(&mut connection, &format!("ATTACH '{}' AS new", new.display()));
    run(&mut connection, "CREATE TABLE new.u AS FROM u");
    // which row it is
    assert_eq!(
        value(
            &mut connection,
            "SELECT id FROM t WHERE v IS NOT NULL AND TRY(v::VARCHAR) IS NULL"
        ),
        "1001"
    );
    // a filter on another column leaves the value alone
    run(&mut connection, "CREATE TABLE new.t AS FROM t WHERE id <> 1001");
    run(&mut connection, "DETACH new");
    drop(connection);
    let mut connection = open(&new);
    assert_eq!(value(&mut connection, "SELECT count(v::VARCHAR) FROM t"), "102");
    assert_eq!(value(&mut connection, "SELECT sum(a) FROM u"), "6");
    run(&mut connection, "INSERT INTO t VALUES (1001, 7::VARIANT); CHECKPOINT");
}

/// A file with an index of an extension keeps its reason.
#[test]
fn a_file_with_an_index_of_an_extension_keeps_its_reason() {
    const BLOCKS: usize = 3 * 4096;
    const BLOCK_SIZE: usize = 262_144;
    let path = file("foreign_index");
    let mut connection = open(&path);
    run(
        &mut connection,
        "CREATE TABLE t AS SELECT 1 AS i; CREATE INDEX x ON t(i); CHECKPOINT",
    );
    drop(connection);
    // the type of the index, in the catalog, made one that no extension here has
    let mut bytes = std::fs::read(&path).unwrap();
    let found: Vec<usize> = (0..bytes.len() - 4)
        .filter(|&at| &bytes[at..at + 4] == b"\x03ART")
        .collect();
    assert!(!found.is_empty());
    for at in found {
        bytes[at + 1..at + 4].copy_from_slice(b"XYZ");
        let block = BLOCKS + (at - BLOCKS) / BLOCK_SIZE * BLOCK_SIZE;
        let sum = checksum(&bytes[block + 8..block + BLOCK_SIZE]);
        bytes[block..block + 8].copy_from_slice(&sum.to_le_bytes());
    }
    std::fs::write(&path, bytes).unwrap();
    let mut connection = open(&path);
    assert_eq!(value(&mut connection, "SELECT i FROM t"), "1");
    let message = error(&mut connection, "INSERT INTO t VALUES (2)");
    assert!(message.contains("or it has an index of an extension"), "{message}");
}

/// The log of the new database refuses the damaged value: that database is closed with what it had before, and the one
/// it is copied from goes on.
#[test]
fn a_copy_with_the_damaged_value_is_not_saved() {
    let path = damaged_database("copied_whole");
    for sql in ["CREATE TABLE new.t AS FROM t", "INSERT INTO new.e FROM t"] {
        let new = file("copied_whole_to");
        let attach = format!("ATTACH '{}' AS new", new.display());
        let mut connection = open(&path);
        run(&mut connection, &attach);
        run(
            &mut connection,
            "CREATE TABLE new.u AS FROM u; CREATE TABLE new.e(id BIGINT, v VARIANT)",
        );
        let message = error(&mut connection, sql);
        assert!(message.contains("This change is not confirmed"), "{sql}: {message}");
        for later in [
            "FROM new.u",
            "INSERT INTO new.u VALUES (9)",
            "CREATE TABLE new.w(i INTEGER)",
        ] {
            let message = error(&mut connection, later);
            assert!(message.contains("invalidated"), "{sql}, {later}: {message}");
        }
        assert_eq!(value(&mut connection, "SELECT sum(a) FROM u"), "6");
        run(&mut connection, "DETACH new");
        run(&mut connection, &attach);
        assert_eq!(value(&mut connection, "SELECT sum(a) FROM new.u"), "6");
        assert_eq!(value(&mut connection, "SELECT count(*) FROM new.e"), "0");
        run(&mut connection, "INSERT INTO new.e FROM t WHERE id <> 1001; DETACH new");
        let mut connection = open(&new);
        assert_eq!(value(&mut connection, "SELECT count(v::VARCHAR) FROM e"), "102");
        assert_eq!(
            value(
                &mut connection,
                "SELECT string_agg(table_name, ',' ORDER BY table_name) FROM pintaildb_tables()"
            ),
            "e,u"
        );
    }
}
