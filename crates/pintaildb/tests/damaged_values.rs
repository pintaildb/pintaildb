//! Damaged logs whose checksums are right all the same: a committed change that can't be read is an error that says so,
//! rather than rows that are left out. The files are in `fixtures/damaged`. What a crash leaves of a log is not damage.

mod common;

use pintaildb::{Connection, Database};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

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

/// The database `name`, with the log `log`, as a file of its own: tests run side by side, and a file is open once.
fn unpacked(name: &str, log: Option<&str>) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let folder = std::env::temp_dir().join(format!(
        "pintaildb_damaged_{name}_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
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

fn rows(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| result.try_value(0, row).unwrap().try_to_string().unwrap())
        .collect::<Vec<_>>()
        .join(", ")
}

fn refused(name: &str, log: &str, message: &str) {
    let error = Database::open(unpacked(name, Some(log)), false)
        .err()
        .unwrap_or_else(|| panic!("{log} opened"));
    assert!(error.to_string().contains(message), "{log}: {error}");
}

/// A committed change that can't be read is not what a crash leaves: opening the file without it loses it for good.
#[test]
fn a_committed_change_that_cannot_be_read() {
    refused(
        "wal_unreadable_entry",
        "wal_unreadable_entry_scan",
        "Failure while replaying WAL file",
    );
    refused(
        "wal_unreadable_entry",
        "wal_unreadable_entry_scan",
        "a committed change that this version cannot read, but a newer version may be able to",
    );
    // where no commit follows, the change was never made
    let path = unpacked("wal_unreadable_entry", Some("wal_unreadable_entry_uncommitted"));
    let mut c = Database::open(path, false).unwrap().connect().unwrap();
    assert_eq!(rows(&mut c, "SELECT i FROM keep ORDER BY i"), "1, 2, 3");
}

#[test]
fn a_refused_file_and_its_log_stay_as_they_are() {
    let path = unpacked("wal_unreadable_entry", Some("wal_unreadable_entry_scan"));
    let log = path.with_extension("db.wal");
    let read = || (std::fs::read(&path).unwrap(), std::fs::read(&log).unwrap());
    let before = read();
    for read_only in [false, true, false] {
        let error = Database::open(&path, read_only).err().unwrap();
        assert!(error.to_string().contains("committed change"), "{error}");
        assert!(read() == before);
    }
    // attached, the other databases stay usable
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    for options in ["", " (READ_ONLY)", ""] {
        let error = c
            .query(&format!("ATTACH '{}' AS damaged{options}", path.display()))
            .err()
            .unwrap();
        assert!(error.to_string().contains("committed change"), "{error}");
        assert!(read() == before);
        assert_eq!(
            rows(
                &mut c,
                "SELECT count(*) FROM pintaildb_databases() WHERE database_name = 'damaged'"
            ),
            "0"
        );
    }
    assert!(read() == before);
    let mut names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, ["damaged.db", "damaged.db.wal"]);
    // the same program opens it once its log can be read
    unpack("wal_unreadable_entry_uncommitted.db.wal", &log);
    rows(&mut c, &format!("ATTACH '{}' AS damaged", path.display()));
    assert_eq!(rows(&mut c, "SELECT i FROM damaged.keep ORDER BY i"), "1, 2, 3");
}

/// The log of a process that ended without a checkpoint, cut off at each byte of its last transaction: the rows are
/// those of the transactions before it, and new ones can be added.
#[test]
fn a_log_that_a_crash_cut_off_opens_at_every_byte() {
    for options in [
        "STORAGE_VERSION 'v1.0.0'",
        "STORAGE_VERSION 'v2.0.0'",
        "STORAGE_VERSION 'v2.0.0', ENCRYPTION_KEY 'abc'",
    ] {
        let folder = common::directory("pintaildb-cut-");
        let (file, log) = (folder.join("cut.db"), folder.join("cut.db.wal"));
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_file(&log);
        let attach = format!("ATTACH '{}' AS cut ({options})", file.display());
        let open = || {
            let mut c = Database::open_in_memory().unwrap().connect().unwrap();
            for sql in ["PRAGMA disable_checkpoint_on_shutdown", &attach, "USE cut"] {
                c.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
            }
            c
        };
        let mut c = open();
        rows(&mut c, "CREATE TABLE t(i INTEGER, s VARCHAR, l INTEGER[])");
        rows(&mut c, "CHECKPOINT");
        rows(&mut c, "INSERT INTO t VALUES (1, 'one', [1]), (2, 'two', [])");
        let committed = std::fs::metadata(&log).unwrap().len() as usize;
        for sql in [
            "BEGIN",
            "INSERT INTO t VALUES (3, 'three', [3, 3])",
            "UPDATE t SET s = 'uno' WHERE i = 1",
            "DELETE FROM t WHERE i = 2",
            "CREATE VIEW v AS SELECT i FROM t",
            "COMMIT",
        ] {
            rows(&mut c, sql);
        }
        drop(c);
        let whole = std::fs::read(&log).unwrap();
        let database = std::fs::read(&file).unwrap();
        assert!(committed < whole.len(), "{options}");
        for end in committed..=whole.len() {
            std::fs::write(&file, &database).unwrap();
            std::fs::write(&log, &whole[..end]).unwrap();
            let expected = if end == whole.len() {
                "1 uno, 3 three"
            } else {
                "1 one, 2 two"
            };
            let all = "SELECT i || ' ' || s FROM t ORDER BY i";
            let mut c = open();
            assert_eq!(rows(&mut c, all), expected, "{options}, {end} of {} bytes", whole.len());
            // now and then also with a transaction after it, as each is a sync
            if end % 16 == 0 || end == whole.len() {
                rows(&mut c, "INSERT INTO t VALUES (9, 'nine', NULL)");
                drop(c);
                let expected = format!("{expected}, 9 nine");
                assert_eq!(rows(&mut open(), all), expected, "{options}, {end} bytes and more");
            }
        }
    }
}
