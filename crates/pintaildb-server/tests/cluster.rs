//! A cluster of worker processes (`pintaildb-server worker`): the fragments of a query run on them with the rows and
//! the errors the query has in one process, a query that is interrupted stops on them, and one that dies is an error,
//! not a wait.

use pintaildb::{Connection, Database};
use pintaildb_cluster::Cluster;
use pintaildb_core::execution::exchange::forced::{JoinStrategy, with_forced_join_strategy, with_forced_partitions};
use pintaildb_core::execution::exchange::workers::Workers;
use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SECRET: &str = "a secret of the cluster's tests";
const LONG_QUERY: &str = "SELECT i % 7 AS g, count(*) FROM range(1000000000000) t(i) GROUP BY g";

fn secret() -> String {
    SECRET.replace(' ', "-")
}

/// A worker process, which ends with the test.
struct WorkerProcess(Child);

impl WorkerProcess {
    fn start(coordinator: SocketAddr, secret: &str) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_pintaildb-server"))
            .args(["worker", "--threads", "2", "--coordinator", &coordinator.to_string()])
            .env("PINTAILDB_CLUSTER_SECRET", secret)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Self(child)
    }
}

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn cluster(workers: usize) -> (Arc<Cluster>, Vec<WorkerProcess>) {
    let cluster = Cluster::listen("127.0.0.1:0".parse().unwrap(), &secret()).unwrap();
    let processes = (0..workers)
        .map(|_| WorkerProcess::start(cluster.address(), &secret()))
        .collect();
    assert!(
        cluster.wait_for_workers(workers, Duration::from_secs(60)),
        "{} of {workers} workers registered",
        cluster.worker_count()
    );
    (cluster, processes)
}

fn connection(cluster: &Arc<Cluster>) -> Connection {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection.set_workers(Some(Arc::clone(cluster) as Arc<dyn Workers>));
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

#[test]
fn a_query_fails_when_its_worker_dies_and_the_next_runs_on_those_left() {
    let (cluster, mut processes) = cluster(2);
    let mut connection = connection(&cluster);
    let started = Instant::now();
    let dies = processes.pop().unwrap();
    let error = std::thread::scope(|scope| {
        scope.spawn(|| {
            let dies = dies;
            while cluster.fragments_sent() == 0 {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(300));
            drop(dies);
        });
        distributed(&mut connection, LONG_QUERY).unwrap_err()
    });
    assert!(error.message.contains("the worker at"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(30));
    assert_eq!(cluster.worker_count(), 1);
    let sent = cluster.fragments_sent();
    let rows = distributed(
        &mut connection,
        "SELECT i % 2 AS g, count(*) FROM range(1000) r(i) GROUP BY g",
    )
    .unwrap();
    assert_eq!(rows, [["0", "500"], ["1", "500"]]);
    assert!(cluster.fragments_sent() > sent);
}

#[test]
fn a_worker_with_another_secret_is_refused() {
    let cluster = Cluster::listen("127.0.0.1:0".parse().unwrap(), &secret()).unwrap();
    let mut worker = WorkerProcess::start(cluster.address(), "not-the-secret-of-the-cluster");
    let until = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = worker.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < until, "the worker still runs");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(1));
    let mut said = String::new();
    std::io::Read::read_to_string(worker.0.stderr.as_mut().unwrap(), &mut said).unwrap();
    assert!(said.contains("the cluster secret is missing or wrong"), "{said}");
    assert_eq!(cluster.worker_count(), 0);
}
