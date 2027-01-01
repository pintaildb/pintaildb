//! Ctrl+C while a line typed at the prompt runs. The shell runs on a pseudo-terminal, and the test sends the signal the
//! terminal would send.
#![cfg(unix)]

mod terminal;

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Duration;

use terminal::Terminal;

/// Runs far longer than any test waits.
const ENDLESS: &str = "SELECT count(*) FROM range(3000000) a(i), range(3000000) b(j) WHERE (i * j) % 7 = 3;";
#[test]
fn ctrl_c_stops_the_query_and_the_shell_goes_on() {
    let mut terminal = Terminal::open("query");
    terminal.enter("CREATE TABLE kept AS SELECT 4711 AS n;");
    for _ in 0..2 {
        terminal.start(ENDLESS);
        terminal.ctrl_c();
        terminal.wait_for("Interrupted!");
        terminal.enter("SELECT n + 1 AS next FROM kept;");
        terminal.wait_for("4712");
    }
    terminal.quit();
}

#[test]
fn ctrl_c_held_down_stops_only_the_query() {
    let mut terminal = Terminal::open("held");
    terminal.start(ENDLESS);
    for _ in 0..5 {
        terminal.ctrl_c();
        std::thread::sleep(Duration::from_millis(1));
    }
    terminal.wait_for("Interrupted!");
    terminal.enter("SELECT 4000 + 711;");
    terminal.wait_for("4711");
    terminal.quit();
}

#[test]
fn a_third_ctrl_c_quits_a_shell_that_does_not_stop() {
    let mut terminal = Terminal::open("stuck");
    // nothing writes to the pipe, so opening it never ends
    nix::unistd::mkfifo(&terminal.folder.join("pipe"), nix::sys::stat::Mode::S_IRWXU).unwrap();
    terminal.start(".read pipe");
    terminal.ctrl_c();
    std::thread::sleep(Duration::from_millis(1200));
    terminal.ctrl_c();
    terminal.wait_for("Press Ctrl+C again to quit");
    terminal.ctrl_c();
    assert_eq!(terminal.shell.wait().unwrap().code(), Some(130));
}

#[test]
fn ctrl_c_in_a_transaction_leaves_what_was_committed() {
    let mut terminal = Terminal::open("transaction");
    terminal.enter("CREATE TABLE kept AS SELECT 4711 AS n;");
    terminal.enter("BEGIN;");
    terminal.enter("INSERT INTO kept VALUES (1);");
    terminal.start(ENDLESS);
    terminal.ctrl_c();
    terminal.wait_for("Interrupted!");
    terminal.enter("ROLLBACK;");
    terminal.enter("SELECT sum(n) + 1 AS next FROM kept;");
    terminal.wait_for("4712");
    terminal.quit();
}

#[test]
fn ctrl_c_ends_a_script() {
    use std::os::unix::process::ExitStatusExt;
    let file = std::env::temp_dir().join(format!("pintaildb-ctrl-c-script-{}.sql", std::process::id()));
    std::fs::write(&file, ENDLESS).unwrap();
    // `-c`, `-f` and a pipe
    for args in [vec!["-c", ENDLESS], vec!["-f", file.to_str().unwrap()], vec![]] {
        let mut shell = Command::new(env!("CARGO_BIN_EXE_pintaildb"))
            .arg("-no-init")
            .args(&args)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        // (kept open: the shell waits for more after the statement)
        let mut input = shell.stdin.take().unwrap();
        if args.is_empty() {
            input.write_all(format!("{ENDLESS}\n").as_bytes()).unwrap();
        }
        std::thread::sleep(Duration::from_secs(1));
        kill(Pid::from_raw(shell.id().cast_signed()), Signal::SIGINT).unwrap();
        assert_eq!(shell.wait().unwrap().signal(), Some(Signal::SIGINT as i32), "{args:?}");
    }
    std::fs::remove_file(file).unwrap();
}

#[test]
fn ctrl_c_at_the_prompt_drops_what_was_typed() {
    let mut terminal = Terminal::open("prompt");
    // the line editor reads the key itself
    terminal.wait_for_prompt();
    terminal.keys.write_all(b"\x03").unwrap();
    terminal.enter("SELECT 'dropped',");
    terminal.wait_for_prompt();
    terminal.keys.write_all(b"1\x03").unwrap();
    terminal.enter("SELECT 4000 + 711;");
    terminal.wait_for("4711");
    terminal.quit();
}

#[test]
fn ctrl_c_stops_the_rest_of_a_file() {
    let mut terminal = Terminal::open("file");
    let script = format!("{ENDLESS}\nSELECT 40 + 2 AS after_it;\n");
    std::fs::write(terminal.folder.join("script.sql"), script).unwrap();
    terminal.enter(".bail off");
    terminal.start(".read script.sql");
    terminal.ctrl_c();
    terminal.wait_for("Interrupted!");
    let between = terminal.enter("SELECT 4000 + 711;");
    terminal.wait_for("4711");
    assert!(!between.contains("after_it"), "{between}");
    terminal.quit();
}

#[test]
fn ctrl_c_stops_a_long_result() {
    let mut terminal = Terminal::open("result");
    terminal.enter(".pager off");
    terminal.enter(".mode list");
    terminal.enter("SELECT range AS counted FROM range(1000000);");
    terminal.wait_for("\n1000\r\n");
    terminal.ctrl_c();
    let printed = terminal.wait_for("the output is not complete");
    assert!(!printed.contains("999999"));
    terminal.enter("SELECT 4000 + 711;");
    terminal.wait_for("\n4711\r\n");
    terminal.quit();
}

#[test]
fn a_statement_is_in_the_history_as_soon_as_it_runs() {
    let mut terminal = Terminal::open("history");
    terminal.start(ENDLESS);
    terminal.shell.kill().unwrap();
    terminal.shell.wait().unwrap();
    assert!(terminal.history().contains(ENDLESS));
}
