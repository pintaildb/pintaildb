//! A cluster of worker processes (`pintaildb-server worker`): the fragments of a query run on them with the rows and
//! the errors the query has in one process, a query that is interrupted stops on them, one that dies is an error, not
//! a wait, and with TLS only the cluster's own processes take part.

use pintaildb::{Connection, Database};
use pintaildb_cluster::{Cluster, SecurityOptions, TlsFiles};
use pintaildb_core::execution::exchange::forced::{JoinStrategy, with_forced_join_strategy, with_forced_partitions};
use pintaildb_core::execution::exchange::workers::Workers;
use pintaildb_httpfs::test_server::{S3Credentials, TestServer};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SECRET: &str = "a secret of the cluster's tests";
const LONG_QUERY: &str = "SELECT i % 7 AS g, count(*) FROM range(1000000000000) t(i) GROUP BY g";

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
        let mut command = Command::new(env!("CARGO_BIN_EXE_pintaildb-server"));
        command
            .args(["worker", "--threads", "2", "--coordinator", &coordinator.to_string()])
            .args(more)
            .env("PINTAILDB_CLUSTER_SECRET", &security.secret)
            // no credentials but those a test gives: not the environment's, nor the persistent secrets of a home
            .env_remove("AWS_ACCESS_KEY_ID")
            .env_remove("AWS_SECRET_ACCESS_KEY")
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
    cluster_of(workers, security, &[])
}

fn cluster_of(workers: usize, security: &SecurityOptions, more: &[&str]) -> (Arc<Cluster>, Vec<WorkerProcess>) {
    let cluster = Cluster::listen("127.0.0.1:0".parse().unwrap(), security).unwrap();
    let processes = (0..workers)
        .map(|_| WorkerProcess::start(cluster.address(), security, more))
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
    let init = folder.private("init.sql", &s3_secret("s", &server, ""));
    let _worker = WorkerProcess::start(cluster.address(), &security, &["--listen", &own, "--init", &init]);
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
    // and so does what reads an object store
    connection.query(&s3_secret("s", &server, "")).unwrap();
    let sent = cluster.fragments_sent();
    let sql = "SELECT g, count(*) FROM 's3://bucket/t.parquet' GROUP BY g";
    let expected = run(&mut connection, sql).unwrap();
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

    /// The SQL file `name` of it, that its owner alone can read; its path.
    fn private(&self, name: &str, sql: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let file = self.0.join(name);
        std::fs::write(&file, sql).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        file.to_str().unwrap().to_string()
    }

    /// A Parquet file of `rows` rows from `first`, in several row groups.
    fn parquet(&self, first: usize, rows: usize) -> Vec<u8> {
        let file = self.0.join(format!("{first}-{rows}.parquet"));
        let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
        connection
            .query(&format!(
                "COPY (SELECT i, i % 7 AS g FROM range({first}, {}) r(i)) TO '{}' (ROW_GROUP_SIZE 4096)",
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

#[test]
fn workers_read_an_object_store_with_their_own_credentials() {
    let folder = Folder::new("s3");
    let server = object_store();
    for part in 0..5 {
        server.put(
            &format!("bucket/t/{part}.parquet"),
            folder.parquet(part * 10_000, 10_000),
        );
    }
    server.put("bucket/g.csv", b"g,name\n0,zero\n1,one\n2,two\n3,three\n".to_vec());
    // a listing takes several requests
    server
        .behaviour
        .list_page_size
        .store(2, std::sync::atomic::Ordering::SeqCst);
    let init = folder.private("init.sql", &s3_secret("of_the_worker", &server, ""));
    let (cluster, _processes) = cluster_of(2, &plain(&secret()), &["--init", &init]);
    let mut connection = connection(&cluster);
    connection.query(&s3_secret("of_the_session", &server, "")).unwrap();
    for sql in [
        "SELECT g, count(*), sum(i) FROM 's3://bucket/t/*.parquet' GROUP BY g",
        "SELECT name, count(*), sum(i) FROM 's3://bucket/t/*.parquet' JOIN 's3://bucket/g.csv' USING (g) GROUP BY name",
        "SELECT i, count(*) FROM read_parquet(['s3://bucket/t/0.parquet', 's3://bucket/t/4.parquet']) GROUP BY i",
    ] {
        let expected = run(&mut connection, sql).unwrap();
        let sent = cluster.fragments_sent();
        assert!(
            distributed(&mut connection, sql).unwrap() == expected,
            "{sql}: other rows"
        );
        assert!(
            cluster.fragments_sent() > sent,
            "{sql}: its fragments went to the workers"
        );
    }
    // an object that changes is looked at again
    server.put("bucket/t/0.parquet", folder.parquet(100_000, 10_000));
    tag(&server, "bucket/t/0.parquet", "v2");
    let sql = "SELECT g, count(*), sum(i) FROM 's3://bucket/t/*.parquet' GROUP BY g";
    let expected = run(&mut connection, sql).unwrap();
    let sent = cluster.fragments_sent();
    assert!(distributed(&mut connection, sql).unwrap() == expected);
    assert!(cluster.fragments_sent() > sent);
}

#[test]
fn files_the_workers_do_not_see_as_the_session_does_are_read_here() {
    let folder = Folder::new("s3-others");
    let (server, other) = (object_store(), object_store());
    server.put("bucket/t.parquet", folder.parquet(0, 10_000));
    server.put("bucket/private/t.parquet", folder.parquet(0, 10_000));
    // the store the worker's secret names has another object by the same name
    other.put("bucket/t.parquet", folder.parquet(5, 10_000));
    tag(&other, "bucket/t.parquet", "of the other");
    let sql = "SELECT g, count(*), sum(i) FROM 's3://bucket/t.parquet' GROUP BY g";
    let elsewhere = folder.private("elsewhere.sql", &s3_secret("s", &other, ""));
    for (what, more) in [
        ("no credentials", vec![]),
        ("another store", vec!["--init", elsewhere.as_str()]),
    ] {
        let (cluster, _processes) = cluster_of(1, &plain(&secret()), &more);
        let mut connection = connection(&cluster);
        connection.query(&s3_secret("s", &server, "")).unwrap();
        let expected = run(&mut connection, sql).unwrap();
        assert!(
            distributed(&mut connection, sql).unwrap() == expected,
            "{what}: other rows"
        );
        assert_eq!(cluster.fragments_sent(), 0, "{what}");
    }
    // the worker reads the bucket, but the session has a secret of its own for a part of it
    let init = folder.private("init.sql", &s3_secret("s", &server, ""));
    let (cluster, _processes) = cluster_of(1, &plain(&secret()), &["--init", &init]);
    let mut connection = connection(&cluster);
    connection.query(&s3_secret("s", &server, "")).unwrap();
    connection
        .query(&s3_secret("p", &server, ", SCOPE 's3://bucket/private'"))
        .unwrap();
    let both = "SELECT g, count(*) FROM read_parquet(['s3://bucket/t.parquet', 's3://bucket/private/t.parquet']) \
                GROUP BY g";
    let expected = run(&mut connection, both).unwrap();
    assert!(distributed(&mut connection, both).unwrap() == expected);
    assert_eq!(cluster.fragments_sent(), 0);
    assert!(distributed(&mut connection, sql).is_ok());
    assert!(cluster.fragments_sent() > 0);
}

#[test]
fn the_sql_a_worker_starts_with_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let folder = Folder::new("init");
    let nowhere: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let sql = "CREATE SECRET s (TYPE s3, SECRET 'the-secret-key', NO_SUCH_OPTION 1)";
    let init = folder.private("wrong.sql", sql);
    let said = WorkerProcess::start(nowhere, &plain(&secret()), &["--init", &init]).fails();
    assert!(said.contains("the SQL the worker starts with failed"), "{said}");
    assert!(!said.contains("the-secret-key"), "{said}");
    std::fs::set_permissions(&init, std::fs::Permissions::from_mode(0o644)).unwrap();
    let said = WorkerProcess::start(nowhere, &plain(&secret()), &["--init", &init]).fails();
    assert!(said.contains("may be read by others"), "{said}");
}
