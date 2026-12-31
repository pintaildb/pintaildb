//! The line with the rows and the time after a statement typed at the prompt.
#![cfg(unix)]

mod terminal;

use std::process::Command;
use terminal::Terminal;

/// Whether a line of `shown` is `what` and then a time.
fn says(shown: &str, what: &str) -> bool {
    shown.lines().any(|line| {
        line.strip_prefix(what)
            .and_then(|rest| rest.strip_prefix(" in "))
            .is_some_and(|time| time.starts_with(|c: char| c.is_ascii_digit()) && time.trim_end().ends_with('s'))
    })
}

#[test]
fn each_statement_says_what_it_did() {
    let mut terminal = Terminal::open("status");
    for (line, what) in [
        ("CREATE TABLE t(i INT);", "Done"),
        ("INSERT INTO t FROM range(5);", "5 rows inserted"),
        ("UPDATE t SET i = 1 WHERE i = 2;", "1 row updated"),
        ("FROM t;", "5 rows"),
        ("COPY t TO 't.csv';", "5 rows copied"),
        ("DELETE FROM t;", "5 rows deleted"),
        ("CREATE TABLE u AS FROM range(7);", "7 rows inserted"),
        ("PREPARE p AS INSERT INTO t VALUES (1);", "Done"),
        ("EXECUTE p;", "1 row changed"),
        ("INSERT INTO t VALUES (2) RETURNING i;", "1 row"),
        ("EXPLAIN FROM t;", "Done"),
    ] {
        let shown = terminal.shown_by(line);
        assert!(says(&shown, what), "{line}: {shown}");
    }
    let both = terminal.shown_by("SELECT 1; FROM u;");
    assert!(says(&both, "1 row") && says(&both, "7 rows"), "{both}");
    let failed = terminal.shown_by("SELECT nothing;");
    assert!(!failed.contains(" ms"), "{failed}");
    terminal.quit();
}

#[test]
fn it_can_be_turned_off_and_stays_out_of_other_formats() {
    let mut terminal = Terminal::open("status-off");
    // the result alone, to copy it; what gives no rows is not in the way
    terminal.shown_by(".mode csv");
    let csv = terminal.shown_by("SELECT 1 AS a;");
    assert!(csv.contains('1') && !csv.contains(" ms"), "{csv}");
    let created = terminal.shown_by("CREATE TABLE t(i INT);");
    assert!(says(&created, "Done"), "{created}");
    terminal.shown_by(".mode duckbox");
    terminal.shown_by(".timer on");
    let timed = terminal.shown_by("SELECT 1;");
    assert!(timed.contains("Run Time (s)") && !says(&timed, "1 row"), "{timed}");
    terminal.shown_by(".timer off");
    // a file gets the result only
    terminal.shown_by(".once out.txt");
    terminal.shown_by("SELECT 1;");
    let file = std::fs::read_to_string(terminal.folder.join("out.txt")).unwrap();
    assert!(file.contains('1') && !file.contains(" ms"), "{file}");
    std::fs::write(terminal.folder.join("run.sql"), "INSERT INTO t VALUES (1);").unwrap();
    let read = terminal.shown_by(".read run.sql");
    assert!(!read.contains("inserted"), "{read}");
    terminal.shown_by(".status off");
    let off = terminal.shown_by("INSERT INTO t VALUES (1);");
    assert!(!off.contains("inserted"), "{off}");
    terminal.quit();
}

#[test]
fn a_program_gets_no_such_line() {
    let output = Command::new(env!("CARGO_BIN_EXE_pintaildb"))
        .args(["-no-init", "-c", "CREATE TABLE t(i INT); INSERT INTO t VALUES (1);"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");
}
