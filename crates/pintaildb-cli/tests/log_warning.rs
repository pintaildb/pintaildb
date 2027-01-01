//! What the shell shows of a write-ahead log with a part that can't be read: a warning on standard error, and nothing
//! on standard output, which scripts read.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A database with 10 rows in its log, each of a commit; with `damaged`, that of the fourth row can't be read.
fn database(name: &str, damaged: bool) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("log_warning_{name}"));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../pintaildb/tests/fixtures/damaged_log");
    let mut log = std::fs::read(fixtures.join("v033.db.wal")).unwrap();
    if damaged {
        // the size of the entry that ends the fourth commit
        let size = 5u64.to_le_bytes();
        let mut ends = (0..log.len() - 8).filter(|&at| log[at..at + 8] == size);
        let end = ends.nth(3).unwrap();
        log[end..end + 8].fill(255);
    }
    std::fs::copy(fixtures.join("v033.db"), folder.join("shop.db")).unwrap();
    std::fs::write(folder.join("shop.db.wal"), log).unwrap();
    folder.join("shop.db")
}

/// What the shell prints to standard output and to standard error for `input`.
fn shell(database: Option<&Path>, input: &str) -> (String, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_pintaildb"))
        .args(["-no-init", "-csv", "-noheader"])
        .args(database)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (text(output.stdout), text(output.stderr))
}

fn check(shown: (String, String), rows: &str) {
    let (output, errors) = shown;
    assert_eq!(output, rows);
    assert!(
        errors.starts_with("WARNING: Part of the write-ahead log") && errors.contains("shop.db.wal.damaged\""),
        "{errors}"
    );
    assert_eq!(errors.lines().count(), 1, "{errors}");
}

#[test]
fn the_warning_goes_to_standard_error() {
    const COUNT: &str = "SELECT count(*) FROM t;\nSELECT 1;\n";
    let sound = database("sound", false);
    assert_eq!(shell(Some(&sound), COUNT), ("10\n1\n".into(), String::new()));
    let damaged = database("opened", true);
    check(shell(Some(&damaged), COUNT), "3\n1\n");
    assert_eq!(shell(Some(&damaged), COUNT), ("3\n1\n".into(), String::new()));
    let attached = database("attached", true);
    let attach = format!(
        "ATTACH '{}' AS s;\nSELECT count(*) FROM s.t;\nSELECT 1;\n",
        attached.display()
    );
    check(shell(None, &attach), "3\n1\n");
}
