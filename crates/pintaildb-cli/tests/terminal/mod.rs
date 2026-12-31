//! The shell on a pseudo-terminal of 80 by 24, for tests that type into it.
#![allow(dead_code, reason = "each test program uses a part")]

use nix::pty::openpty;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use std::fs::File;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const PATIENCE: Duration = Duration::from_secs(30);

/// What the line editor sends once it reads keys: it turns bracketed paste on.
const PROMPT: &str = "\u{1b}[?2004h";

pub struct Terminal {
    pub shell: Child,
    pub keys: File,
    pub shown: Arc<Mutex<String>>,
    /// how much of `shown` was waited for
    seen: usize,
    pub folder: PathBuf,
}

impl Terminal {
    pub fn open(name: &str) -> Self {
        Self::open_with(name, &[])
    }

    /// [`Self::open`] with these environment variables.
    pub fn open_with(name: &str, environment: &[(&str, &str)]) -> Self {
        let folder = std::env::temp_dir().join(format!("pintaildb-terminal-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let size = nix::pty::Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let pty = openpty(Some(&size), None).unwrap();
        let screen = File::from(pty.slave);
        let shell = Command::new(env!("CARGO_BIN_EXE_pintaildb"))
            .args(["-no-init"])
            .env("TERM", "xterm")
            .env("NO_COLOR", "1")
            .env_remove("PAGER")
            .env_remove("PINTAILDB_PAGER")
            .envs(environment.iter().copied())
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
    pub fn wait_for(&mut self, text: &str) -> String {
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
    pub fn wait_for_prompt(&mut self) -> String {
        self.wait_for(PROMPT)
    }

    /// Types `line` at the next prompt; gives what was shown up to that prompt.
    pub fn enter(&mut self, line: &str) -> String {
        let shown = self.wait_for_prompt();
        self.keys.write_all(format!("{line}\r").as_bytes()).unwrap();
        shown
    }

    /// Runs `line` and gives what it shows, up to the next prompt, which the next line can still wait for.
    pub fn shown_by(&mut self, line: &str) -> String {
        self.enter(line);
        let shown = self.wait_for_prompt();
        self.seen -= PROMPT.len();
        shown
    }

    /// Enters `line`, and gives it time to run once the history has it.
    pub fn start(&mut self, line: &str) {
        self.enter(line);
        let start = Instant::now();
        while !self.history().contains(line) {
            assert!(start.elapsed() < PATIENCE, "{line} did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(300));
    }

    pub fn history(&self) -> String {
        std::fs::read_to_string(self.folder.join("history")).unwrap_or_default()
    }

    pub fn ctrl_c(&self) {
        kill(Pid::from_raw(self.shell.id().cast_signed()), Signal::SIGINT).unwrap();
    }

    pub fn quit(mut self) {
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
