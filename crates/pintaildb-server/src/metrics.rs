//! What the server counts, for Prometheus: sessions, queries and their outcomes and durations, and the rows and bytes
//! of results. `GET /metrics` of the HTTP listener prints them ([`crate::http`]).

use pintaildb::ErrorKind;
use std::fmt::Write;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

/// The upper bounds of the query duration histogram, in seconds.
const DURATION_BUCKETS: [f64; 12] = [0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 5.0, 30.0, 300.0];

/// How a query ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryOutcome {
    Ok,
    /// PintailDB raised an error
    Error,
    /// cancelled, or stopped by `statement_timeout_ms`
    Interrupted,
    /// waited longer than `queue_timeout_ms` for its turn
    Rejected,
}

impl QueryOutcome {
    const ALL: [QueryOutcome; 4] = [Self::Ok, Self::Error, Self::Interrupted, Self::Rejected];

    pub fn of(error: Option<ErrorKind>) -> Self {
        match error {
            None => Self::Ok,
            Some(ErrorKind::Interrupt) => Self::Interrupted,
            Some(_) => Self::Error,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Interrupted => "interrupted",
            Self::Rejected => "rejected",
        }
    }
}

/// Why a client was turned away before its session started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// it came without TLS, which the server requires
    NoTls,
    /// `limits.max_connections` sessions were running
    TooMany,
    /// its address failed `limits.max_failed_logins` logins in the window
    FailedLogins,
}

/// The server's counters. Gauges that the semaphores already know (sessions, running queries) are read from them
/// when the metrics are printed.
#[derive(Debug, Default)]
pub struct Metrics {
    connections: AtomicU64,
    refused_no_tls: AtomicU64,
    refused_too_many: AtomicU64,
    refused_failed_logins: AtomicU64,
    queued: AtomicI64,
    outcomes: [AtomicU64; 4],
    /// per bucket of `DURATION_BUCKETS`, then the rest
    duration_counts: [AtomicU64; DURATION_BUCKETS.len() + 1],
    duration_micros: AtomicU64,
    rows: AtomicU64,
    bytes: AtomicU64,
    /// backups of one database written, then failed ([`crate::backup`])
    backups: [AtomicU64; 2],
}

/// What [`Metrics::render`] needs from the server besides its counters.
pub struct Gauges {
    pub sessions: usize,
    pub max_connections: usize,
    pub running: usize,
    pub max_running_queries: usize,
    pub databases: usize,
    pub uptime: Duration,
    /// the memory of each open database, as its engine reports it; empty if it could not be read in time
    pub memory: Vec<DatabaseMemory>,
    /// what the remote file systems of each open database did, by its name
    pub remote: Vec<(String, std::sync::Arc<pintaildb::RemoteStats>)>,
    /// the workers of `[cluster]` now, and the fragments sent to them
    pub cluster: Option<(usize, usize)>,
}

/// One of a database's remote counters, by its label.
type RemoteCounter = fn(&pintaildb::RemoteStats) -> &AtomicU64;

/// What a database's buffer pool holds (`pintaildb_memory()`), and its `memory_limit`.
#[derive(Debug, Clone, PartialEq)]
pub struct DatabaseMemory {
    pub database: String,
    /// bytes the pool holds now
    pub used: u64,
    /// bytes the pool may hold; none when unlimited
    pub limit: Option<u64>,
    /// bytes the database evicted to its temporary files (spilled)
    pub temporary: u64,
}

/// The bytes of a size as PintailDB prints one (`format_bytes`: `0 bytes`, `256.0 KiB`, `3.7 GiB`), or none for
/// `Unlimited` and anything else.
pub fn parse_bytes(text: &str) -> Option<u64> {
    let (number, unit) = text.trim().split_once(' ')?;
    let number: f64 = number.parse().ok()?;
    let scale: u64 = match unit {
        "byte" | "bytes" | "B" => 1,
        "KiB" => 1 << 10,
        "MiB" => 1 << 20,
        "GiB" => 1 << 30,
        "TiB" => 1 << 40,
        "PiB" => 1 << 50,
        "KB" => 1_000,
        "MB" => 1_000_000,
        "GB" => 1_000_000_000,
        "TB" => 1_000_000_000_000,
        _ => return None,
    };
    (number >= 0.0).then(|| (number * scale as f64).round() as u64)
}

impl Metrics {
    pub fn connection(&self) {
        self.connections.fetch_add(1, Ordering::Relaxed);
    }

    pub fn refused(&self, why: Refusal) {
        match why {
            Refusal::NoTls => &self.refused_no_tls,
            Refusal::TooMany => &self.refused_too_many,
            Refusal::FailedLogins => &self.refused_failed_logins,
        }
        .fetch_add(1, Ordering::Relaxed);
    }

    /// A query waits for its turn until the guard is dropped.
    pub fn queued(&self) -> Queued<'_> {
        self.queued.fetch_add(1, Ordering::Relaxed);
        Queued(self)
    }

    /// A query that ended after `elapsed`; a rejected one never ran, so it has no duration.
    pub fn query(&self, outcome: QueryOutcome, elapsed: Option<Duration>) {
        let index = QueryOutcome::ALL.iter().position(|o| *o == outcome).unwrap_or(0);
        self.outcomes[index].fetch_add(1, Ordering::Relaxed);
        if let Some(elapsed) = elapsed {
            let seconds = elapsed.as_secs_f64();
            let bucket = DURATION_BUCKETS
                .iter()
                .position(|bound| seconds <= *bound)
                .unwrap_or(DURATION_BUCKETS.len());
            self.duration_counts[bucket].fetch_add(1, Ordering::Relaxed);
            self.duration_micros.fetch_add(
                u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
        }
    }

    /// Result rows sent, and the bytes of their values.
    /// A backup of one database was written (`ok`) or failed.
    pub fn backup(&self, ok: bool) {
        self.backups[usize::from(!ok)].fetch_add(1, Ordering::Relaxed);
    }

    pub fn sent(&self, rows: usize, bytes: usize) {
        self.rows.fetch_add(rows as u64, Ordering::Relaxed);
        self.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    /// The metrics in the Prometheus text format.
    pub fn render(&self, gauges: &Gauges) -> String {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        let mut out = String::new();
        let mut metric = |name: &str, kind: &str, help: &str, samples: &[(String, String)]| {
            let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} {kind}");
            for (labels, value) in samples {
                let _ = writeln!(out, "{name}{labels} {value}");
            }
        };
        let one = |value: String| vec![(String::new(), value)];
        metric(
            "pintaildb_uptime_seconds",
            "gauge",
            "Seconds since the server started.",
            &one(format!("{:.3}", gauges.uptime.as_secs_f64())),
        );
        metric(
            "pintaildb_connections_total",
            "counter",
            "Client connections accepted, before TLS and login.",
            &one(load(&self.connections).to_string()),
        );
        metric(
            "pintaildb_connections_refused_total",
            "counter",
            "Clients turned away before login, by reason.",
            &[
                ("{reason=\"no_tls\"}".into(), load(&self.refused_no_tls).to_string()),
                (
                    "{reason=\"max_connections\"}".into(),
                    load(&self.refused_too_many).to_string(),
                ),
                (
                    "{reason=\"failed_logins\"}".into(),
                    load(&self.refused_failed_logins).to_string(),
                ),
            ],
        );
        metric(
            "pintaildb_sessions",
            "gauge",
            "Client sessions now.",
            &one(gauges.sessions.to_string()),
        );
        metric(
            "pintaildb_sessions_max",
            "gauge",
            "limits.max_connections.",
            &one(gauges.max_connections.to_string()),
        );
        metric(
            "pintaildb_queries_running",
            "gauge",
            "Queries running now, their rows still streaming included.",
            &one(gauges.running.to_string()),
        );
        metric(
            "pintaildb_queries_running_max",
            "gauge",
            "limits.max_running_queries.",
            &one(gauges.max_running_queries.to_string()),
        );
        metric(
            "pintaildb_queries_queued",
            "gauge",
            "Queries waiting for their turn now.",
            &one(self.queued.load(Ordering::Relaxed).max(0).to_string()),
        );
        if let Some((workers, fragments)) = gauges.cluster {
            metric(
                "pintaildb_cluster_workers",
                "gauge",
                "Workers of [cluster] heard of lately.",
                &one(workers.to_string()),
            );
            metric(
                "pintaildb_cluster_fragments_total",
                "counter",
                "Fragments of queries sent to the workers.",
                &one(fragments.to_string()),
            );
        }
        let per_database = |value: fn(&DatabaseMemory) -> Option<u64>| -> Vec<(String, String)> {
            gauges
                .memory
                .iter()
                .filter_map(|memory| {
                    Some((
                        format!("{{database=\"{}\"}}", memory.database),
                        value(memory)?.to_string(),
                    ))
                })
                .collect()
        };
        metric(
            "pintaildb_memory_used_bytes",
            "gauge",
            "Bytes the buffer pool of each open database holds now (pintaildb_memory()).",
            &per_database(|memory| Some(memory.used)),
        );
        metric(
            "pintaildb_memory_limit_bytes",
            "gauge",
            "memory_limit of each open database, in bytes; none when unlimited.",
            &per_database(|memory| memory.limit),
        );
        metric(
            "pintaildb_temporary_storage_bytes",
            "gauge",
            "Bytes each open database evicted to its temporary files: what its queries spilled.",
            &per_database(|memory| Some(memory.temporary)),
        );
        let remote = |samples: &[(&str, RemoteCounter)]| -> Vec<(String, String)> {
            gauges
                .remote
                .iter()
                .flat_map(|(database, stats)| {
                    samples.iter().map(move |(label, counter)| {
                        (
                            format!("{{database=\"{database}\",{label}}}"),
                            load(counter(stats)).to_string(),
                        )
                    })
                })
                .collect()
        };
        metric(
            "pintaildb_remote_bytes_total",
            "counter",
            "Bytes each open database read from and wrote to remote files (HTTP(S), S3), by direction.",
            &remote(&[
                ("direction=\"read\"", |stats| &stats.bytes_read),
                ("direction=\"written\"", |stats| &stats.bytes_written),
            ]),
        );
        metric(
            "pintaildb_remote_requests_total",
            "counter",
            "Requests to remote files of each open database: ok (status below 400), error (a status of 400 or more, \
             or no answer, after retries) and retried (attempts made again).",
            &remote(&[
                ("outcome=\"ok\"", |stats| &stats.requests_ok),
                ("outcome=\"error\"", |stats| &stats.requests_failed),
                ("outcome=\"retried\"", |stats| &stats.retries),
            ]),
        );
        let outcomes: Vec<_> = QueryOutcome::ALL
            .iter()
            .zip(&self.outcomes)
            .map(|(outcome, count)| (format!("{{outcome=\"{}\"}}", outcome.label()), load(count).to_string()))
            .collect();
        metric(
            "pintaildb_queries_total",
            "counter",
            "Queries that ended, by outcome: ok, error, interrupted (cancelled or timed out), rejected (waited too long for their turn).",
            &outcomes,
        );
        let mut cumulative = 0;
        let mut histogram = Vec::new();
        for (index, count) in self.duration_counts.iter().enumerate() {
            cumulative += load(count);
            let bound = DURATION_BUCKETS
                .get(index)
                .map_or_else(|| "+Inf".to_string(), |b| b.to_string());
            histogram.push((format!("_bucket{{le=\"{bound}\"}}"), cumulative.to_string()));
        }
        histogram.push((
            "_sum".into(),
            format!("{:.6}", load(&self.duration_micros) as f64 / 1e6),
        ));
        histogram.push(("_count".into(), cumulative.to_string()));
        metric(
            "pintaildb_query_duration_seconds",
            "histogram",
            "How long queries ran, from their turn to their last row sent.",
            &histogram,
        );
        metric(
            "pintaildb_result_rows_total",
            "counter",
            "Result rows sent to clients.",
            &one(load(&self.rows).to_string()),
        );
        metric(
            "pintaildb_result_bytes_total",
            "counter",
            "Bytes of the result rows sent to clients, as the protocol encodes their values.",
            &one(load(&self.bytes).to_string()),
        );
        metric(
            "pintaildb_backups_total",
            "counter",
            "Backups of one database each, by outcome ([backup]).",
            &[
                ("{outcome=\"ok\"}".into(), load(&self.backups[0]).to_string()),
                ("{outcome=\"failed\"}".into(), load(&self.backups[1]).to_string()),
            ],
        );
        metric(
            "pintaildb_databases_open",
            "gauge",
            "Databases the server has open.",
            &one(gauges.databases.to_string()),
        );
        out
    }
}

/// A query waiting for its turn; it stops counting as queued when dropped.
pub struct Queued<'a>(&'a Metrics);

impl Drop for Queued<'_> {
    fn drop(&mut self) {
        self.0.queued.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gauges() -> Gauges {
        Gauges {
            sessions: 2,
            max_connections: 100,
            running: 1,
            max_running_queries: 8,
            databases: 1,
            uptime: Duration::from_secs(3),
            memory: Vec::new(),
            remote: Vec::new(),
            cluster: None,
        }
    }

    #[test]
    fn durations_fall_into_cumulative_buckets() {
        let metrics = Metrics::default();
        metrics.query(QueryOutcome::Ok, Some(Duration::from_millis(3)));
        metrics.query(QueryOutcome::Ok, Some(Duration::from_millis(700)));
        metrics.query(QueryOutcome::Interrupted, Some(Duration::from_secs(1000)));
        metrics.query(QueryOutcome::Rejected, None);
        let text = metrics.render(&gauges());
        for line in [
            "pintaildb_query_duration_seconds_bucket{le=\"0.001\"} 0",
            "pintaildb_query_duration_seconds_bucket{le=\"0.005\"} 1",
            "pintaildb_query_duration_seconds_bucket{le=\"1\"} 2",
            "pintaildb_query_duration_seconds_bucket{le=\"300\"} 2",
            "pintaildb_query_duration_seconds_bucket{le=\"+Inf\"} 3",
            "pintaildb_query_duration_seconds_count 3",
            "pintaildb_query_duration_seconds_sum 1000.703000",
            "pintaildb_queries_total{outcome=\"ok\"} 2",
            "pintaildb_queries_total{outcome=\"interrupted\"} 1",
            "pintaildb_queries_total{outcome=\"rejected\"} 1",
            "pintaildb_sessions 2",
            "pintaildb_queries_running 1",
        ] {
            assert!(text.contains(&format!("{line}\n")), "{line} not in\n{text}");
        }
    }

    #[test]
    fn remote_counters_are_per_database() {
        let stats = std::sync::Arc::new(pintaildb::RemoteStats::default());
        stats.count(Some(206), 1000, 0, 2);
        stats.count(Some(403), 50, 0, 0);
        stats.count(None, 0, 10, 3);
        let text = Metrics::default().render(&Gauges {
            remote: vec![("sales".into(), stats)],
            ..gauges()
        });
        for line in [
            "pintaildb_remote_bytes_total{database=\"sales\",direction=\"read\"} 1050",
            "pintaildb_remote_bytes_total{database=\"sales\",direction=\"written\"} 10",
            "pintaildb_remote_requests_total{database=\"sales\",outcome=\"ok\"} 1",
            "pintaildb_remote_requests_total{database=\"sales\",outcome=\"error\"} 2",
            "pintaildb_remote_requests_total{database=\"sales\",outcome=\"retried\"} 5",
        ] {
            assert!(text.contains(&format!("{line}\n")), "{line} not in\n{text}");
        }
    }

    #[test]
    fn the_queued_gauge_follows_its_guards() {
        let metrics = Metrics::default();
        let first = metrics.queued();
        let second = metrics.queued();
        assert!(metrics.render(&gauges()).contains("pintaildb_queries_queued 2\n"));
        drop(first);
        drop(second);
        assert!(metrics.render(&gauges()).contains("pintaildb_queries_queued 0\n"));
    }

    #[test]
    fn sizes_as_pintail_prints_them_become_bytes() {
        assert_eq!(parse_bytes("0 bytes"), Some(0));
        assert_eq!(parse_bytes("256.0 KiB"), Some(262_144));
        assert_eq!(parse_bytes("476.8 MiB"), Some(499_961_037));
        assert_eq!(parse_bytes("3.7 GiB"), Some(3_972_844_749));
        assert_eq!(parse_bytes("500 MB"), Some(500_000_000));
        assert_eq!(parse_bytes("Unlimited"), None);
        assert_eq!(parse_bytes("-1 MiB"), None);
    }
}
