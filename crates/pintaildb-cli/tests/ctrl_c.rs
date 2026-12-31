//! Ctrl+C while a line typed at the prompt runs. The shell runs on a pseudo-terminal, and the test sends the signal the
//! terminal would send.
#![cfg(unix)]

use nix::pty::openpty;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use std::fs::File;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Runs far longer than any test waits.
const ENDLESS: &str = "SELECT count(*) FROM range(3000000) a(i), range(3000000) b(j) WHERE (i * j) % 7 = 3;";
const PATIENCE: Duration = Duration::from_secs(30);

struct Terminal {
    shell: Child,
    keys: File,
    shown: Arc<Mutex<String>>,
    /// how much of `shown` was waited for
    seen: usize,
    folder: PathBuf,
}

impl Terminal {
    fn open(name: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("pintaildb-ctrl-c-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let pty = openpty(None, None).unwrap();
        let screen = File::from(pty.slave);
        let shell = Command::new(env!("CARGO_BIN_EXE_pintaildb"))
            .args(["-no-init"])
            .env("TERM", "xterm")
            .env("NO_COLOR", "1")
            .env("PINTAILDB_HISTORY", folder.join("history"))
            .current_dir(&folder)
            .stdin(screen.try_clone().unwrap())
            .stdout(screen.try_clone().unwrap())
            .stderr(screen)
            .spawn()
            .unwrap();
        let keys = File::from(pty.master);
        let shown = Arc::new(Mutex::new(String::new()));
        let (mut output, text) = (keys.try_clone().unwrap(), shown.clone());
        std::thread::spawn(move || {
            let mut buffer = [0; 4096];
            while let Ok(read @ 1..) = output.read(&mut buffer) {
                text.lock().unwrap().push_str(&String::from_utf8_lossy(&buffer[..read]));
                // a slow terminal: a long result is still being printed when Ctrl+C comes
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let mut terminal = Self {
            shell,
            keys,
            shown,
            seen: 0,
            folder,
        };
        terminal.wait_for("usage hints");
        terminal
    }

    /// Waits until `text` is shown after what was waited for before; gives what came up to it.
    fn wait_for(&mut self, text: &str) -> String {
        let start = Instant::now();
        loop {
            {
                let shown = self.shown.lock().unwrap();
                let rest = &shown[self.seen..];
                if let Some(at) = rest.find(text) {
                    let part = rest[..at + text.len()].to_string();
                    self.seen += part.len();
                    return part;
                }
                if start.elapsed() > PATIENCE {
                    let end: String = rest.chars().rev().take(500).collect();
                    panic!("no {text:?}; the end: {:?}", end.chars().rev().collect::<String>());
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Waits for the next prompt, which drops the keys typed before it; gives what was shown up to it.
    fn wait_for_prompt(&mut self) -> String {
        // the line editor turns bracketed paste on once it reads keys
        self.wait_for("\u{1b}[?2004h")
    }

    /// Types `line` at the next prompt; gives what was shown up to that prompt.
    fn enter(&mut self, line: &str) -> String {
        let shown = self.wait_for_prompt();
        self.keys.write_all(format!("{line}\r").as_bytes()).unwrap();
        shown
    }

    /// Enters `line`, and gives it time to run once the history has it.
    fn start(&mut self, line: &str) {
        self.enter(line);
        let start = Instant::now();
        while !self.history().contains(line) {
            assert!(start.elapsed() < PATIENCE, "{line} did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(300));
    }

    fn history(&self) -> String {
        std::fs::read_to_string(self.folder.join("history")).unwrap_or_default()
    }

    fn ctrl_c(&self) {
        kill(Pid::from_raw(self.shell.id().cast_signed()), Signal::SIGINT).unwrap();
    }

    fn quit(mut self) {
        self.enter(".quit");
        self.shell.wait().unwrap();
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.shell.kill();
        let _ = self.shell.wait();
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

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
