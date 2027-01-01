//! `.edit` (`Linenoise::EditBufferWithEditor`): a statement in the user's own editor. What was edited goes back to the
//! prompt, where Enter runs it.

use crate::Shell;
use crate::commands;
use std::io::Write;
use std::process::{Command, ExitStatus};

const DEFAULT_EDITOR: &str = if cfg!(windows) { "notepad.exe" } else { "vi" };

/// What a line typed at the prompt asks to edit.
#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    /// the statement typed so far, or else the last one that ran
    Current,
    /// the entry of `.history` with this number
    Entry(usize),
    Wrong(String),
}

/// What `line` asks to edit, if it is `.edit`, `.edit N` or `\e`.
pub fn request(line: &str) -> Option<Request> {
    let mut words = line.split_whitespace();
    let command = words.next()?;
    let edits = command == "\\e"
        || command
            .strip_prefix('.')
            .is_some_and(|name| commands::command_name(name) == Some("edit"));
    if !edits {
        return None;
    }
    let request = match (words.next(), words.next()) {
        (None, _) => Request::Current,
        (Some(number), None) => match number.parse() {
            Ok(number) => Request::Entry(number),
            Err(_) => Request::Wrong(format!("\"{number}\" is not a number of .history")),
        },
        _ => Request::Wrong("Usage: .edit ?N?".into()),
    };
    Some(request)
}

/// The text to open for `request`, with `pending` the statement typed so far.
pub fn text_of(request: Request, pending: &str, history: &[String]) -> Result<String, String> {
    match request {
        Request::Current if !pending.is_empty() => Ok(pending.to_string()),
        Request::Current => {
            let last = history.iter().rev().find(|entry| !entry.starts_with('.'));
            Ok(last.cloned().unwrap_or_default())
        }
        Request::Entry(number) => number
            .checked_sub(1)
            .and_then(|index| history.get(index))
            .cloned()
            .ok_or_else(|| format!("There is no entry {number} in .history")),
        Request::Wrong(message) => Err(message),
    }
}

/// `text` as the user leaves it in the editor.
pub fn edit(shell: &mut Shell, text: &str) -> Result<String, String> {
    if shell.safe_mode {
        return Err(".edit cannot be used in -safe mode".into());
    }
    shell.new_temp_file("sql");
    let path = shell.temp_file.clone();
    let edited = edit_in(shell, &path, text);
    // the statement can have a password in it
    shell.clear_temp_file();
    edited
}

fn edit_in(shell: &mut Shell, path: &str, text: &str) -> Result<String, String> {
    let failed = |error: std::io::Error| format!("Could not write the temporary file \"{path}\": {error}");
    let mut options = std::fs::OpenOptions::new();
    // a new file, that only the user reads
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path).map_err(failed)?;
    writeln!(file, "{text}").map_err(failed)?;
    drop(file);
    let editor = ["PINTAILDB_EDITOR", "EDITOR", "VISUAL"]
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|editor| !editor.trim().is_empty()))
        .unwrap_or_else(|| DEFAULT_EDITOR.into());
    shell.flush();
    let status = shell.interrupts.with_program(|| run(&editor, path));
    match status {
        Ok(status) if status.success() => {}
        // (what a shell answers for a program that it doesn't find)
        Ok(status) if status.code() == Some(127) => {
            return Err(format!(
                "Could not start the editor \"{editor}\"; PINTAILDB_EDITOR can name another one"
            ));
        }
        Ok(_) => return Err("The editor ended with an error, so the statement stays as it was".into()),
        Err(error) => return Err(format!("Could not start the editor \"{editor}\": {error}")),
    }
    let edited = std::fs::read(path).map_err(|error| format!("Could not read \"{path}\": {error}"))?;
    let edited = String::from_utf8_lossy(&edited).replace("\r\n", "\n");
    Ok(edited.trim_end().to_string())
}

/// The setting is a command, which can have options (`code --wait`).
#[cfg(not(windows))]
fn run(editor: &str, path: &str) -> std::io::Result<ExitStatus> {
    Command::new("/bin/sh")
        .args(["-c", &format!("{editor} \"$1\""), "sh", path])
        .status()
}

/// The setting is the program's path, which often has spaces.
#[cfg(windows)]
fn run(editor: &str, path: &str) -> std::io::Result<ExitStatus> {
    Command::new(editor.trim_matches('"')).arg(path).status()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_is_recognized() {
        assert_eq!(request(".edit"), Some(Request::Current));
        assert_eq!(request("\\e "), Some(Request::Current));
        assert_eq!(request(".edit 12"), Some(Request::Entry(12)));
        assert!(matches!(request(".edit x"), Some(Request::Wrong(_))));
        assert!(matches!(request(".edit 1 2"), Some(Request::Wrong(_))));
        for other in ["", ".echo on", ".exit", "SELECT 1;", "\\d", "edit"] {
            assert_eq!(request(other), None, "{other}");
        }
    }

    #[test]
    fn the_text_is_the_statement_or_an_entry() {
        let history = ["SELECT 1;", "SELECT 2;", ".tables"].map(String::from);
        let text = |request, pending| text_of(request, pending, &history);
        assert_eq!(text(Request::Current, "SELECT"), Ok("SELECT".into()));
        assert_eq!(text(Request::Current, ""), Ok("SELECT 2;".into()));
        assert_eq!(text(Request::Entry(1), "SELECT"), Ok("SELECT 1;".into()));
        assert!(text(Request::Entry(0), "").is_err() && text(Request::Entry(4), "").is_err());
        assert_eq!(text_of(Request::Current, "", &[]), Ok(String::new()));
    }
}
