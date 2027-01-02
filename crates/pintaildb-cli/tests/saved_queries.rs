//! `.save` and `.run`.
#![cfg(unix)]

mod terminal;

use std::process::{Command, Output};
use terminal::Terminal;

/// Runs the shell with these arguments and the saved queries of `folder`.
fn shell(folder: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pintaildb"))
        .args(["-no-init", "-csv", "-noheader"])
        .args(args)
        .env("PINTAILDB_QUERIES", folder)
        .output()
        .unwrap()
}

#[test]
fn a_statement_is_saved_and_runs_again() {
    let mut terminal = Terminal::open_with("saved", &[("PINTAILDB_QUERIES", "queries")]);
    terminal.enter(".save early");
    terminal.wait_for("no statement to save yet");
    terminal.enter("CREATE TABLE t AS SELECT 4711 AS n;");
    terminal.enter("SELECT n + 1 AS next FROM t;");
    terminal.enter(".mode duckbox");
    // the last statement, not the dot command after it
    terminal.enter(".save Next");
    terminal.wait_for("Saved Next: SELECT n + 1 AS next FROM t;");
    terminal.enter("UPDATE t SET n = 41;");
    terminal.enter(".save next");
    terminal.wait_for("already");
    terminal.enter(".run next");
    terminal.wait_for("│    42 │");
    // the line after a typed statement
    terminal.wait_for("1 row in ");
    terminal.enter(".run");
    terminal.wait_for("next  SELECT n + 1 AS next FROM t;");
    // Tab takes the only name that fits
    terminal.enter(".run ne\t");
    terminal.wait_for("│    42 │");
    // a script runs it too, and the exit code tells how that went
    let folder = terminal.folder.join("queries");
    let output = shell(&folder, &["-c", "CREATE TABLE t AS SELECT 6 AS n", "-c", ".run next"]);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "7\n");
    assert!(output.status.success());
    for args in [[".run nothing"], [".save x"]] {
        assert_eq!(shell(&folder, &["-c", args[0]]).status.code(), Some(1), "{args:?}");
    }
    let output = shell(&folder, &["-safe", "-c", ".run next"]);
    assert!(String::from_utf8_lossy(&output.stderr).contains("-safe mode"));
    terminal.enter(".save --delete next");
    terminal.wait_for("Deleted next");
    terminal.enter(".run next");
    terminal.wait_for("no saved query \"next\"");
    terminal.quit();
}
