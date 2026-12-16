//! Backups on a schedule (`[backup]`): every `interval_minutes`, each database file of `data_dir` that changed since
//! its last backup is copied to `<dir>/<name>/<name>-<UTC time>.db`, and the oldest backups beyond `keep` are
//! removed. A backup is a database file of its own, opened like any other (`pintail backup.db`).
//!
//! The copy is `COPY FROM DATABASE` into the backup file, attached by a connection of the server's own: one statement,
//! so one transaction, and the backup holds the database as it was when the statement began, while clients go on
//! reading and writing. With `enable_external_access` off, only that connection may reach the backup file
//! ([`pintaildb::Connection::allow_path`]); while the copy runs, the attached backup is visible to the database's own
//! clients as `pintaildb_backup`, as any attached database is.
//!
//! The copy is written as `<file>.partial` and renamed when it is whole, so a backup file is never a torn one. The
//! time in its name is when the copy began: a database whose file and WAL have not changed since then is skipped.

use crate::Server;
use crate::config::{Backup, valid_database_name};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The name the backup file is attached under while it is written.
const ALIAS: &str = "pintaildb_backup";

/// What one round of backups did.
#[derive(Debug, Default)]
pub struct BackupReport {
    /// the databases backed up, with the file written
    pub written: Vec<(String, PathBuf)>,
    /// the databases skipped because nothing changed since their last backup
    pub unchanged: Vec<String>,
    /// the databases whose backup failed, with the error
    pub failed: Vec<(String, String)>,
}

impl Server {
    /// Runs a round of backups every `backup.interval_minutes`, the first one interval after the start, until the
    /// task is dropped or the server stops. Does nothing without `[backup]`.
    pub async fn run_backups(self: Arc<Self>) {
        let Some(backup) = self.config.backup.clone() else {
            return std::future::pending().await;
        };
        let every = Duration::from_secs(backup.interval_minutes * 60);
        let mut stopping = self.stopping.subscribe();
        loop {
            tokio::select! {
                _ = tokio::time::sleep(every) => {}
                _ = stopping.wait_for(|stopping| *stopping) => return,
            }
            // a backup is a query like the clients': it waits for its turn, and holds it for the round
            let Ok(permit) = self.queries.clone().acquire_owned().await else {
                return;
            };
            let server = self.clone();
            let report = tokio::task::spawn_blocking(move || {
                let report = server.back_up();
                drop(permit);
                report
            })
            .await;
            if let Err(error) = report {
                tracing::error!("backup round failed: {error}");
            }
        }
    }

    /// One round of backups, now: every database file in `data_dir` that changed since its last backup. Blocking.
    /// Each backup is logged and counted in the metrics. Does nothing without `[backup]` or once the server stops.
    pub fn back_up(&self) -> BackupReport {
        let mut report = BackupReport::default();
        let (Some(backup), Some(data_dir)) = (&self.config.backup, &self.config.data_dir) else {
            return report;
        };
        let names = match database_names(data_dir) {
            Ok(names) => names,
            Err(error) => {
                tracing::error!("backup: reading {}: {error}", data_dir.display());
                report.failed.push(("*".into(), error.to_string()));
                return report;
            }
        };
        for name in names {
            if *self.stopping.borrow() {
                break;
            }
            let started = std::time::Instant::now();
            match self.back_up_database(backup, data_dir, &name) {
                Ok(Some(file)) => {
                    let bytes = std::fs::metadata(&file).map_or(0, |metadata| metadata.len());
                    tracing::info!(
                        target: "pintaildb_server::backup",
                        database = %name,
                        file = %file.display(),
                        bytes,
                        seconds = started.elapsed().as_secs_f64(),
                        "backup written"
                    );
                    self.metrics.backup(true);
                    report.written.push((name, file));
                }
                Ok(None) => report.unchanged.push(name),
                Err(error) => {
                    tracing::warn!(target: "pintaildb_server::backup", database = %name, %error, "backup failed");
                    self.metrics.backup(false);
                    report.failed.push((name, error));
                }
            }
        }
        report
    }

    /// Backs up database `name` if it changed since its last backup: the file written, or `None` if it had not.
    fn back_up_database(&self, backup: &Backup, data_dir: &Path, name: &str) -> Result<Option<PathBuf>, String> {
        let dir = backup.dir.join(name);
        std::fs::create_dir_all(&dir).map_err(|error| format!("creating {}: {error}", dir.display()))?;
        let began = SystemTime::now();
        let stamp = utc_stamp(began);
        let file = dir.join(format!("{name}-{stamp}.db"));
        let existing = backups_of(&dir, name);
        if let Some(last) = existing.last()
            && !changed_since(data_dir, name, last)
        {
            return Ok(None);
        }
        let partial = dir.join(format!("{name}-{stamp}.db.partial"));
        remove_with_wal(&partial);
        let copied = self.copy_database(name, &partial);
        if let Err(error) = copied {
            remove_with_wal(&partial);
            return Err(error);
        }
        // DETACH checkpointed the copy: what is left of a WAL is empty
        remove_with_wal_only(&partial);
        std::fs::rename(&partial, &file).map_err(|error| format!("renaming {}: {error}", partial.display()))?;
        // the oldest beyond `keep`, this one counted
        let mut all = backups_of(&dir, name);
        let excess = all.len().saturating_sub(backup.keep);
        for (_, old) in all.drain(..excess) {
            if let Err(error) = std::fs::remove_file(&old) {
                tracing::warn!(target: "pintaildb_server::backup", file = %old.display(), %error, "old backup not removed");
            }
        }
        Ok(Some(file))
    }

    /// `COPY FROM DATABASE` of `name` into a new database file at `target`, on a connection of the server's own that
    /// shutdown can interrupt.
    fn copy_database(&self, name: &str, target: &Path) -> Result<(), String> {
        let database = self.database(name).map_err(|error| error.to_string())?;
        let mut connection = database.connect().map_err(|error| error.to_string())?;
        let path = target.to_str().ok_or("the backup path is not UTF-8")?;
        connection.allow_path(path);
        let run = self.runs.begin(None);
        if *self.stopping.borrow() {
            return Err("the server is stopping".into());
        }
        let literal = path.replace('\'', "''");
        let copied = connection.with_interrupt(&run.interrupt, |connection| {
            connection.query(&format!("ATTACH '{literal}' AS {ALIAS}"))?;
            connection.query(&format!("COPY FROM DATABASE \"{name}\" TO {ALIAS}"))
        });
        // attached databases belong to the whole database, not the connection: detach whatever happened
        let detached = connection.query(&format!("DETACH DATABASE IF EXISTS {ALIAS}"));
        copied.map_err(|error| error.to_string())?;
        detached.map_err(|error| error.to_string())?;
        Ok(())
    }
}

/// The names of the database files in `dir` (`<name>.db`), sorted.
fn database_names(dir: &Path) -> std::io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let file_name = entry?.file_name();
        if let Some(name) = file_name.to_str().and_then(|file| file.strip_suffix(".db"))
            && valid_database_name(name)
        {
            names.push(name.to_string());
        }
    }
    names.sort();
    Ok(names)
}

/// The backups of `name` in `dir`, oldest first, with the time each began (seconds since the epoch).
fn backups_of(dir: &Path, name: &str) -> Vec<(u64, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let prefix = format!("{name}-");
    let mut backups: Vec<(u64, PathBuf)> = entries
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            let stamp = path.file_name()?.to_str()?.strip_prefix(&prefix)?.strip_suffix(".db")?;
            Some((parse_stamp(stamp)?, path))
        })
        .collect();
    backups.sort();
    backups
}

/// Whether the file or the WAL of database `name` was written at or after the second its backup `last` began.
fn changed_since(data_dir: &Path, name: &str, last: &(u64, PathBuf)) -> bool {
    ["db", "db.wal"].iter().any(|extension| {
        std::fs::metadata(data_dir.join(format!("{name}.{extension}")))
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .is_some_and(|modified| modified.as_secs() >= last.0)
    })
}

/// Removes `path` and its WAL, if they are there.
fn remove_with_wal(path: &Path) {
    let _ = std::fs::remove_file(path);
    remove_with_wal_only(path);
}

fn remove_with_wal_only(path: &Path) {
    let mut wal = path.as_os_str().to_owned();
    wal.push(".wal");
    let _ = std::fs::remove_file(PathBuf::from(wal));
}

/// `time` as `YYYYMMDDTHHMMSSZ`, in UTC.
fn utc_stamp(time: SystemTime) -> String {
    let seconds = time.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs());
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    let (year, month, day) = civil_from_days(days as i64);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// The seconds since the epoch of a `YYYYMMDDTHHMMSSZ` stamp.
fn parse_stamp(stamp: &str) -> Option<u64> {
    let bytes = stamp.as_bytes();
    if bytes.len() != 16 || bytes[8] != b'T' || bytes[15] != b'Z' {
        return None;
    }
    let number = |range: std::ops::Range<usize>| -> Option<u64> {
        let digits = stamp.get(range)?;
        digits
            .bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| digits.parse().ok())?
    };
    let (year, month, day) = (number(0..4)?, number(4..6)?, number(6..8)?);
    let (hour, minute, second) = (number(9..11)?, number(11..13)?, number(13..15)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let days = u64::try_from(days_from_civil(year as i64, month as i64, day as i64)).ok()?;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second)
}

/// The (year, month, day) of a day count since 1970-01-01 (Howard Hinnant's `civil_from_days`).
pub(crate) fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// The day count since 1970-01-01 of a date (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year.rem_euclid(400);
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_are_utc_and_read_back() {
        let time = UNIX_EPOCH + Duration::from_secs(1_796_169_600 + 3723);
        assert_eq!(utc_stamp(time), "20261202T010203Z");
        assert_eq!(parse_stamp("20261202T010203Z"), Some(1_796_169_600 + 3723));
        assert_eq!(utc_stamp(UNIX_EPOCH), "19700101T000000Z");
        assert_eq!(parse_stamp("20240229T235959Z"), Some(1_709_251_199));
        for bad in [
            "20261202T010203",
            "2026120XT010203Z",
            "20261302T010203Z",
            "20261202T240203Z",
            "",
        ] {
            assert_eq!(parse_stamp(bad), None, "{bad}");
        }
    }
}
