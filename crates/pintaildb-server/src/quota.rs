//! The storage quota of a database (`[tenants.<database>] max_database_size`). A task of the server's measures each
//! such database every [`MEASURE_EVERY`], once it is open: the blocks its file uses (`pragma_database_size()`, so
//! space freed by `DELETE` and a checkpoint counts as free though the file keeps its length) and its WAL. While that
//! is at the quota or past it, a statement that could grow the database (`INSERT`, `UPDATE`, `CREATE`, `COPY`,
//! `ALTER`, `MERGE`, an ingest) is refused with SQLSTATE `53100` (`disk_full`), and those that read or free space
//! (`SELECT`, `DELETE`, `DROP`, `CHECKPOINT`, ...) still run, so a tenant can get back under it. A database can go past
//! its quota by what is written between two measures, and by a statement that was running when it was reached.

use pintaildb::{Connection, Database, ErrorKind, StatementProperties, StatementType};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How often a database with a quota is measured.
pub(crate) const MEASURE_EVERY: Duration = Duration::from_secs(2);

/// What every error of a full database says, by which the server knows it for one.
const MARKER: &str = "max_database_size";

pub(crate) struct Quota {
    database: String,
    max: u64,
    /// `max` as the configuration gives it
    max_text: String,
    /// the bytes used at the last measure
    used: AtomicU64,
    full: AtomicBool,
    /// the server's own connection that measures it, made at the first measure
    connection: Mutex<Option<Connection>>,
}

impl std::fmt::Debug for Quota {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Quota")
            .field("database", &self.database)
            .field("max", &self.max)
            .finish_non_exhaustive()
    }
}

/// Whether a statement of `statement_type` can make a database bigger.
fn grows(statement_type: StatementType) -> bool {
    use StatementType::*;
    matches!(
        statement_type,
        Insert | Update | Create | Copy | Alter | MergeInto | CopyDatabase | CreateFunc
    )
}

/// Whether `error` is a full database's refusal.
pub(crate) fn is_quota_error(error: &pintaildb::Error) -> bool {
    error.kind == ErrorKind::Io && error.to_string().contains(MARKER)
}

impl Quota {
    pub(crate) fn new(database: &str, max: u64, max_text: &str) -> Self {
        Quota {
            database: database.to_string(),
            max,
            max_text: max_text.to_string(),
            used: AtomicU64::new(0),
            full: AtomicBool::new(false),
            connection: Mutex::default(),
        }
    }

    fn is_full(&self) -> bool {
        self.full.load(Ordering::Relaxed)
    }

    fn refusal(&self) -> pintaildb::Error {
        pintaildb::Error::new(
            ErrorKind::Io,
            format!(
                "database \"{}\" is full: it uses {} bytes, and tenants.{}.{MARKER} is {:?}; DELETE or DROP to free space",
                self.database,
                self.used.load(Ordering::Relaxed),
                self.database,
                self.max_text
            ),
        )
    }

    /// Refuses a statement of `properties` while the database is full and it could grow it; `None` (not known) runs.
    pub(crate) fn check(&self, properties: Option<StatementProperties>) -> pintaildb::Result<()> {
        match properties {
            Some(properties) if self.is_full() && grows(properties.statement_type) => Err(self.refusal()),
            _ => Ok(()),
        }
    }

    /// As [`Quota::check`] for `sql`, which is parsed only while the database is full; `sql` that doesn't parse
    /// (the text an ingest logs) counts as growing it when `unknown_grows`.
    pub(crate) fn check_sql(&self, connection: &Connection, sql: &str, unknown_grows: bool) -> pintaildb::Result<()> {
        if !self.is_full() {
            return Ok(());
        }
        match connection.statement_properties(sql) {
            None if unknown_grows => Err(self.refusal()),
            properties => self.check(properties),
        }
    }

    /// Measures the database (`wal` is its WAL file) on a connection of the server's own. Blocking.
    pub(crate) fn measure(&self, database: &Database, wal: Option<PathBuf>) {
        let mut held = crate::lock(&self.connection);
        if held.is_none() {
            match database.connect() {
                Ok(connection) => *held = Some(connection),
                Err(error) => {
                    tracing::warn!(target: "pintaildb_server::quota", database = %self.database, %error, "not measured");
                    return;
                }
            }
        }
        let connection = held.as_mut().expect("made");
        let blocks = connection
            .query("SELECT (used_blocks * block_size)::UBIGINT FROM pragma_database_size() WHERE database_name = current_database()")
            .map(|result| result.value(0, 0).try_to_string().unwrap_or_default().parse::<u64>().unwrap_or(0));
        let blocks = match blocks {
            Ok(blocks) => blocks,
            Err(error) => {
                tracing::warn!(target: "pintaildb_server::quota", database = %self.database, %error, "not measured");
                return;
            }
        };
        let wal = wal
            .and_then(|path| std::fs::metadata(path).ok())
            .map_or(0, |metadata| metadata.len());
        let used = blocks + wal;
        self.used.store(used, Ordering::Relaxed);
        let full = used >= self.max;
        if self.full.swap(full, Ordering::Relaxed) != full {
            tracing::warn!(
                target: "pintaildb_server::quota", database = %self.database, used, max = self.max, full,
                "database {}", if full { "full: statements that grow it are refused" } else { "no longer full" }
            );
        }
    }
}

/// The bytes of a size such as `"10GB"`, `"1.5 GiB"` or `"500MB"`: KB, MB, GB and TB are powers of 1000, KiB, MiB,
/// GiB and TiB of 1024, as for `memory_limit`; a number alone is bytes.
pub(crate) fn parse_size(text: &str) -> Option<u64> {
    let text = text.trim();
    let split = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let number: f64 = number.parse().ok()?;
    let factor: f64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" | "bytes" => 1.0,
        "kb" => 1e3,
        "mb" => 1e6,
        "gb" => 1e9,
        "tb" => 1e12,
        "kib" => 1024.0,
        "mib" => 1024.0 * 1024.0,
        "gib" => 1024.0 * 1024.0 * 1024.0,
        "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    let bytes = number * factor;
    (bytes.is_finite() && bytes >= 1.0).then_some(bytes as u64)
}

/// Measures, every [`MEASURE_EVERY`], each database with a quota that is open, until the server is dropped.
pub(crate) async fn measure_forever(server: std::sync::Weak<crate::Server>) {
    loop {
        let Some(live) = server.upgrade() else {
            return;
        };
        let open: Vec<(Arc<Quota>, Arc<Database>, Option<PathBuf>)> = live
            .quotas()
            .filter_map(|quota| {
                let database = live.open_database(&quota.database)?;
                let wal = live.wal_path(&quota.database);
                Some((quota.clone(), database, wal))
            })
            .collect();
        drop(live);
        if !open.is_empty() {
            let _ = tokio::task::spawn_blocking(move || {
                for (quota, database, wal) in open {
                    quota.measure(&database, wal);
                }
            })
            .await;
        }
        tokio::time::sleep(MEASURE_EVERY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_parse_as_memory_limit_does() {
        assert_eq!(parse_size("10GB"), Some(10_000_000_000));
        assert_eq!(parse_size("1.5 GiB"), Some(1_610_612_736));
        assert_eq!(parse_size("500mb"), Some(500_000_000));
        assert_eq!(parse_size("4096"), Some(4096));
        for wrong in ["", "GB", "10 parsecs", "0", "-1GB", "1e3GB"] {
            assert_eq!(parse_size(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn only_statements_that_grow_a_full_database_are_refused() {
        use pintaildb::StatementReturnType::ChangedRows;
        let quota = Quota::new("sales", 1000, "1KB");
        let of = |statement_type| {
            Some(StatementProperties {
                statement_type,
                return_type: ChangedRows,
            })
        };
        assert!(quota.check(of(StatementType::Insert)).is_ok(), "not full yet");
        quota.full.store(true, Ordering::Relaxed);
        for refused in [
            StatementType::Insert,
            StatementType::Update,
            StatementType::Create,
            StatementType::Copy,
        ] {
            let error = quota.check(of(refused)).unwrap_err();
            assert!(is_quota_error(&error), "{error}");
        }
        for runs in [
            StatementType::Select,
            StatementType::Delete,
            StatementType::Drop,
            StatementType::Transaction,
        ] {
            quota.check(of(runs)).unwrap();
        }
        quota.check(None).unwrap();
    }
}
