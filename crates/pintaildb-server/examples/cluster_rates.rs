//! Times queries on 1 to N nodes, next to what the cost model takes them to do, so that its rates can be fitted
//! (`tools/cluster_rates.py`, which starts it). Each node is one worker process on the CPUs it is given; one node is
//! this process alone, on its own CPUs.
//!
//! `cluster_rates SERVER ROUNDS THREADS NODES CPUS FOLDER...`: SERVER is the `pintaildb-server` program, NODES the numbers
//! to time (`1,2,4,7`), CPUS the CPU list of each worker, separated by `/` (`1,9/2,10/...`), and each FOLDER holds the
//! TPC-H tables as Parquet files. Prints a line for each folder, query and number of nodes, separated by
//! tabs; `fragments` is what the workers ran, `kept` is above 0 where this process ran parts of the query itself, as
//! they could not, and `expected` is the time that the model takes the query to need. On Linux a run counts only if the
//! machine did nothing else just before and after it, unless `CLUSTER_RATES_BUSY` is set. `CLUSTER_RATES_QUERIES`
//! (`0,1,6`) times only these.

use pintaildb::{Connection, Database};
use pintaildb_cluster::{Cluster, SecurityOptions};
use pintaildb_core::execution::exchange::forced::{JoinStrategy, with_forced_join_strategy, with_forced_partitions};
use pintaildb_core::execution::exchange::workers::Workers;
use pintaildb_core::optimizer::distribute::BROADCAST_CAP_BYTES;
use pintaildb_core::optimizer::distribute_cost::{ClusterProfile, take_last_choice, with_cluster_profile};
use pintaildb_core::planner::fragment::take_counts;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

const TABLES: [&str; 8] = [
    "customer", "lineitem", "nation", "orders", "part", "partsupp", "region", "supplier",
];

struct WorkerProcess(Child);

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn time(connection: &mut Connection, sql: &str) -> (f64, usize) {
    // a machine that is short of memory or CPUs can lose a worker, which registers again
    for attempt in 0.. {
        let start = Instant::now();
        match connection.query(sql) {
            Ok(result) => return (start.elapsed().as_secs_f64(), result.row_count()),
            Err(error) if attempt < 5 && error.message.contains("worker at") => {
                eprintln!("again after {:.1} s: {error}", start.elapsed().as_secs_f64());
                std::thread::sleep(Duration::from_secs(8));
            }
            Err(error) => panic!("{sql}: {error}"),
        }
    }
    unreachable!("the last attempt returns or fails")
}

/// The time all CPUs spent working, and all of their time, so far (`/proc/stat`).
fn cpu_times() -> Option<(u64, u64)> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let times: Vec<u64> = stat
        .lines()
        .next()?
        .split_whitespace()
        .skip(1)
        .flat_map(str::parse)
        .collect();
    let all: u64 = times.iter().take(8).sum();
    // idle, and waiting for a disk
    Some((all - times.get(3)? - times.get(4)?, all))
}

/// Whether the machine does nothing else: its CPUs, over a tenth of a second in which this program is idle.
fn quiet() -> bool {
    if std::env::var_os("CLUSTER_RATES_BUSY").is_some() {
        return true;
    }
    let Some(before) = cpu_times() else { return true };
    std::thread::sleep(Duration::from_millis(100));
    cpu_times().is_some_and(|after| (after.0 - before.0) * 100 <= (after.1 - before.1) * 5)
}

/// What `run` gives in a time when the machine does nothing else, before it and after it.
fn undisturbed<T>(mut run: impl FnMut() -> T) -> T {
    loop {
        if !quiet() {
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        let result = run();
        if quiet() {
            return result;
        }
    }
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let [server, rounds, threads, nodes, cpus, folders @ ..] = arguments.as_slice() else {
        eprintln!("usage: cluster_rates SERVER ROUNDS THREADS NODES CPUS FOLDER...");
        std::process::exit(2);
    };
    let rounds: usize = rounds.parse().expect("ROUNDS is a number");
    let threads: usize = threads.parse().expect("THREADS is a number");
    let nodes: Vec<usize> = nodes
        .split(',')
        .map(|n| n.parse().expect("NODES are numbers"))
        .collect();
    let most = nodes.iter().copied().max().expect("at least one number of nodes");
    let security = SecurityOptions {
        secret: format!("cluster-rates-of-process-{}", std::process::id()),
        tls: None,
    };
    let cluster = Cluster::listen("127.0.0.1:0".parse().unwrap(), &security).unwrap();
    let workers: Vec<WorkerProcess> = cpus
        .split('/')
        .map(|cpus| {
            let child = Command::new("taskset")
                .args([
                    "-c",
                    cpus,
                    server,
                    "worker",
                    "--threads",
                    &threads.to_string(),
                    "--coordinator",
                ])
                .arg(cluster.address().to_string())
                .env("PINTAILDB_CLUSTER_SECRET", &security.secret)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("a worker starts");
            WorkerProcess(child)
        })
        .collect();
    assert!(most <= workers.len(), "each node has the CPUs of a worker");
    assert!(
        cluster.wait_for_workers(workers.len(), Duration::from_secs(30)),
        "the workers registered"
    );
    println!(
        "folder\tquery\tnodes\tfragments\tkept\tseconds\tserial_scan\tsplit_scan\tserial_rows\tsplit_rows\texchanged\tmemory\tserial_grouped\tsplit_grouped\tsent_groups\texpected"
    );
    for folder in folders {
        let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
        connection.query(&format!("SET threads = {threads}")).unwrap();
        for table in TABLES {
            let view = format!("CREATE VIEW {table} AS SELECT * FROM '{folder}/{table}.parquet'");
            connection.query(&view).unwrap();
        }
        let queries = connection
            .query("SELECT query FROM tpch_queries() ORDER BY query_nr")
            .unwrap();
        // query 0 has nearly no work: what it takes longer on workers is what starting and ending a run takes
        let queries: Vec<String> = std::iter::once("SELECT n_regionkey, count(*) FROM nation GROUP BY ALL".to_string())
            .chain((0..queries.row_count()).map(|row| queries.value(0, row).try_to_string().unwrap()))
            .collect();
        let only: Option<Vec<usize>> = std::env::var("CLUSTER_RATES_QUERIES")
            .ok()
            .map(|numbers| numbers.split(',').map(|n| n.parse().expect("query numbers")).collect());
        for (number, sql) in queries.iter().enumerate() {
            if only.as_ref().is_some_and(|only| !only.contains(&number)) {
                continue;
            }
            // every number of nodes misses a target of 0, so all of them are estimated
            let every = ClusterProfile {
                nodes: most,
                threads,
                threads_here: threads,
                target_seconds: 0.0,
                ..ClusterProfile::default()
            };
            connection.set_workers(None);
            with_cluster_profile(Some(every), || time(&mut connection, sql));
            let estimates = take_last_choice().map(|choice| choice.estimates).unwrap_or_default();
            let mut best = vec![f64::INFINITY; nodes.len()];
            let mut fragments = vec![0; nodes.len()];
            let mut kept = vec![0; nodes.len()];
            let mut rows = None;
            for _ in 0..rounds {
                for (at, &nodes) in nodes.iter().enumerate() {
                    let sent = cluster.fragments_sent();
                    take_counts();
                    connection.set_workers((nodes > 1).then(|| Arc::clone(&cluster) as Arc<dyn Workers>));
                    let (seconds, count) = undisturbed(|| match nodes {
                        1 => time(&mut connection, sql),
                        _ => with_forced_join_strategy(JoinStrategy::Cap(BROADCAST_CAP_BYTES), || {
                            with_forced_partitions(Some(nodes), || time(&mut connection, sql))
                        }),
                    });
                    fragments[at] = cluster.fragments_sent() - sent;
                    kept[at] = take_counts().1;
                    assert_eq!(*rows.get_or_insert(count), count, "query {number} on {nodes} nodes");
                    best[at] = best[at].min(seconds);
                }
            }
            for (at, &nodes) in nodes.iter().enumerate() {
                let estimate = estimates
                    .iter()
                    .find(|estimate| estimate.nodes == nodes)
                    .unwrap_or_else(|| panic!("query {number} has an estimate for {nodes} nodes"));
                let work = estimate.work;
                println!(
                    "{folder}\t{number}\t{nodes}\t{}\t{}\t{:.5}\t{:.0}\t{:.0}\t{:.0}\t{:.0}\t{:.0}\t{:.0}\t{:.0}\t{:.0}\t{:.0}\t{:.5}",
                    fragments[at],
                    kept[at],
                    best[at],
                    work.serial_scan + work.serial_remote,
                    work.split_scan + work.split_remote,
                    work.serial_rows,
                    work.split_rows,
                    work.exchanged,
                    work.memory,
                    work.serial_grouped,
                    work.split_grouped,
                    work.sent_groups,
                    estimate.seconds
                );
            }
        }
    }
}
