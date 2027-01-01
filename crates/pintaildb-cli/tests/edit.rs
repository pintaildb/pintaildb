//! `.edit` and `.history` at the prompt.
#![cfg(unix)]

mod terminal;

use std::io::Write;
use std::process::{Command, Stdio};
use terminal::Terminal;

/// An editor that writes 41 as 42 and keeps what it was given in `opened`.
const EDITOR: &str = "sh -c 'cp \"$1\" opened; sed s/41/42/ opened > \"$1\"' editor";

fn opened(terminal: &Terminal) -> String {
    std::fs::read_to_string(terminal.folder.join("opened")).unwrap_or_default()
}

#[test]
fn the_edited_statement_comes_back_to_the_prompt() {
    let mut terminal = Terminal::open_with("edit", &[("PINTAILDB_EDITOR", EDITOR), ("EDITOR", "false")]);
    terminal.enter("SELECT 41 AS a;");
    terminal.enter(".edit");
    terminal.wait_for_prompt();
    terminal.wait_for("SELECT 42 AS a;");
    assert_eq!(opened(&terminal), "SELECT 41 AS a;\n");
    // it has not run yet
    assert!(!terminal.history().contains("42"));
    terminal.keys.write_all(b"\r").unwrap();
    terminal.wait_for("│    42 │");
    // the statement typed so far
    terminal.enter("SELECT 41");
    terminal.enter("AS b, 7");
    terminal.enter("\\e");
    terminal.wait_for_prompt();
    terminal.wait_for("AS b, 7");
    assert_eq!(opened(&terminal), "SELECT 41\nAS b, 7\n");
    terminal.keys.write_all(b";\r").unwrap();
    terminal.wait_for("│    42 │     7 │");
    // an entry of the history
    terminal.enter(".edit 1");
    terminal.wait_for_prompt();
    terminal.wait_for("AS a;");
    assert_eq!(opened(&terminal), "SELECT 41 AS a;\n");
    terminal.keys.write_all(b"\r").unwrap();
    terminal.quit();
}

#[test]
fn a_failed_editor_changes_nothing() {
    let mut terminal = Terminal::open_with("edit-fail", &[("PINTAILDB_EDITOR", "false")]);
    terminal.enter("SELECT 40");
    terminal.enter(".edit");
    let shown = terminal.enter("+ 2 AS a;");
    assert!(shown.contains("stays as it was"), "{shown}");
    terminal.wait_for("│    42 │");
    terminal.enter(".edit 99");
    terminal.wait_for("no entry 99");
    terminal.quit();
    let mut terminal = Terminal::open_with("edit-none", &[("PINTAILDB_EDITOR", "no-such-editor")]);
    terminal.enter("SELECT 1;");
    terminal.enter(".edit");
    terminal.wait_for("Could not start the editor");
    terminal.enter(".safe_mode");
    terminal.enter(".edit");
    terminal.wait_for("-safe mode");
    terminal.quit();
}

#[test]
fn the_history_is_listed_with_numbers() {
    let mut terminal = Terminal::open("history");
    terminal.enter("SELECT 1 AS a;");
    terminal.enter("SELECT 2");
    terminal.enter("AS b;");
    terminal.enter(".history");
    terminal.wait_for("    1  SELECT 1 AS a;\r\n    2  SELECT 2\r\n       AS b;\r\n    3  .history\r\n");
    terminal.enter(".history 1");
    let shown = terminal.enter(".history x");
    assert!(
        shown.contains("    4  .history 1") && !shown.contains("    3  "),
        "{shown}"
    );
    terminal.wait_for("Usage: '.history ?N?'");
    terminal.quit();
}

#[test]
fn a_script_has_neither() {
    let mut shell = Command::new(env!("CARGO_BIN_EXE_pintaildb"))
        .args(["-no-init", "-batch"])
        .env("PINTAILDB_EDITOR", "touch started")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    shell.stdin.take().unwrap().write_all(b".edit\n.history\n").unwrap();
    let output = shell.wait_with_output().unwrap();
    let errors = String::from_utf8_lossy(&output.stderr);
    assert_eq!(errors.matches("only at the prompt").count(), 2, "{errors}");
}
