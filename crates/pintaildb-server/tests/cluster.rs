//! A cluster of worker processes (`pintaildb-server worker`): the fragments of a query run on them with the rows and
//! the errors the query has in one process, a query that is interrupted stops on them, one that dies is
//! replaced by those left, or by this process, and with TLS only the cluster's own processes take part.

use pintaildb::{Connection, Database};
use pintaildb_cluster::{Cluster, SecurityOptions, TlsFiles};
use pintaildb_core::execution::exchange::forced::{JoinStrategy, with_forced_join_strategy, with_forced_partitions};
use pintaildb_core::execution::exchange::workers::Workers;
use pintaildb_httpfs::test_server::{S3Credentials, TestServer};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;
use std::time::{Duration, Instant};

const SECRET: &str = "a secret of the cluster's tests";
const LONG_QUERY: &str = "SELECT i % 7 AS g, count(*) FROM range(1000000000000) t(i) GROUP BY g";

/// No query of these tests takes so long, unless something is wrong.
const TIME_LIMIT: &str = "SET max_execution_time = 120000";

fn secret() -> String {
    SECRET.replace(' ', "-")
}

fn plain(secret: &str) -> SecurityOptions {
    SecurityOptions {
        secret: secret.to_string(),
        tls: None,
    }
}

/// TLS with the certificate `cert` and the CA `ca` of `tests/tls`.
fn tls(cert: &str, ca: &str, name: Option<&str>) -> SecurityOptions {
    let file = |name: String| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/tls").join(name);
    SecurityOptions {
        secret: secret(),
        tls: Some(TlsFiles {
            ca: file(format!("{ca}.crt")),
            cert: file(format!("{cert}.crt")),
            key: file(format!("{cert}.key")),
            name: name.map(str::to_string),
        }),
    }
}

/// A worker process, which ends with the test.
struct WorkerProcess(Child);

impl WorkerProcess {
    fn start(coordinator: SocketAddr, security: &SecurityOptions, more: &[&str]) -> Self {
        Self::start_on(2, coordinator, security, more)
    }

    fn start_on(threads: usize, coordinator: SocketAddr, security: &SecurityOptions, more: &[&str]) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_pintaildb-server"));
        command
            .args(["worker", "--threads", &threads.to_string()])
            .args(["--coordinator", &coordinator.to_string()])
            .args(more)
            .env("PINTAILDB_CLUSTER_SECRET", &security.secret)
            // a worker uses no credentials of its own; these would show if it did
            .env("AWS_ACCESS_KEY_ID", "of-the-worker")
            .env("AWS_SECRET_ACCESS_KEY", "of-the-worker")
            .env("HOME", std::env::temp_dir().join("pintaildb-cluster-no-home"));
        if let Some(tls) = &security.tls {
            command.arg("--tls-ca").arg(&tls.ca);
            command.arg("--tls-cert").arg(&tls.cert);
            command.arg("--tls-key").arg(&tls.key);
            if let Some(name) = &tls.name {
                command.arg("--tls-name").arg(name);
            }
        }
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Self(child)
    }

    /// What the worker said until it ended by itself, with an error.
    fn fails(mut self) -> String {
        let until = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < until, "the worker still runs");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(status.code(), Some(1));
        self.said()
    }

    /// Waits until the worker, which goes on, says `what`.
    fn says(&mut self, what: &str) {
        let mut lines = std::io::BufRead::lines(std::io::BufReader::new(self.0.stderr.take().unwrap()));
        let (sender, receiver) = std::sync::mpsc::channel();
        let wanted = what.to_string();
        std::thread::spawn(move || {
            let mut said = String::new();
            let found = lines.by_ref().map_while(Result::ok).any(|line| {
                said = format!("{said}{line}\n");
                line.contains(&wanted)
            });
            let _ = sender.send((found, said));
        });
        let (found, said) = receiver.recv_timeout(Duration::from_secs(60)).unwrap_or_default();
        assert!(found, "not {what:?}, but: {said}");
    }

    #[cfg(unix)]
    fn signal(&self, signal: &str) {
        let id = self.0.id().to_string();
        assert!(Command::new("kill").args([signal, &id]).status().unwrap().success());
    }

    /// Waits until the worker computes nothing any more.
    #[cfg(target_os = "linux")]
    fn rests(&self) {
        // the ticks (10 ms) it ran in user and system mode, the 12th and 13th field after its name
        let ticks = || -> u64 {
            let stat = std::fs::read_to_string(format!("/proc/{}/stat", self.0.id())).unwrap();
            let fields = stat.rsplit(')').next().unwrap().split_whitespace().skip(11);
            fields.take(2).map(|ticks| ticks.parse::<u64>().unwrap()).sum()
        };
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let before = ticks();
            std::thread::sleep(Duration::from_millis(500));
            if ticks() - before < 10 {
                return;
            }
            assert!(Instant::now() < until, "the worker still computes");
        }
    }

    /// What the worker, which has ended, said.
    fn said(&mut self) -> String {
        let mut said = String::new();
        std::io::Read::read_to_string(self.0.stderr.as_mut().unwrap(), &mut said).unwrap();
        said
    }
}

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn cluster_with(workers: usize, security: &SecurityOptions) -> (Arc<Cluster>, Vec<WorkerProcess>) {
    let cluster = Cluster::listen("127.0.0.1:0".parse().unwrap(), security).unwrap();
    let processes = (0..workers)
        .map(|_| WorkerProcess::start(cluster.address(), security, &[]))
        .collect();
    assert!(
        cluster.wait_for_workers(workers, Duration::from_secs(60)),
        "{} of {workers} workers registered",
        cluster.worker_count()
    );
    (cluster, processes)
}

fn cluster(workers: usize) -> (Arc<Cluster>, Vec<WorkerProcess>) {
    cluster_with(workers, &plain(&secret()))
}

fn connection(cluster: &Arc<Cluster>) -> Connection {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection.set_workers(Some(Arc::clone(cluster) as Arc<dyn Workers>));
    // a test that goes wrong ends
    connection.query(TIME_LIMIT).unwrap();
    connection
}

fn run(connection: &mut Connection, sql: &str) -> pintaildb::Result<Vec<Vec<String>>> {
    let result = connection.query(sql)?;
    let mut rows: Vec<Vec<String>> = (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| {
                    let value = result.value(column, row).try_to_string();
                    value.unwrap_or_else(|_| "NULL".into())
                })
                .collect()
        })
        .collect();
    rows.sort();
    Ok(rows)
}

fn distributed(connection: &mut Connection, sql: &str) -> pintaildb::Result<Vec<Vec<String>>> {
    with_forced_partitions(Some(3), || run(connection, sql))
}

/// Each copy of a split scan reads its own share of the row groups, on however many threads its worker runs: one that
/// read all of them on one thread would count rows that others count too.
#[test]
fn workers_of_different_threads_read_each_row_once() {
    let security = plain(&secret());
    let cluster = Cluster::listen("127.0.0.1:0".parse().unwrap(), &security).unwrap();
    let _processes: Vec<WorkerProcess> = [1, 4, 1]
        .into_iter()
        .map(|threads| WorkerProcess::start_on(threads, cluster.address(), &security, &[]))
        .collect();
    assert!(cluster.wait_for_workers(3, Duration::from_secs(60)));
    let mut connection = connection(&cluster);
    let file = std::env::temp_dir().join(format!("pintaildb-cluster-threads-{}.parquet", std::process::id()));
    let at = file.display();
    let fill = "SELECT i, i % 7 AS g FROM range(100000) r(i)";
    connection
        .query(&format!("COPY ({fill}) TO '{at}' (ROW_GROUP_SIZE 5000)"))
        .unwrap();
    let sql = format!("SELECT g, count(*), sum(i), min(i) FROM '{at}' GROUP BY g");
    let expected = run(&mut connection, &sql).unwrap();
    // with files read ahead and without, which hand out the row groups in different ways
    for depth in [-1, 0] {
        connection.query(&format!("SET read_ahead_depth = {depth}")).unwrap();
        for copies in [2, 3, 5] {
            let sent = cluster.fragments_sent();
            let read = with_forced_partitions(Some(copies), || run(&mut connection, &sql)).unwrap();
            assert_eq!(read, expected, "{copies} copies, read_ahead_depth {depth}");
            assert!(cluster.fragments_sent() > sent);
        }
    }
    std::fs::remove_file(&file).ok();
}

#[test]
fn worker_processes_run_the_fragments_of_scans_of_files() {
    let (cluster, _processes) = cluster(2);
    let mut connection = connection(&cluster);
    let directory = std::env::temp_dir().join(format!("pintaildb-cluster-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let at = directory.display();
    connection
        .query(&format!(
            "COPY (SELECT i AS id, i % 7 AS g, i % 1000 AS v, CASE WHEN i % 5 = 0 THEN NULL ELSE 'name ' || (i % 11) \
             END AS s, to_timestamp(1699999200 + i * 3600) AS ts FROM range(200000) r(i)) \
             TO '{at}/t.parquet' (ROW_GROUP_SIZE 20000)"
        ))
        .unwrap();
    connection
        .query(&format!(
            "COPY (SELECT i AS g, 'group ' || i AS name FROM range(7) r(i)) TO '{at}/g.csv'"
        ))
        .unwrap();
    connection.query("LOAD icu").unwrap();
    connection.query("SET TimeZone = 'Asia/Kolkata'").unwrap();
    let queries = [
        format!("SELECT g, count(*), sum(v), max(s), avg(id) FROM '{at}/t.parquet' GROUP BY g"),
        format!("SELECT name, count(s) FROM '{at}/t.parquet' JOIN '{at}/g.csv' USING (g) GROUP BY name"),
        format!("SELECT a.s, count(*) FROM '{at}/t.parquet' a JOIN '{at}/t.parquet' b ON a.id = b.v GROUP BY a.s"),
        // every row comes back, more than an exchange holds at once
        format!("SELECT id, s, max(ts) FROM '{at}/t.parquet' GROUP BY id, s"),
        // the session's time zone goes with the fragment, and the worker has ICU
        format!("SELECT minute(ts) AS m, count(*) FROM '{at}/t.parquet' GROUP BY m"),
        "SELECT i % 10 AS g, sum(i) FROM range(100000) r(i) GROUP BY g".to_string(),
    ];
    for sql in &queries {
        let expected = run(&mut connection, sql).unwrap();
        for strategy in [JoinStrategy::Partitioned, JoinStrategy::Broadcast] {
            let sent = cluster.fragments_sent();
            let read = with_forced_join_strategy(strategy, || distributed(&mut connection, sql)).unwrap();
            assert!(read == expected, "{sql}: other rows on the workers");
            assert!(
                cluster.fragments_sent() > sent,
                "{sql}: its fragments went to the workers"
            );
        }
    }
    // the workers have no tables of this process: those queries run here
    connection
        .query("CREATE TABLE t AS SELECT i, i % 7 AS g FROM range(5000) r(i)")
        .unwrap();
    let sent = cluster.fragments_sent();
    let sql = "SELECT g, count(*) FROM t GROUP BY g";
    let expected = run(&mut connection, sql).unwrap();
    assert_eq!(distributed(&mut connection, sql).unwrap(), expected);
    assert_eq!(cluster.fragments_sent(), sent);
    std::fs::remove_dir_all(&directory).unwrap();
}

/// The Parquet scans of workers add up the groups of their row groups.
#[test]
fn workers_group_in_the_scans_of_files() {
    let (cluster, _processes) = cluster(2);
    let mut connection = connection(&cluster);
    let file = std::env::temp_dir().join(format!("pintaildb-cluster-groups-{}.parquet", std::process::id()));
    let at = file.display();
    connection
        .query(&format!(
            "COPY (SELECT 'flag ' || (i % 3) AS a, 'status ' || (i % 2) AS b, (i % 50)::DECIMAL(15, 2) AS q \
             FROM range(102400) r(i)) TO '{at}' (ROW_GROUP_SIZE 4096)"
        ))
        .unwrap();
    let sql = format!("SELECT a, b, count(*), sum(q), avg(q) FROM '{at}' GROUP BY a, b");
    connection.query("SET parquet_aggregate_in_scan = false").unwrap();
    let expected = run(&mut connection, &sql).unwrap();
    connection.query("SET parquet_aggregate_in_scan = true").unwrap();
    for copies in [2, 3, 5] {
        let sent = cluster.fragments_sent();
        let read = with_forced_partitions(Some(copies), || run(&mut connection, &sql)).unwrap();
        assert_eq!(read, expected, "{copies} copies");
        assert!(cluster.fragments_sent() > sent);
    }
    std::fs::remove_file(&file).ok();
}

/// Workers that opened different versions of a file, or another than the plan was made with, would read rows twice or
/// not at all: the query fails, and says why. A file written again as it was is no error, whatever its time.
#[test]
fn a_file_replaced_while_workers_read_it_ends_the_query() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (cluster, _processes) = cluster(2);
    let mut connection = connection(&cluster);
    let folder = Folder::new("replaced");
    for format in ["parquet", "csv"] {
        let file = folder.0.join(format!("t.{format}"));
        let at = file.display();
        connection
            .query(&format!("COPY (SELECT i, i % 7 AS g FROM range(50000) r(i)) TO '{at}'"))
            .unwrap();
        let content = std::fs::read(&file).unwrap();
        // (twice: one worker reads a CSV file whole, and a small one with one open)
        let sql = format!("SELECT a.g, count(*), sum(b.i) FROM '{at}' a JOIN '{at}' b USING (i) GROUP BY a.g");
        let expected = run(&mut connection, &sql).unwrap();
        connection
            .query(&format!("COPY (SELECT i, i % 7 AS g FROM range(20000) r(i)) TO '{at}'"))
            .unwrap();
        let shorter = std::fs::read(&file).unwrap();
        let of_shorter = run(&mut connection, &sql).unwrap();
        std::fs::write(&file, &content).unwrap();
        for _ in 0..5 {
            std::fs::write(folder.0.join("next"), &content).unwrap();
            std::fs::rename(folder.0.join("next"), &file).unwrap();
            assert_eq!(distributed(&mut connection, &sql).unwrap(), expected);
        }
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let next = folder.0.join("next");
                for content in [&shorter, &content].into_iter().cycle() {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    std::fs::write(&next, content).unwrap();
                    std::fs::rename(&next, &file).unwrap();
                }
            });
            // how many of the queries met both files; one that did not has the rows of either
            let mut refused = 0;
            let mut wrong = None;
            for _ in 0..200 {
                match distributed(&mut connection, &sql) {
                    Ok(rows) if rows == expected || rows == of_shorter => {}
                    Err(error)
                        if error
                            .message
                            .contains("was changed or replaced while the query was reading it") =>
                    {
                        refused += 1;
                    }
                    other => wrong = Some(other),
                }
                if refused == 3 || wrong.is_some() {
                    break;
                }
            }
            stop.store(true, Ordering::Relaxed);
            assert!(wrong.is_none(), "{format}: {wrong:?}");
            assert_eq!(refused, 3, "{format}");
        });
        std::fs::write(&file, &content).unwrap();
        assert_eq!(distributed(&mut connection, &sql).unwrap(), expected);
    }
    assert!(cluster.fragments_sent() > 0);
}

/// The operators and the rows of each in what `EXPLAIN ANALYZE` shows of `sql`, and the whole of it.
fn analyzed(connection: &mut Connection, sql: &str) -> (Vec<String>, String) {
    let plan = connection.query(&format!("EXPLAIN ANALYZE {sql}")).unwrap();
    let plan = (0..plan.row_count())
        .map(|row| plan.value(plan.column_count() - 1, row).try_to_string().unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    let lines = plan
        .lines()
        .map(|line| line.trim_matches(|c: char| !c.is_alphanumeric()));
    let rows = lines
        .filter(|line| line.ends_with(" rows"))
        .map(str::to_string)
        .collect();
    (rows, plan)
}

/// `EXPLAIN ANALYZE` shows the rows that the operators on the workers gave on: those the same plan gives on when its
/// fragments run in this process.
#[test]
fn explain_analyze_shows_what_the_workers_did() {
    let (cluster, _processes) = cluster(2);
    let mut here = Database::open_in_memory().unwrap().connect().unwrap();
    let mut connection = connection(&cluster);
    let folder = std::env::temp_dir().join(format!("pintaildb-cluster-analyze-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let at = folder.display();
    for file in 0..2 {
        here.query(&format!(
            "COPY (SELECT i AS id, i % 7 AS g, 'name ' || i % 11 AS s FROM range({file} * 60000, ({file} + 1) * 60000) \
             r(i)) TO '{at}/t{file}.parquet' (ROW_GROUP_SIZE 5000)"
        ))
        .unwrap();
    }
    let t = format!("'{at}/t*.parquet'");
    for sql in [
        format!("SELECT g, count(*), min(id) FROM {t} GROUP BY g"),
        format!("SELECT s, count(*) FROM {t} WHERE id % 3 = 0 GROUP BY s"),
        format!("SELECT a.s, count(*) FROM {t} a JOIN {t} b ON a.id = b.id WHERE b.g < 3 GROUP BY a.s"),
        // the scan adds up the groups itself
        format!("SELECT s, count(*) FROM {t} GROUP BY s"),
    ] {
        let sent = cluster.fragments_sent();
        let (on_workers, plan) = with_forced_partitions(Some(3), || analyzed(&mut connection, &sql));
        assert!(cluster.fragments_sent() > sent, "{sql}");
        let (in_process, expected) = with_forced_partitions(Some(3), || analyzed(&mut here, &sql));
        assert!(!on_workers.is_empty(), "{plan}");
        assert_eq!(on_workers, in_process, "{sql}\n{plan}\n{expected}");
        assert!(!on_workers.iter().any(|rows| rows == "0 rows"), "{sql}\n{plan}");
        assert!(plan.contains("Bytes Sent: "), "{plan}");
        assert!(plan.contains("Total Files Read: 2"), "{plan}");
        assert!(!plan.contains("not counted"), "{plan}");
    }
    // a query that has all it needs may end before its workers say what they did: then the plan says so
    for sql in [
        format!("SELECT id, s, count(*) FROM {t} GROUP BY id, s LIMIT 5"),
        format!("SELECT * FROM (SELECT id, s, count(*) AS c FROM {t} GROUP BY id, s) WHERE c = 1 LIMIT 5"),
    ] {
        let (rows, plan) = with_forced_partitions(Some(3), || analyzed(&mut connection, &sql));
        let counted = !rows.iter().any(|rows| rows == "0 rows");
        assert!(counted || plan.contains("not counted"), "{sql}\n{plan}");
    }
    // the profile in JSON has the same numbers
    let json = "EXPLAIN (ANALYZE, FORMAT JSON) SELECT g, count(*) FROM";
    let json = with_forced_partitions(Some(3), || run(&mut connection, &format!("{json} {t} GROUP BY g")));
    let json = json.unwrap().concat().join("\n");
    for part in [
        "FRAGMENT_GATHER",
        "\"total_rows_scanned\": 120000",
        "\"intermediate_rows\": 120000",
    ] {
        assert!(json.contains(part), "no {part}: {json}");
    }
    assert!(!json.contains("\"total_bytes_scanned\": 0,"), "{json}");
    // a query that fails on a worker gives its error
    let wrong = format!("EXPLAIN ANALYZE SELECT g, sum(s::INTEGER) FROM {t} GROUP BY g");
    let error = with_forced_partitions(Some(3), || run(&mut connection, &wrong)).unwrap_err();
    assert_eq!(error.kind, pintaildb::ErrorKind::Conversion, "{error}");
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn an_error_of_a_worker_is_the_error_of_the_query() {
    let (cluster, _processes) = cluster(2);
    let mut connection = connection(&cluster);
    let sql = "SELECT i % 3 AS g, sum(CAST(CASE WHEN i = 77777 THEN 'x' ELSE '1' END AS INTEGER)) \
               FROM range(100000) r(i) GROUP BY g";
    let expected = run(&mut connection, sql).unwrap_err();
    let sent = cluster.fragments_sent();
    let error = distributed(&mut connection, sql).unwrap_err();
    assert!(cluster.fragments_sent() > sent);
    assert_eq!((error.kind, &error.message), (expected.kind, &expected.message));
    // the workers go on
    let rows = distributed(
        &mut connection,
        "SELECT i % 2 AS g, count(*) FROM range(1000) r(i) GROUP BY g",
    )
    .unwrap();
    assert_eq!(rows, [["0", "500"], ["1", "500"]]);
}

#[test]
fn an_interrupted_query_stops_on_the_workers() {
    let (cluster, _processes) = cluster(2);
    let mut connection = connection(&cluster);
    let interrupt = connection.interrupt_handle();
    let started = Instant::now();
    let error = std::thread::scope(|scope| {
        scope.spawn(|| {
            while cluster.fragments_sent() == 0 {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(300));
            interrupt.interrupt();
        });
        distributed(&mut connection, LONG_QUERY).unwrap_err()
    });
    assert_eq!(error.kind, pintaildb::ErrorKind::Interrupt, "{error}");
    assert!(started.elapsed() < Duration::from_secs(30));
    let rows = distributed(
        &mut connection,
        "SELECT i % 2 AS g, count(*) FROM range(1000) r(i) GROUP BY g",
    )
    .unwrap();
    assert_eq!(rows, [["0", "500"], ["1", "500"]]);
}

/// Runs `run` on `cluster` while `dies`, one of its workers, does nothing: it is stopped before the query, whose
/// fragments therefore can't end without it, and killed once they were sent.
#[cfg(unix)]
fn with_a_worker_lost<T>(cluster: &Cluster, dies: WorkerProcess, run: impl FnOnce() -> T) -> T {
    with_workers_lost(cluster, vec![dies], run)
}

/// [`with_a_worker_lost`], where several die together.
#[cfg(unix)]
fn with_workers_lost<T>(cluster: &Cluster, dies: Vec<WorkerProcess>, run: impl FnOnce() -> T) -> T {
    dies.iter().for_each(|worker| worker.signal("-STOP"));
    let sent = cluster.fragments_sent();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let dies = dies;
            let until = Instant::now() + Duration::from_secs(60);
            while cluster.fragments_sent() == sent && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(200));
            drop(dies);
        });
        run()
    })
}

#[cfg(unix)]
#[test]
fn a_query_whose_worker_dies_runs_again_on_those_left() {
    let (cluster, mut processes) = cluster(2);
    let mut connection = connection(&cluster);
    let file = std::env::temp_dir().join(format!("pintaildb-cluster-lost-{}.parquet", std::process::id()));
    let at = file.display();
    connection
        .query(&format!(
            "COPY (SELECT i, i % 7 AS g FROM range(100000) r(i)) TO '{at}' (ROW_GROUP_SIZE 5000)"
        ))
        .unwrap();
    connection
        .query("CREATE TABLE t (g BIGINT, c BIGINT, s HUGEINT)")
        .unwrap();
    let query = format!("SELECT g, count(*) AS c, sum(i) AS s FROM '{at}' GROUP BY g");
    let expected = run(&mut connection, &query).unwrap();
    // also what writes the rows writes them once
    for (sql, written) in [(query.clone(), false), (format!("INSERT INTO t {query}"), true)] {
        let sent = cluster.fragments_sent();
        distributed(&mut connection, &sql).unwrap();
        let once = cluster.fragments_sent() - sent;
        connection.query("DELETE FROM t").unwrap();
        let dies = processes.pop().unwrap();
        let sent = cluster.fragments_sent();
        let rows = with_a_worker_lost(&cluster, dies, || distributed(&mut connection, &sql)).unwrap();
        assert_eq!(cluster.fragments_sent() - sent, 2 * once, "{sql}: all of it ran again");
        let rows = match written {
            true => run(&mut connection, "FROM t").unwrap(),
            false => rows,
        };
        assert_eq!(rows, expected, "{sql}");
        assert_eq!(cluster.worker_count(), 1);
        // the next runs on the one that is left
        let sent = cluster.fragments_sent();
        assert_eq!(distributed(&mut connection, &query).unwrap(), expected);
        assert!(cluster.fragments_sent() > sent);
        processes.push(WorkerProcess::start(cluster.address(), &plain(&secret()), &[]));
        assert!(cluster.wait_for_workers(2, Duration::from_secs(60)));
    }
    std::fs::remove_file(&file).ok();
}

/// Stop and a deadline end the run that comes after the loss of a worker, too.
#[cfg(unix)]
#[test]
fn a_query_that_runs_again_can_be_stopped() {
    let (cluster, mut processes) = cluster(2);
    let mut connection = connection(&cluster);
    // how many fragments one run of it is
    let file = std::env::temp_dir().join(format!("pintaildb-cluster-stop-{}.csv", std::process::id()));
    let copy = |query: &str| format!("COPY ({query}) TO '{}'", file.display());
    let sent = cluster.fragments_sent();
    distributed(&mut connection, &copy(&LONG_QUERY.replace("1000000000000", "1000"))).unwrap();
    let once = cluster.fragments_sent() - sent;
    std::fs::remove_file(&file).unwrap();
    for deadline in [false, true] {
        let setting = if deadline {
            "SET max_execution_time = 5000"
        } else {
            TIME_LIMIT
        };
        connection.query(setting).unwrap();
        let interrupt = connection.interrupt_handle();
        let started = Instant::now();
        let sent = cluster.fragments_sent();
        let again = || cluster.fragments_sent() - sent == 2 * once;
        let error = std::thread::scope(|scope| {
            if !deadline {
                scope.spawn(|| {
                    while !again() && started.elapsed() < Duration::from_secs(60) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    std::thread::sleep(Duration::from_millis(200));
                    interrupt.interrupt();
                });
            }
            let dies = processes.pop().unwrap();
            with_a_worker_lost(&cluster, dies, || distributed(&mut connection, &copy(LONG_QUERY))).unwrap_err()
        });
        assert_eq!(error.kind, pintaildb::ErrorKind::Interrupt, "{error}");
        assert!(again(), "it ran again before it was stopped");
        assert!(started.elapsed() < Duration::from_secs(30));
        assert!(!file.exists(), "a statement that was stopped leaves no file");
        // the one left stopped both runs
        #[cfg(target_os = "linux")]
        processes[0].rests();
        processes.push(WorkerProcess::start(cluster.address(), &plain(&secret()), &[]));
        assert!(cluster.wait_for_workers(2, Duration::from_secs(60)));
    }
}

/// A worker that does not answer is given up, though its process lives. When it goes on, in the middle of the second
/// run or after it, what it still has of the first reaches nobody, and it is a worker again.
#[cfg(unix)]
#[test]
fn a_worker_that_was_given_up_comes_back() {
    let (cluster, processes) = cluster(2);
    let mut connection = connection(&cluster);
    let sql = "SELECT i % 7 AS g, count(*), sum(i) FROM range(20000000) t(i) GROUP BY g";
    let expected = run(&mut connection, sql).unwrap();
    let sent = cluster.fragments_sent();
    assert_eq!(distributed(&mut connection, sql).unwrap(), expected);
    let once = cluster.fragments_sent() - sent;
    processes[1].signal("-STOP");
    let started = Instant::now();
    let sent = cluster.fragments_sent();
    let rows = std::thread::scope(|scope| {
        scope.spawn(|| {
            while cluster.fragments_sent() - sent < 2 * once && started.elapsed() < Duration::from_secs(60) {
                std::thread::sleep(Duration::from_millis(1));
            }
            processes[1].signal("-CONT");
        });
        distributed(&mut connection, sql).unwrap()
    });
    assert_eq!(rows, expected);
    assert_eq!(cluster.fragments_sent() - sent, 2 * once);
    assert!(started.elapsed() < Duration::from_secs(60));
    assert!(
        cluster.wait_for_workers(2, Duration::from_secs(60)),
        "it registered again"
    );
    #[cfg(target_os = "linux")]
    processes.iter().for_each(WorkerProcess::rests);
    assert_eq!(distributed(&mut connection, sql).unwrap(), expected);
}

/// With no worker left, the coordinator runs what was for them, as a query that no worker takes: with the files, the
/// credentials and the deadline of its session.
#[cfg(unix)]
#[test]
fn a_query_whose_workers_all_die_runs_in_the_coordinators_process() {
    let folder = Folder::new("all-lost");
    let server = object_store();
    for part in 0..3 {
        let name = format!("bucket/t/{part}.parquet");
        server.put(&name, folder.parquet(part * 10_000, 10_000));
    }
    let sql = "SELECT g, count(*) AS c, sum(i) AS s FROM 's3://bucket/t/*.parquet' GROUP BY g";
    // the only one; and two at once, of which only the first is known to be lost when the query fails
    for workers in [1, 2] {
        let (cluster, processes) = cluster(workers);
        let mut connection = connection(&cluster);
        connection.query(&s3_secret("s", &server, "")).unwrap();
        connection
            .query("CREATE TABLE t (g BIGINT, c BIGINT, s HUGEINT)")
            .unwrap();
        let expected = run(&mut connection, sql).unwrap();
        let insert = format!("INSERT INTO t {sql}");
        distributed(&mut connection, &insert).unwrap();
        connection.query("DELETE FROM t").unwrap();
        let once = cluster.fragments_sent();
        assert!(once > 0);
        let started = Instant::now();
        with_workers_lost(&cluster, processes, || distributed(&mut connection, &insert).unwrap());
        assert!(started.elapsed() < Duration::from_secs(60));
        assert_eq!(run(&mut connection, "FROM t").unwrap(), expected, "written once");
        assert_eq!(cluster.fragments_sent(), 2 * once, "nothing was sent again");
        assert_eq!(cluster.worker_count(), 0);
    }
}

#[cfg(unix)]
#[test]
fn a_query_that_the_coordinator_took_over_can_be_stopped() {
    let (cluster, processes) = cluster(1);
    let mut connection = connection(&cluster);
    connection.query("SET max_execution_time = 5000").unwrap();
    let started = Instant::now();
    let error = with_workers_lost(&cluster, processes, || {
        distributed(&mut connection, LONG_QUERY).unwrap_err()
    });
    assert_eq!(error.kind, pintaildb::ErrorKind::Interrupt, "{error}");
    assert!(started.elapsed() >= Duration::from_secs(4), "it ran on without workers");
    assert!(started.elapsed() < Duration::from_secs(30));
    assert_eq!(cluster.worker_count(), 0);
}

#[test]
fn a_worker_with_another_secret_is_refused() {
    let cluster = Cluster::listen("127.0.0.1:0".parse().unwrap(), &plain(&secret())).unwrap();
    let worker = WorkerProcess::start(cluster.address(), &plain("not-the-secret-of-the-cluster"), &[]);
    let said = worker.fails();
    assert!(said.contains("the cluster secret is missing or wrong"), "{said}");
    assert_eq!(cluster.worker_count(), 0);
}

#[test]
fn a_cluster_with_tls_runs_queries_between_its_processes() {
    // the certificates are for a name that every process goes by, or for the address it is called at
    for name in [Some("pintaildb-cluster"), None] {
        let (cluster, _processes) = cluster_with(2, &tls("cluster", "cluster-ca", name));
        let mut connection = connection(&cluster);
        // the two workers read from each other, and this process from both
        for sql in [
            "SELECT i % 1000 AS g, count(*), sum(i) FROM range(200000) r(i) GROUP BY g",
            "SELECT i, 'row ' || i FROM range(100000) r(i) GROUP BY ALL",
        ] {
            let expected = run(&mut connection, sql).unwrap();
            let sent = cluster.fragments_sent();
            assert!(
                distributed(&mut connection, sql).unwrap() == expected,
                "{sql}: other rows"
            );
            assert!(cluster.fragments_sent() > sent);
        }
    }
}

#[test]
fn tls_lets_in_only_the_certificates_of_the_clusters_ca() {
    let security = tls("cluster", "cluster-ca", Some("pintaildb-cluster"));
    let cluster = Cluster::listen("127.0.0.1:0".parse().unwrap(), &security).unwrap();
    let mut refused = [
        // no TLS at all, with the right secret
        ("no TLS", plain(&secret())),
        // a certificate of another CA, from a worker that trusts the coordinator's
        (
            "another CA's certificate",
            tls("other-cluster", "cluster-ca", Some("pintaildb-cluster")),
        ),
        // a worker that does not trust the coordinator
        (
            "another CA trusted",
            tls("cluster", "other-cluster-ca", Some("pintaildb-cluster")),
        ),
        // a coordinator by another name than its certificate's
        ("another name", tls("cluster", "cluster-ca", Some("another-cluster"))),
        // a certificate for servers only, of yet another CA
        (
            "a server's certificate",
            tls("server", "cluster-ca", Some("pintaildb-cluster")),
        ),
    ]
    .map(|(what, security)| (what, WorkerProcess::start(cluster.address(), &security, &[])));
    for (what, worker) in &mut refused {
        eprintln!("{what}");
        worker.says("could not register");
    }
    assert_eq!(cluster.worker_count(), 0);
    // one of the cluster's own gets in
    let _member = WorkerProcess::start(cluster.address(), &security, &[]);
    assert!(cluster.wait_for_workers(1, Duration::from_secs(60)));
}

#[test]
fn a_worker_checks_its_addresses_and_its_tls_before_it_starts() {
    let nowhere: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let said = WorkerProcess::start(nowhere, &plain(&secret()), &["--listen", "0.0.0.0:0"]).fails();
    assert!(said.contains("not a loopback address"), "{said}");
    let said = WorkerProcess::start("10.0.0.1:1".parse().unwrap(), &plain(&secret()), &[]).fails();
    assert!(said.contains("not a loopback address"), "{said}");
    let security = tls("cluster", "cluster-ca", None);
    let said = WorkerProcess::start(nowhere, &security, &["--listen", "0.0.0.0:0"]).fails();
    assert!(said.contains("at which address it is called"), "{said}");
    let elsewhere = "10.0.0.1:1".parse().unwrap();
    let said = WorkerProcess::start(elsewhere, &security, &[]).fails();
    assert!(said.contains("may be on another machine"), "{said}");
    let said = WorkerProcess::start(nowhere, &tls("no-such", "cluster-ca", None), &[]).fails();
    assert!(said.contains("no-such.crt"), "{said}");
}

#[test]
fn a_worker_keeps_to_its_own_memory_and_disk() {
    // 400,000 groups with texts, which take some 40 MB
    const GROUPS: &str = "SELECT count(*), max(n), min(t) FROM (
        SELECT 'a text of more than twelve bytes ' || i % 400000 AS t, count(*) AS n FROM range(800000) r(i) GROUP BY t)";
    let folder = std::env::temp_dir().join(format!("pintaildb-worker's-limits-{}", std::process::id()));
    let start = |more: &[&str]| {
        let security = plain(&secret());
        let cluster = Cluster::listen("127.0.0.1:0".parse().unwrap(), &security).unwrap();
        let more = [
            more,
            &["--memory-limit", "12MB", "--temp-directory", folder.to_str().unwrap()],
        ]
        .concat();
        let workers = [(); 2].map(|()| WorkerProcess::start(cluster.address(), &security, &more));
        assert!(cluster.wait_for_workers(2, Duration::from_secs(60)));
        (cluster, workers)
    };
    {
        let (cluster, _workers) = start(&[]);
        let rows = distributed(&mut connection(&cluster), GROUPS).unwrap();
        assert_eq!(rows, [["400000", "2", "a text of more than twelve bytes 0"]]);
        assert!(cluster.fragments_sent() > 0);
        assert!(folder.is_dir(), "they spilled where they were told to");
    }
    // the coordinator has memory enough: what fails is the worker
    let (cluster, _workers) = start(&["--max-temp-directory-size", "1MB"]);
    let error = distributed(&mut connection(&cluster), GROUPS).unwrap_err();
    assert!(error.message.contains("max_temp_directory_size"), "{error}");
    let _ = std::fs::remove_dir_all(folder);

    let nowhere: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let said = WorkerProcess::start(nowhere, &plain(&secret()), &["--memory-limit", "much"]).fails();
    assert!(said.contains("the worker's memory_limit"), "{said}");
}

#[test]
fn plans_with_the_memory_limits_that_are_set() {
    const GROUPS: &str = "SELECT count(*), max(n) FROM (SELECT i, count(*) AS n FROM range(1000000) r(i) GROUP BY i)";
    let security = plain(&secret());
    let cluster = Cluster::listen("127.0.0.1:0".parse().unwrap(), &security).unwrap();
    cluster.set_profile(Some(pintaildb_cluster::ClusterProfile::default()));
    let start = |limit: &str| WorkerProcess::start(cluster.address(), &security, &["--memory-limit", limit]);
    let _workers = ["300MB", "200MB"].map(start);
    assert!(cluster.wait_for_workers(2, Duration::from_secs(60)));
    let mut connection = connection(&cluster);
    connection.query("SET explain_output = 'optimized_only'").unwrap();
    let mut plan = |setting: &str| {
        connection.query(setting).unwrap();
        run(&mut connection, &format!("EXPLAIN {GROUPS}"))
            .unwrap()
            .concat()
            .join("\n")
    };
    // the session's own limit, and that of the worker with the least
    let small = plan("SET memory_limit = '4MB'");
    assert!(small.contains("4 MB here, 200 MB on a worker"), "{small}");
    assert!(!small.contains(" 0.0 MB spilled"), "{small}");
    let large = plan("SET memory_limit = '1GB'");
    assert!(large.contains("1000 MB here, 200 MB on a worker"), "{large}");
    assert!(large.contains(" 0.0 MB spilled"), "{large}");
    let unlimited = plan("SET memory_limit = 'none'");
    assert!(unlimited.contains("no limit here, 200 MB on a worker"), "{unlimited}");
    // a worker that joins counts from the next query on, and one that is gone no more
    let third = start("100MB");
    assert!(cluster.wait_for_workers(3, Duration::from_secs(60)));
    let joined = plan("SET memory_limit = '1GB'");
    assert!(joined.contains("1000 MB here, 100 MB on a worker"), "{joined}");
    drop(third);
    let until = Instant::now() + Duration::from_secs(60);
    while cluster.worker_count() > 2 {
        assert!(Instant::now() < until, "the worker that ended still counts");
        std::thread::sleep(Duration::from_millis(50));
    }
    let left = plan("SET memory_limit = '1GB'");
    assert!(left.contains("1000 MB here, 200 MB on a worker"), "{left}");
    // with nowhere to spill to, this process can't run what does not fit
    plan("SET temp_directory = ''");
    let nowhere = plan("SET memory_limit = '4MB'");
    assert!(nowhere.contains("nowhere to spill to"), "{nowhere}");
}

#[test]
fn a_worker_that_cannot_be_called_is_not_taken() {
    let security = plain(&secret());
    let cluster = Cluster::listen("127.0.0.1:0".parse().unwrap(), &security).unwrap();
    // nothing listens there
    let mut worker = WorkerProcess::start(cluster.address(), &security, &["--advertise", "127.0.0.1:1"]);
    worker.says("cannot call the worker at 127.0.0.1:1");
    assert_eq!(cluster.worker_count(), 0);
}

// elsewhere, the firewall of the machine may ask its user whether the worker may be called
#[cfg(target_os = "linux")]
#[test]
fn files_are_read_here_when_a_worker_may_be_on_another_machine() {
    // an address of this machine, but not a loopback one, as a worker elsewhere would have
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    // connecting a UDP socket sends nothing: it only picks the address
    if socket.connect("192.0.2.1:9").is_err() {
        return;
    }
    let own = SocketAddr::new(socket.local_addr().unwrap().ip(), 0).to_string();
    let security = tls("cluster", "cluster-ca", Some("pintaildb-cluster"));
    let cluster = Cluster::listen("127.0.0.1:0".parse().unwrap(), &security).unwrap();
    let folder = Folder::new("elsewhere");
    let server = object_store();
    server.put("bucket/t.parquet", folder.parquet(0, 10_000));
    let _worker = WorkerProcess::start(cluster.address(), &security, &["--listen", &own]);
    assert!(cluster.wait_for_workers(1, Duration::from_secs(60)));
    let mut connection = connection(&cluster);
    let file = std::env::temp_dir().join(format!("pintaildb-cluster-here-{}.csv", std::process::id()));
    connection
        .query(&format!("COPY (SELECT i FROM range(100) r(i)) TO '{}'", file.display()))
        .unwrap();
    let sql = format!("SELECT i % 2 AS g, count(*) FROM '{}' GROUP BY g", file.display());
    assert_eq!(distributed(&mut connection, &sql).unwrap(), [["0", "50"], ["1", "50"]]);
    assert_eq!(cluster.fragments_sent(), 0);
    // what reads no file goes there
    let rows = distributed(
        &mut connection,
        "SELECT i % 2 AS g, count(*) FROM range(1000) r(i) GROUP BY g",
    )
    .unwrap();
    assert_eq!(rows, [["0", "500"], ["1", "500"]]);
    assert!(cluster.fragments_sent() > 0);
    // an object store at a loopback address is another one there
    connection.query(&s3_secret("s", &server, "")).unwrap();
    let sent = cluster.fragments_sent();
    let sql = "SELECT g, count(*) FROM 's3://bucket/t.parquet' GROUP BY g";
    let expected = run(&mut connection, sql).unwrap();
    assert!(distributed(&mut connection, sql).unwrap() == expected);
    assert_eq!(cluster.fragments_sent(), sent);
    // what reads one that both find goes there
    let shared = TestServer::start_at(own.rsplit_once(':').unwrap().0);
    *shared.behaviour.credentials.lock().unwrap() = server.behaviour.credentials.lock().unwrap().clone();
    shared.put("bucket/t.parquet", folder.parquet(0, 10_000));
    let secret = s3_secret("s", &shared, "").replace("127.0.0.1", own.rsplit_once(':').unwrap().0);
    connection
        .query(&secret.replace("CREATE SECRET", "CREATE OR REPLACE SECRET"))
        .unwrap();
    assert!(distributed(&mut connection, sql).unwrap() == expected);
    assert!(cluster.fragments_sent() > sent);
    std::fs::remove_file(&file).unwrap();
}

/// A folder of a test, removed with it.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("pintaildb-cluster-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }

    /// A Parquet file of `rows` rows from `first`, in several row groups.
    fn parquet(&self, first: usize, rows: usize) -> Vec<u8> {
        let file = self.0.join(format!("{first}-{rows}.parquet"));
        let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
        connection
            .query(&format!(
                "COPY (SELECT i, i % 7 AS g FROM range({first}, {}) r(i)) TO '{}' (ROW_GROUP_SIZE 4096, COMPRESSION uncompressed)",
                first + rows,
                file.display()
            ))
            .unwrap();
        std::fs::read(&file).unwrap()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// An S3 that takes one key, whose requests have to be signed.
fn object_store() -> TestServer {
    let server = TestServer::start();
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "the-secret-key".into(),
        region: "eu-west-1".into(),
    });
    server
}

/// Sets the ETag of an object, which the server gives every object alike otherwise.
fn tag(server: &TestServer, object: &str, tag: &str) {
    let mut tags = server.behaviour.etags.lock().unwrap();
    tags.insert(format!("/{object}"), format!("\"{tag}\""));
}

fn s3_secret(name: &str, server: &TestServer, more: &str) -> String {
    format!(
        "CREATE SECRET {name} (TYPE s3, KEY_ID 'key', SECRET 'the-secret-key', REGION 'eu-west-1', \
         ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path'{more})",
        server.port
    )
}

/// The requests `server` let through for a signature in their URL, as only workers send them.
fn granted(server: &TestServer) -> usize {
    server.behaviour.presigned.load(SeqCst)
}

#[test]
fn workers_read_an_object_store_with_the_rights_of_the_session() {
    let folder = Folder::new("s3");
    let server = object_store();
    for part in 0..5 {
        server.put(
            &format!("bucket/t/{part}.parquet"),
            folder.parquet(part * 10_000, 10_000),
        );
    }
    server.put(
        "bucket/a b+c=1.csv",
        b"g,name\n0,zero\n1,one\n2,two\n3,three\n".to_vec(),
    );
    // a listing takes several requests
    server.behaviour.list_page_size.store(2, SeqCst);
    // the workers have no credentials
    let (cluster, _processes) = cluster(2);
    let mut connection = connection(&cluster);
    connection.query(&s3_secret("s", &server, "")).unwrap();
    // a token for web files, wherever they are, is not for the signed URLs of these
    connection
        .query("CREATE SECRET web (TYPE http, BEARER_TOKEN 'web-token')")
        .unwrap();
    let grouped = "SELECT g, count(*), sum(i) FROM 's3://bucket/t/*.parquet' GROUP BY g";
    for sql in [
        grouped,
        "SELECT name, count(*), sum(i) FROM 's3://bucket/t/*.parquet' JOIN 's3://bucket/a b+c=1.csv' USING (g) \
         GROUP BY name",
        "SELECT i, count(*) FROM read_parquet(['s3://bucket/t/0.parquet', 's3://bucket/t/4.parquet']) GROUP BY i",
    ] {
        let expected = run(&mut connection, sql).unwrap();
        let (sent, read) = (cluster.fragments_sent(), granted(&server));
        assert!(
            distributed(&mut connection, sql).unwrap() == expected,
            "{sql}: other rows"
        );
        assert!(
            cluster.fragments_sent() > sent,
            "{sql}: its fragments went to the workers"
        );
        assert!(granted(&server) > read, "{sql}: the workers read the files");
    }
    // an object that changes is read as it is now
    server.put("bucket/t/0.parquet", folder.parquet(100_000, 10_000));
    tag(&server, "bucket/t/0.parquet", "v2");
    let expected = run(&mut connection, grouped).unwrap();
    let sent = cluster.fragments_sent();
    assert!(distributed(&mut connection, grouped).unwrap() == expected);
    assert!(cluster.fragments_sent() > sent);
    // no request of a worker carried a key: the store would have let it through without a signature in the URL
    let requests = server.behaviour.requests.lock().unwrap();
    let targets = server.behaviour.targets.lock().unwrap();
    for ((_, headers), target) in requests.iter().zip(targets.iter()) {
        let signed = headers.iter().any(|(name, _)| name == "authorization");
        assert!(signed != target.contains("X-Amz-Signature="), "{target}");
        assert!(!target.contains("the-secret-key"));
        assert!(
            headers.iter().all(|(_, value)| !value.contains("web-token")),
            "{target}"
        );
    }
}

#[test]
fn a_session_reads_on_the_workers_only_what_it_may_read() {
    let folder = Folder::new("s3-rights");
    let (server, other) = (object_store(), object_store());
    server.put("bucket/t.parquet", folder.parquet(70_000, 10_000));
    server.put("bucket/private/t.parquet", folder.parquet(70_000, 10_000));
    // another store has another object by the same name, of the same size and with the same tag
    other.put("bucket/t.parquet", folder.parquet(80_000, 10_000));
    assert_eq!(
        folder.parquet(70_000, 10_000).len(),
        folder.parquet(80_000, 10_000).len()
    );
    let (cluster, _processes) = cluster(1);
    let sql = "SELECT g, count(*), sum(i) FROM 's3://bucket/t.parquet' GROUP BY g";
    let [mut first, mut second, mut stranger] = [(); 3].map(|()| connection(&cluster));
    first.query(&s3_secret("s", &server, "")).unwrap();
    second.query(&s3_secret("s", &other, "")).unwrap();
    // each session reads the store its secret names, one after the other on the same worker
    for _ in 0..2 {
        for connection in [&mut first, &mut second] {
            let expected = run(connection, sql).unwrap();
            let sent = cluster.fragments_sent();
            assert!(distributed(connection, sql).unwrap() == expected, "other rows");
            assert!(cluster.fragments_sent() > sent);
        }
    }
    // the worker read the file for others; that gives this one no right to it
    let sent = cluster.fragments_sent();
    let wrong = s3_secret("s", &server, "").replace("the-secret-key", "another-key");
    stranger.query(&wrong).unwrap();
    let here = run(&mut stranger, sql).unwrap_err();
    assert_eq!(distributed(&mut stranger, sql).unwrap_err().message, here.message);
    assert_eq!(cluster.fragments_sent(), sent);
    // a part of the bucket that another secret is for is read with that one
    let both = "SELECT g, count(*) FROM read_parquet(['s3://bucket/t.parquet', 's3://bucket/private/t.parquet']) \
                GROUP BY g";
    let scoped = s3_secret("p", &server, ", SCOPE 's3://bucket/private'");
    first.query(&scoped.replace("the-secret-key", "another-key")).unwrap();
    assert!(distributed(&mut first, both).is_err());
    first.query("DROP SECRET p").unwrap();
    first.query(&scoped).unwrap();
    let expected = run(&mut first, both).unwrap();
    let sent = cluster.fragments_sent();
    assert!(distributed(&mut first, both).unwrap() == expected);
    assert!(cluster.fragments_sent() > sent);
}

#[test]
fn what_cannot_be_granted_is_read_here() {
    let folder = Folder::new("s3-here");
    let server = TestServer::start();
    server.put("bucket/t.parquet", folder.parquet(0, 10_000));
    let (cluster, _processes) = cluster(1);
    let s3 = "SELECT g, count(*) FROM 's3://bucket/t.parquet' GROUP BY g";
    let web = format!(
        "SELECT g, count(*) FROM '{}' GROUP BY g",
        server.url("bucket/t.parquet")
    );
    let secret = s3_secret("s", &server, "");
    let more = |more: &str| s3_secret("s", &server, more);
    let expected = {
        let mut connection = connection(&cluster);
        run(&mut connection, &web).unwrap()
    };
    for (what, sql, setup, goes) in [
        ("a signature is enough", s3, secret.clone(), true),
        (
            "anonymous",
            s3,
            secret.replace("KEY_ID 'key', SECRET 'the-secret-key', ", ""),
            true,
        ),
        ("a web file", &web, "SELECT 1".into(), true),
        (
            "a header of the session",
            &web,
            "SET extra_http_headers = MAP {'x-token': 'mine'}".into(),
            false,
        ),
        (
            "a web secret",
            &web,
            "CREATE SECRET h (TYPE http, BEARER_TOKEN 'mine')".into(),
            false,
        ),
        (
            "a header of the secret",
            s3,
            more(", EXTRA_HTTP_HEADERS MAP {'x-token': 'mine'}"),
            false,
        ),
        ("no check of certificates", s3, more(", VERIFY_SSL false"), false),
    ] {
        let mut connection = connection(&cluster);
        connection.query("LOAD httpfs").unwrap();
        connection
            .query(&setup)
            .unwrap_or_else(|error| panic!("{what}: {error}"));
        let sent = cluster.fragments_sent();
        assert!(
            distributed(&mut connection, sql).unwrap() == expected,
            "{what}: other rows"
        );
        assert_eq!(cluster.fragments_sent() > sent, goes, "{what}");
    }
}

#[test]
fn the_rights_of_a_long_query_are_renewed() {
    let folder = Folder::new("s3-long");
    let server = object_store();
    let (cluster, _processes) = cluster(1);
    let mut connection = connection(&cluster);
    connection.query(&s3_secret("s", &server, "")).unwrap();
    for part in 0..3 {
        server.put(&format!("bucket/t/{part:02}.parquet"), folder.parquet(part * 100, 100));
    }
    // a store that answers so slowly that what a worker asks for after a file's footer, it asks too late for the first
    // rights
    cluster.set_granted_seconds(2);
    let sql = "SELECT g, count(*), sum(i) FROM 's3://bucket/t/*.parquet' GROUP BY g";
    let expected = run(&mut connection, sql).unwrap();
    server.behaviour.get_delay_ms.store(3200, SeqCst);
    let (begun, sent) = (Instant::now(), cluster.fragments_sent());
    assert!(distributed(&mut connection, sql).unwrap() == expected);
    assert!(cluster.fragments_sent() > sent);
    // else it shows nothing
    assert!(begun.elapsed() > Duration::from_secs(3), "{:?}", begun.elapsed());
}

/// A server of databases `one` and `two`, each with a user of its name, that is the coordinator of a cluster.
async fn server(target_ms: u64) -> (Arc<pintaildb_server::Server>, SocketAddr, Folder) {
    server_with(target_ms, true, &format!("server-{target_ms}"), "").await
}

/// [`server`] with the sections `more` in its configuration.
async fn server_with(
    target_ms: u64,
    external_access: bool,
    name: &str,
    more: &str,
) -> (Arc<pintaildb_server::Server>, SocketAddr, Folder) {
    use std::os::unix::fs::PermissionsExt;
    let folder = Folder::new(name);
    let secret_file = folder.0.join("secret");
    std::fs::write(&secret_file, secret()).unwrap();
    std::fs::set_permissions(&secret_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut text = format!(
        "listen = \"127.0.0.1:0\"\nplaintext = true\nexternal_access = {external_access}\n\
         [cluster]\nlisten = \"127.0.0.1:0\"\nsecret_file = {secret_file:?}\ntarget_ms = {target_ms}\n"
    );
    for name in ["one", "two"] {
        let (salt, salted) = pintaildb_server::hash_password(name);
        let hex = pintaildb_server::config::to_hex;
        text += &format!(
            "[[users]]\nname = \"{name}\"\nsalt = \"{}\"\nsalted_password = \"{}\"\ndatabases = [\"{name}\"]\n",
            hex(&salt),
            hex(&salted)
        );
    }
    text += more;
    let file = folder.0.join("server.toml");
    std::fs::write(&file, text).unwrap();
    let config = pintaildb_server::Config::load(&file).unwrap();
    let listener = tokio::net::TcpListener::bind(config.listen).await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = pintaildb_server::Server::new(config).unwrap();
    tokio::spawn(server.clone().serve(listener));
    (server, address, folder)
}

async fn client(address: SocketAddr, name: &str) -> tokio_postgres::Client {
    let login = format!(
        "host=127.0.0.1 port={} user={name} password={name} dbname={name}",
        address.port()
    );
    let (client, connection) = tokio_postgres::connect(&login, tokio_postgres::NoTls).await.unwrap();
    tokio::spawn(connection);
    client
}

async fn ask(client: &tokio_postgres::Client, sql: &str) -> Result<Vec<Vec<String>>, String> {
    let messages = client.simple_query(sql).await.map_err(|error| {
        error
            .as_db_error()
            .map_or(error.to_string(), |e| e.message().to_string())
    })?;
    let mut rows: Vec<Vec<String>> = messages
        .iter()
        .filter_map(|message| match message {
            tokio_postgres::SimpleQueryMessage::Row(row) => Some(
                (0..row.len())
                    .map(|at| row.get(at).unwrap_or("NULL").to_string())
                    .collect(),
            ),
            _ => None,
        })
        .collect();
    rows.sort();
    Ok(rows)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_sends_large_queries_to_its_workers_with_the_rights_of_its_users() {
    let files = Folder::new("server-files");
    // a store everyone may read, and one that takes only signed requests: users have no credentials to give
    let (store, private) = (TestServer::start(), object_store());
    for part in 0..3 {
        let name = format!("bucket/t/{part}.parquet");
        store.put(&name, files.parquet(part * 10_000, 10_000));
        private.put(&name, files.parquet(part * 10_000, 10_000));
    }
    let (server, address, _folder) = server(100).await;
    let cluster = server.cluster().unwrap().clone();
    let [one, two] = [client(address, "one").await, client(address, "two").await];
    for (client, store) in [(&one, &store), (&two, &private)] {
        let error = ask(client, &s3_secret("s", store, "")).await.unwrap_err();
        assert!(error.contains("takes no credentials"), "{error}");
        let reach = format!(
            "SET s3_endpoint = '127.0.0.1:{}'; SET s3_use_ssl = false; SET s3_url_style = 'path'; \
             SET s3_region = 'eu-west-1'",
            store.port
        );
        ask(client, &reach).await.unwrap();
    }
    let sql = "SELECT g, count(*), sum(i) FROM 's3://bucket/t/*.parquet' GROUP BY g";
    // without workers it runs here
    let expected = ask(&one, sql).await.unwrap();
    assert_eq!(expected.len(), 7);
    let processes: Vec<WorkerProcess> = (0..2)
        .map(|_| WorkerProcess::start(cluster.address(), &plain(&secret()), &[]))
        .collect();
    let waiting = cluster.clone();
    let registered = tokio::task::spawn_blocking(move || waiting.wait_for_workers(2, Duration::from_secs(60)));
    assert!(registered.await.unwrap());
    // and so it does with them, as this server takes far less than the target for it
    assert_eq!(ask(&one, sql).await.unwrap(), expected);
    assert_eq!(cluster.fragments_sent(), 0);
    // on a machine that is so slow and small that the query misses the target, the workers run it
    ask(&one, "SET threads = 1").await.unwrap();
    let slow = pintaildb_cluster::ClusterProfile {
        remote_scan_bytes_per_second: 1e4,
        target_seconds: 0.1,
        ..Default::default()
    };
    // unless the network is slower still
    cluster.set_profile(Some(pintaildb_cluster::ClusterProfile {
        network_bytes_per_second: 1.0,
        ..slow
    }));
    assert_eq!(ask(&one, sql).await.unwrap(), expected);
    assert_eq!(cluster.fragments_sent(), 0);
    cluster.set_profile(Some(slow));
    ask(&one, "SET explain_output = 'optimized_only'").await.unwrap();
    let plan = ask(&one, &format!("EXPLAIN {sql}")).await.unwrap().concat().concat();
    assert_eq!(cluster.fragments_sent(), 0);
    assert_eq!(ask(&one, sql).await.unwrap(), expected, "{plan}");
    let sent = cluster.fragments_sent();
    assert!(sent > 0, "{plan}");
    let metrics = server.render_metrics();
    assert!(metrics.contains("pintaildb_cluster_workers 2\n"), "{metrics}");
    assert!(metrics.contains(&format!("pintaildb_cluster_fragments_total {sent}\n")));
    // a store that wants a signature lets no user read, here or on the workers
    let error = ask(&two, sql).await.unwrap_err();
    assert!(error.contains("403"), "{error}");
    assert_eq!(cluster.fragments_sent(), sent);
    assert_eq!(granted(&private), 0);
    // what reads a table runs here, without exchanges
    ask(
        &one,
        "CREATE TABLE names AS SELECT i AS g, 'n' || i AS name FROM range(7) r(i)",
    )
    .await
    .unwrap();
    let mixed = "SELECT name, count(*) FROM 's3://bucket/t/*.parquet' JOIN names USING (g) GROUP BY name";
    let plan = ask(&one, &format!("EXPLAIN {mixed}")).await.unwrap().concat().concat();
    assert!(plan.contains("the workers cannot run this query"), "{plan}");
    assert_eq!(ask(&one, mixed).await.unwrap().len(), 7);
    assert_eq!(cluster.fragments_sent(), sent);
    // without workers again, the server goes on alone
    drop(processes);
    let until = Instant::now() + Duration::from_secs(30);
    while cluster.worker_count() > 0 {
        assert!(Instant::now() < until);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(ask(&one, sql).await.unwrap(), expected);
    assert_eq!(cluster.fragments_sent(), sent);
}

/// What `[[remote_files]]` lists, workers read, also where the server's statements read no other file, with URLs signed with the server's keys, for the database it is listed
/// for alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workers_read_the_listed_folders_with_the_keys_of_the_server() {
    use std::os::unix::fs::PermissionsExt;
    let files = Folder::new("listed-files");
    let store = object_store();
    for part in 0..3 {
        store.put(
            &format!("bucket/t/{part}.parquet"),
            files.parquet(part * 10_000, 10_000),
        );
    }
    let keys = files.0.join("keys.toml");
    std::fs::write(
        &keys,
        "access_key_id = \"key\"\nsecret_access_key = \"the-secret-key\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(0o600)).unwrap();
    let more = format!(
        "[s3]\nregion = \"eu-west-1\"\nendpoint = \"127.0.0.1:{}\"\nurl_style = \"path\"\nuse_ssl = false\n\
         credentials_file = {keys:?}\n[[remote_files]]\npaths = [\"s3://bucket/t\"]\ndatabases = [\"one\"]\n\
         [limits]\nthreads = 1\n",
        store.port
    );
    let (server, address, _folder) = server_with(100, false, "server-listed", &more).await;
    let cluster = server.cluster().unwrap().clone();
    let [one, two] = [client(address, "one").await, client(address, "two").await];
    let sql = "SELECT g, count(*), sum(i) FROM 's3://bucket/t/*.parquet' GROUP BY g";
    let expected = ask(&one, sql).await.unwrap();
    assert_eq!(expected.len(), 7);
    let _processes: Vec<WorkerProcess> = (0..2)
        .map(|_| WorkerProcess::start(cluster.address(), &plain(&secret()), &[]))
        .collect();
    let waiting = cluster.clone();
    let registered = tokio::task::spawn_blocking(move || waiting.wait_for_workers(2, Duration::from_secs(60)));
    assert!(registered.await.unwrap());
    // on a machine that gets so little from the store that the query misses the target
    cluster.set_profile(Some(pintaildb_cluster::ClusterProfile {
        storage_bytes_per_second: 1e4,
        target_seconds: 0.1,
        ..Default::default()
    }));
    assert_eq!(ask(&one, sql).await.unwrap(), expected);
    let (sent, read) = (cluster.fragments_sent(), granted(&store));
    assert!(sent > 0 && read > 0, "{sent} fragments, {read} signed reads");
    // the user of the other database
    let error = ask(&two, sql).await.unwrap_err();
    assert!(error.contains("disabled by configuration"), "{error}");
    assert_eq!((cluster.fragments_sent(), granted(&store)), (sent, read));
}
