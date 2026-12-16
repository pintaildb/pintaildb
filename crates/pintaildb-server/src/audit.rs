//! The audit log (`[audit]`): a file of JSON lines, apart from the server's log, saying who logged in or was refused,
//! from where, when each session closed, and what each statement was: its full SQL text, with its outcome. The text
//! can hold personal data, so the file is created readable by its owner only; parameter values are never written.
//!
//! A line is written with one `write` to a file opened to append, so lines of concurrent sessions never mix, and
//! the file can be rotated by copying and truncating it, or by renaming it and sending the server SIGHUP, which opens
//! the file at its path again ([`AuditLog::reopen`]). A line that can't be written is logged as an error, and
//! the statement it was for has already run.

use crate::config::{Audit, AuditStatements};
use crate::metrics::QueryOutcome;
use crate::session::Who;
use crate::{encode, lock};
use pintaildb::ErrorKind;
use std::fs::File;
use std::io::Write;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) struct AuditLog {
    path: std::path::PathBuf,
    file: Mutex<File>,
    statements: AuditStatements,
}

impl std::fmt::Debug for AuditLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuditLog")
            .field("statements", &self.statements)
            .finish_non_exhaustive()
    }
}

/// Who tried to log in: `address` is the client's; `user` and `database` what it asked for, if it got that far;
/// `session` its session once it has one.
pub(crate) struct Attempt<'a> {
    pub(crate) protocol: &'a str,
    pub(crate) address: &'a str,
    pub(crate) user: Option<&'a str>,
    pub(crate) database: Option<&'a str>,
    pub(crate) session: Option<i32>,
}

/// Why a session ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    /// the client closed it: its connection (Postgres) or a `CloseSession` (Flight)
    Client,
    /// unused past `[flight] session_idle_secs`
    Idle,
    /// the token it logged in with expired
    TokenExpired,
    /// `[[users]]` was reloaded without its user, or without its database for the user
    AccessRevoked,
    /// the server stopped
    Shutdown,
}

impl Ended {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Ended::Client => "client",
            Ended::Idle => "idle",
            Ended::TokenExpired => "token expired",
            Ended::AccessRevoked => "access revoked",
            Ended::Shutdown => "shutdown",
        }
    }
}

/// How a login ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Login {
    Ok,
    /// a wrong password, an unknown user, or a database the user may not open
    Failed,
    /// refused before its password was checked: no TLS, or `max_connections` reached
    Refused,
}

impl Login {
    fn label(self) -> &'static str {
        match self {
            Login::Ok => "ok",
            Login::Failed => "failed",
            Login::Refused => "refused",
        }
    }
}

impl AuditLog {
    /// Opens (or creates, readable by its owner only) the audit file of `config` to append to.
    pub(crate) fn open(config: &Audit) -> Result<Self, String> {
        Ok(AuditLog {
            file: Mutex::new(open_file(&config.path)?),
            path: config.path.clone(),
            statements: config.statements,
        })
    }

    /// Opens the file at the log's path again, creating it if it was renamed away: lines from now on go to it. On an
    /// error the log keeps writing to the file it had.
    pub(crate) fn reopen(&self) -> Result<(), String> {
        let file = open_file(&self.path)?;
        *lock(&self.file) = file;
        Ok(())
    }

    /// A login, or a client refused before it; `reason` says why it failed.
    pub(crate) fn login(&self, attempt: &Attempt, outcome: Login, reason: Option<&str>) {
        let mut line = Line::new("login");
        line.text("protocol", attempt.protocol);
        if let Some(session) = attempt.session {
            line.number("session", session);
        }
        if let Some(user) = attempt.user {
            line.text("user", user);
        }
        if let Some(database) = attempt.database {
            line.text("database", database);
        }
        line.text("client", attempt.address);
        line.text("outcome", outcome.label());
        if let Some(reason) = reason {
            line.text("reason", reason);
        }
        self.write(line);
    }

    /// A session that closed; `ended` says why (see [`Ended`]).
    pub(crate) fn session_closed(&self, who: &Who, statements: u64, seconds: f64, ended: Ended) {
        let mut line = Line::new("session closed");
        line.who(who);
        line.number("statements", statements);
        line.number("seconds", seconds);
        line.text("ended", ended.label());
        self.write(line);
    }

    /// A reload of `[[users]]`: the users it took, by name, or why it took none.
    pub(crate) fn users_reloaded(&self, reload: Result<&crate::UsersReload, &str>) {
        let mut line = Line::new("users reloaded");
        match reload {
            Ok(reload) => {
                line.text("outcome", "ok");
                line.number("users", reload.users);
                line.names("added", &reload.added);
                line.names("removed", &reload.removed);
                line.names("changed", &reload.changed);
            }
            Err(reason) => {
                line.text("outcome", "failed");
                line.text("reason", reason);
            }
        }
        self.write(line);
    }

    /// A statement that ended, unless `[audit] statements` leaves its kind out.
    pub(crate) fn statement(
        &self,
        who: &Who,
        sql: &str,
        command: &str,
        rows: u64,
        duration_ms: f64,
        error: Option<ErrorKind>,
    ) {
        match self.statements {
            AuditStatements::None => return,
            AuditStatements::Changes if reads_only(command) => return,
            _ => {}
        }
        let mut line = Line::new("statement");
        line.who(who);
        line.text("command", command);
        line.text("sql", sql);
        line.number("rows", rows);
        line.number("duration_ms", duration_ms);
        line.text("outcome", QueryOutcome::of(error).label());
        if let Some(kind) = error {
            line.text("sqlstate", encode::sqlstate(kind));
        }
        self.write(line);
    }

    fn write(&self, line: Line) {
        let mut text = line.0;
        text.push_str("}\n");
        if let Err(error) = lock(&self.file).write_all(text.as_bytes()) {
            tracing::error!(target: "pintaildb_server::audit", %error, "audit line not written");
        }
    }
}

/// The audit file at `path`, opened to append, created readable by its owner only.
fn open_file(path: &std::path::Path) -> Result<File, String> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(path)
        .map_err(|error| format!("audit.path {}: {error}", path.display()))
}

/// Whether a statement of `command` (its first word, as [`crate::session::command`] gives it) only reads, so that
/// `statements = "changes"` leaves it out. Anything else is kept, `WITH` too, which can start an `INSERT`.
fn reads_only(command: &str) -> bool {
    matches!(
        command,
        "SELECT" | "VALUES" | "FROM" | "TABLE" | "SHOW" | "DESCRIBE" | "SUMMARIZE" | "EXPLAIN"
    )
}

/// A JSON object being written, field by field, without its closing brace.
struct Line(String);

impl Line {
    fn new(event: &str) -> Self {
        let mut line = Line(String::with_capacity(256));
        line.0.push('{');
        line.text("time", &utc_now());
        line.text("event", event);
        line
    }

    fn key(&mut self, key: &str) {
        if self.0.len() > 1 {
            self.0.push(',');
        }
        quote(&mut self.0, key);
        self.0.push(':');
    }

    fn text(&mut self, key: &str, value: &str) {
        self.key(key);
        quote(&mut self.0, value);
    }

    fn number(&mut self, key: &str, value: impl std::fmt::Display) {
        self.key(key);
        self.0.push_str(&value.to_string());
    }

    /// `names` as a JSON array of strings.
    fn names(&mut self, key: &str, names: &[String]) {
        self.key(key);
        self.0.push('[');
        for (index, name) in names.iter().enumerate() {
            if index > 0 {
                self.0.push(',');
            }
            quote(&mut self.0, name);
        }
        self.0.push(']');
    }

    fn who(&mut self, who: &Who) {
        self.text("protocol", who.protocol);
        self.number("session", who.session);
        self.text("user", &who.user);
        self.text("database", &who.database);
        self.text("client", &who.client);
    }
}

/// `text` as a JSON string.
fn quote(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{2028}' || c == '\u{2029}' => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// The time now as `YYYY-MM-DDTHH:MM:SS.mmmZ`, in UTC.
fn utc_now() -> String {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let seconds = since.as_secs();
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    let (year, month, day) = crate::backup::civil_from_days(days as i64);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60,
        since.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_are_escaped_as_json() {
        let mut out = String::new();
        quote(&mut out, "a \"b\"\\\n\t\u{1}é\u{2028}");
        assert_eq!(out, "\"a \\\"b\\\"\\\\\\n\\t\\u0001é\\u2028\"");
    }

    #[test]
    fn only_reads_are_left_out_of_changes() {
        for command in ["SELECT", "SHOW", "EXPLAIN", "FROM"] {
            assert!(reads_only(command), "{command}");
        }
        for command in ["INSERT", "WITH", "CREATE TABLE", "COPY", "SET", "ATTACH", "BEGIN", ""] {
            assert!(!reads_only(command), "{command}");
        }
    }

    #[test]
    fn times_are_utc_with_milliseconds() {
        let now = utc_now();
        assert_eq!(now.len(), 24, "{now}");
        assert!(now.ends_with('Z') && now.as_bytes()[10] == b'T', "{now}");
    }
}
