//! The pager: a long result of a line typed at the prompt is shown in another program, such as `less`, in which one can
//! scroll and search.

use crate::{Output, Shell};
use std::io::Write;
use std::process::{Command, Stdio};

/// `PagerMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PagerMode {
    Automatic,
    On,
    Off,
}

/// The settings of `.pager`.
#[derive(Debug, Clone)]
pub struct Pager {
    pub mode: PagerMode,
    /// the command of `.pager COMMAND`
    pub command: Option<String>,
    /// `.pager set_row_threshold`: as many lines go to the pager, whatever the height of the window
    pub row_threshold: Option<usize>,
}

/// In automatic mode, fewer lines are printed even in a window with less room.
const LINES: usize = 50;

impl Default for Pager {
    fn default() -> Self {
        Self {
            mode: PagerMode::Automatic,
            command: None,
            row_threshold: None,
        }
    }
}

impl Pager {
    /// `GetSystemPager`: the command to run, or `None` where there is none by default.
    pub fn command(&self) -> Option<String> {
        self.command.clone().or_else(|| {
            let from_environment = ["PINTAILDB_PAGER", "PAGER"]
                .iter()
                .find_map(|name| std::env::var(name).ok().filter(|command| !command.trim().is_empty()));
            // (`more` of Windows shows UTF-8 only after a change to the console)
            from_environment.or_else(|| (cfg!(not(windows)) && has_less()).then(|| "less -SRX".to_string()))
        })
    }

    /// The kind of a result's box that shows `max_rows` rows at most (`ModeDuckBoxRenderer::ShouldUsePager`).
    pub fn box_of(&self, max_rows: usize) -> Kind {
        if max_rows < self.row_threshold.unwrap_or(LINES) {
            Kind::Shortened
        } else {
            Kind::Drawn
        }
    }

    /// Whether `text` goes to the pager.
    fn takes(&self, text: &str, kind: Kind, (width, height): (usize, Option<usize>)) -> bool {
        match self.mode {
            PagerMode::On => return !text.is_empty(),
            PagerMode::Off => return false,
            PagerMode::Automatic => {}
        }
        // (the prompt needs a line too)
        let least = self
            .row_threshold
            .unwrap_or_else(|| LINES.max(height.unwrap_or_default()))
            .max(1);
        let too_high = kind != Kind::Shortened && text.lines().nth(least - 1).is_some();
        let too_wide = || {
            text.lines()
                .any(|line| pintaildb_common::render_width::render_width(line) > width)
        };
        too_high || kind != Kind::Text && too_wide()
    }
}

/// What a text to show is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// lines of any width
    Text,
    /// a box or a tree, which broken lines spoil
    Drawn,
    /// a box that leaves out most rows of a long result: it is printed, however low the window is
    Shortened,
}

/// Whether `less` is installed, which small container images lack.
fn has_less() -> bool {
    static FOUND: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| is_in_path("less", &std::env::var_os("PATH").unwrap_or_default()));
    *FOUND
}

fn is_in_path(program: &str, path: &std::ffi::OsStr) -> bool {
    std::env::split_paths(path).any(|folder| folder.join(program).is_file())
}

/// A shell's command line.
fn shell_command(command: &str) -> Command {
    let (shell, option) = if cfg!(windows) { ("cmd", "/C") } else { ("sh", "-c") };
    let mut found = Command::new(shell);
    found.arg(option).arg(command);
    found
}

/// Shows `text` in the pager `command` and waits for its end. Gives whether there was such a program.
fn page(command: &str, text: &str) -> bool {
    let mut program = shell_command(command);
    if std::env::var_os("LESS").is_none() {
        // for `PAGER=less`: long lines are not broken, colors work, and the text stays on the screen
        program.env("LESS", "SRX");
    }
    let Ok(mut pager) = program.stdin(Stdio::piped()).spawn() else {
        return false;
    };
    if let Some(mut input) = pager.stdin.take() {
        // it fails when the pager is left before the end, which is fine
        let _ = input.write_all(text.as_bytes());
    }
    // what `sh` and `cmd` give for a program that is not there or cannot run
    let status = pager.wait();
    status.is_ok_and(|status| !matches!(status.code(), Some(126 | 127 | 9009)))
}

impl Shell {
    /// Prints `text`, a result, in the pager if it is long. Only what a line typed at the
    /// prompt prints on the terminal goes there.
    pub fn show(&mut self, text: &str, kind: Kind) {
        let to_terminal = matches!(self.out, Output::Stdout) && self.stdout_is_console;
        if self.safe_mode
            || !to_terminal
            || !self.interrupts.runs_line()
            || self.interrupts.is_stopped()
            || !self.pager.takes(text, kind, crate::box_renderer::terminal_size())
        {
            return self.print(text);
        }
        let Some(command) = self.pager.command() else {
            return self.print(text);
        };
        self.flush();
        let start = std::time::Instant::now();
        // Ctrl+C is for the pager meanwhile
        let shown = self.interrupts.with_program(|| page(&command, text));
        self.time_in_pager += start.elapsed();
        if !shown {
            self.print(text);
            self.eprint(&format!(
                "The pager \"{command}\" does not run. Set another one with .pager COMMAND, or turn it off with .pager off.\n"
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: (usize, Option<usize>) = (80, Some(24));

    fn lines(count: usize) -> String {
        "x\n".repeat(count)
    }

    #[test]
    fn long_results_go_to_the_pager() {
        let pager = Pager::default();
        assert!(!pager.takes(&lines(LINES - 1), Kind::Text, WINDOW));
        assert!(pager.takes(&lines(LINES), Kind::Text, WINDOW));
        // a high window has room for more
        assert!(!pager.takes(&lines(60), Kind::Text, (80, Some(70))));
        assert!(pager.takes(&lines(70), Kind::Text, (80, Some(70))));
        assert!(pager.takes(&lines(LINES), Kind::Text, (120, None)));
    }

    #[test]
    fn a_threshold_counts_alone() {
        let pager = Pager {
            row_threshold: Some(10),
            ..Pager::default()
        };
        assert!(!pager.takes(&lines(9), Kind::Text, WINDOW));
        assert!(pager.takes(&lines(10), Kind::Text, WINDOW));
        let pager = Pager {
            row_threshold: Some(0),
            ..Pager::default()
        };
        assert!(pager.takes("x", Kind::Text, WINDOW) && !pager.takes("", Kind::Text, WINDOW));
    }

    #[test]
    fn only_boxes_are_too_wide() {
        let pager = Pager::default();
        assert!(!pager.takes(&"─".repeat(80), Kind::Drawn, WINDOW));
        assert!(pager.takes(&"─".repeat(81), Kind::Drawn, WINDOW));
        assert!(!pager.takes(&"x".repeat(81), Kind::Text, WINDOW));
    }

    #[test]
    fn a_shortened_box_is_not_too_high() {
        let mut pager = Pager::default();
        assert_eq!(pager.box_of(40), Kind::Shortened);
        assert_eq!(pager.box_of(LINES), Kind::Drawn);
        assert!(!pager.takes(&lines(LINES), Kind::Shortened, WINDOW));
        assert!(pager.takes(&"─".repeat(81), Kind::Shortened, WINDOW));
        pager.row_threshold = Some(30);
        assert_eq!(pager.box_of(40), Kind::Drawn);
    }

    #[test]
    fn on_and_off_count_first() {
        let of = |mode| Pager {
            mode,
            ..Pager::default()
        };
        assert!(of(PagerMode::On).takes("x\n", Kind::Text, WINDOW));
        assert!(!of(PagerMode::Off).takes(&lines(1000), Kind::Drawn, WINDOW));
    }

    #[test]
    #[cfg(unix)]
    fn a_program_is_looked_for_in_the_path() {
        assert!(is_in_path("sh", "/no/such/folder:/bin".as_ref()));
        assert!(!is_in_path("sh", "/no/such/folder".as_ref()));
        assert!(!is_in_path("sh", "".as_ref()));
    }

    #[test]
    #[cfg(unix)]
    fn a_pager_that_is_not_there_is_told() {
        assert!(page("cat > /dev/null", "text"));
        // left before all is read
        assert!(page("true", &lines(1_000_000)));
        assert!(!page("no-such-pager-anywhere 2> /dev/null", "text"));
    }
}
