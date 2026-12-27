//! Damaged files whose checksums are right all the same: what can't be is an error that says so, rather than a panic,
//! a wrong value or rows that are left out. The files are in `fixtures/damaged`.

use pintaildb::{Connection, Database};
use std::io::Read;
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/damaged")
        .join(name)
}

fn unpack(name: &str, target: &Path) {
    let packed = std::fs::File::open(fixture(&format!("{name}.gz"))).unwrap();
    let mut bytes = Vec::new();
    flate2::read::GzDecoder::new(packed).read_to_end(&mut bytes).unwrap();
    std::fs::write(target, bytes).unwrap();
}

/// The database `name`, with the log `log`, as a file of its own.
fn unpacked(name: &str, log: Option<&str>) -> PathBuf {
    let folder = std::env::temp_dir().join(format!(
        "pintaildb_damaged_{name}_{}_{}",
        log.unwrap_or("none"),
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("damaged.db");
    unpack(&format!("{name}.db"), &path);
    if let Some(log) = log {
        unpack(&format!("{log}.db.wal"), &folder.join("damaged.db.wal"));
    }
    path
}

fn open(name: &str) -> Connection {
    Database::open(unpacked(name, None), true).unwrap().connect().unwrap()
}

fn rows(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| result.try_value(0, row).unwrap().try_to_string().unwrap())
        .collect::<Vec<_>>()
        .join(", ")
}

fn fails(connection: &mut Connection, sql: &str, message: &str) {
    let error = connection.query(sql).err().unwrap_or_else(|| panic!("{sql} succeeded"));
    assert!(error.to_string().contains(message), "{sql}: {error}");
}

fn refused(name: &str, log: &str, message: &str) {
    let error = Database::open(unpacked(name, Some(log)), false)
        .err()
        .unwrap_or_else(|| panic!("{log} opened"));
    assert!(error.to_string().contains(message), "{log}: {error}");
}

#[test]
fn an_enum_that_is_no_value_of_its_type() {
    let mut c = open("enum_corrupt_nested_value");
    for (sql, number) in [
        ("SELECT s FROM t0", 86),
        ("SELECT s.e FROM t0", 86),
        ("SELECT l FROM t0", 200),
        ("SELECT ar FROM t0", 99),
        ("SELECT m FROM t0", 77),
        // a row fetched through the index
        ("SELECT m FROM t2 WHERE id = 5", 86),
        ("SELECT max(m) FROM t2", 86),
    ] {
        let message = format!("ENUM value {number} is out of range for an ENUM type with 3 values");
        fails(&mut c, sql, &message);
    }
    // what is under a NULL is no value
    assert_eq!(rows(&mut c, "SELECT count(s) FROM t1"), "15");
    assert_eq!(rows(&mut c, "SELECT s FROM t1 WHERE id = 12"), "NULL");
}

#[test]
fn a_union_with_a_tag_of_no_member() {
    let mut c = open("union_tag_out_of_range");
    let message = "UNION tag 7 is out of range for a UNION with 2 members";
    fails(&mut c, "SELECT u::VARCHAR FROM t0", message);
    fails(&mut c, "SELECT union_tag(u) FROM t0", message);
    fails(
        &mut c,
        "SELECT u::UNION(n INTEGER, s VARCHAR, d DOUBLE) FROM t0",
        message,
    );
}

#[test]
fn a_variant_with_an_impossible_decimal() {
    let mut c = open("variant_decimal_corrupt_scale");
    let message = "Variant DECIMAL value has an invalid width (9) and scale (120)";
    fails(&mut c, "SELECT v::VARCHAR FROM t WHERE id = 1", message);
    fails(&mut c, "SELECT v::DOUBLE FROM t WHERE id = 1", message);
    // the rows around it are fine
    assert_eq!(
        rows(&mut c, "SELECT v::VARCHAR FROM t WHERE id IN (2, 3) ORDER BY id"),
        "hello world, a string, 123456.789"
    );
}

/// The file has two blocks. Taking the log's word for more filled the memory with a list of the free ones between.
#[test]
fn a_log_whose_rows_are_in_no_block_of_the_file() {
    for (log, block) in [("out_of_range", 1i64 << 40), ("negative", -5)] {
        refused(
            "wal_row_group_block_id",
            &format!("wal_row_group_block_id_{log}"),
            &format!("block id {block} of a row group is outside of the 2 blocks of the database file"),
        );
    }
}

#[test]
fn a_log_that_alters_a_column_to_no_type() {
    refused(
        "wal_alter_type",
        "wal_alter_type_invalid_target",
        "alter type entry with a type that no column can have",
    );
}

/// A committed change that can't be read is not what a crash leaves: opening the file without it loses it for good.
#[test]
fn a_committed_change_that_cannot_be_read() {
    refused(
        "wal_unreadable_entry",
        "wal_unreadable_entry_scan",
        "Failure while replaying WAL file",
    );
    // where no commit follows, the change was never made
    let path = unpacked("wal_unreadable_entry", Some("wal_unreadable_entry_uncommitted"));
    let mut c = Database::open(path, false).unwrap().connect().unwrap();
    assert_eq!(rows(&mut c, "SELECT i FROM keep ORDER BY i"), "1, 2, 3");
}
