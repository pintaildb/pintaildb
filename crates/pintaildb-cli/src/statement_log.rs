//! `.log`: a line for each statement that runs, with when it started, how long it took and how it ended.

use pintaildb_common::types::Timestamp;
use std::io::Write;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Where the log goes.
#[derive(Default)]
pub enum StatementLog {
    #[default]
    Off,
    Stdout,
    Stderr,
    File(std::fs::File),
}

impl StatementLog {
    /// The log that `.log TARGET` asks for. A file is written on at its end.
    pub fn open(target: &str) -> std::io::Result<Self> {
        Ok(match target {
            "off" => Self::Off,
            "stdout" => Self::Stdout,
            "stderr" => Self::Stderr,
            file => Self::File(std::fs::OpenOptions::new().create(true).append(true).open(file)?),
        })
    }

    pub fn is_on(&self) -> bool {
        !matches!(self, Self::Off)
    }

    /// Writes the line of a statement that has just ended.
    pub fn write(&mut self, statement: &str, elapsed: Duration, error: Option<&str>) -> std::io::Result<()> {
        let started = SystemTime::now().checked_sub(elapsed).unwrap_or(UNIX_EPOCH);
        let line = line(statement, started, elapsed, error);
        match self {
            Self::Off => Ok(()),
            Self::Stdout => std::io::stdout().lock().write_all(line.as_bytes()),
            Self::Stderr => std::io::stderr().lock().write_all(line.as_bytes()),
            Self::File(file) => file.write_all(line.as_bytes()),
        }
    }
}

fn line(statement: &str, started: SystemTime, elapsed: Duration, error: Option<&str>) -> String {
    let millis = started
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_millis() as i64);
    let secret = crate::secrets::carries_secret(statement);
    let statement = if secret {
        "(a statement with a password or a key)".to_string()
    } else {
        on_one_line(statement)
    };
    let end = match error {
        None => "ok".to_string(),
        // (the message may quote the statement)
        Some(_) if secret => "error".to_string(),
        Some(message) => format!("error: {}", on_one_line(message.lines().next().unwrap_or_default())),
    };
    format!(
        "{} UTC | {:.3} s | {statement} | {end}\n",
        Timestamp(millis * 1000),
        elapsed.as_secs_f64()
    )
}

fn on_one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_has_the_time_the_statement_and_its_end() {
        let start = UNIX_EPOCH + Duration::from_millis(1_500);
        let took = Duration::from_millis(12);
        assert_eq!(
            line("SELECT 1,\n  2;\n", start, took, None),
            "1970-01-01 00:00:01.5 UTC | 0.012 s | SELECT 1, 2; | ok\n"
        );
        assert_eq!(
            line("FROM t;", start, took, Some("Catalog Error: no t\nLINE 1: FROM t;")),
            "1970-01-01 00:00:01.5 UTC | 0.012 s | FROM t; | error: Catalog Error: no t\n"
        );
    }

    #[test]
    fn secrets_stay_out() {
        let sql = "CREATE SECRET s (TYPE s3, KEY_ID 'a', SECRET 'hunter2');";
        for error in [None, Some("Error: hunter2")] {
            let line = line(sql, UNIX_EPOCH, Duration::ZERO, error);
            assert!(
                !line.contains("hunter2") && line.contains("a password or a key"),
                "{line}"
            );
        }
    }
}
