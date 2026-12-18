//! `pintaildb-server`: serves PintailDB databases over the Postgres wire protocol.

use clap::{Parser, Subcommand};
use pintaildb_cluster::{SecurityOptions, TlsFiles};
use pintaildb_server::config::{LogFormat, LogLevel, private_file};
use pintaildb_server::{Config, Server, config};
use std::io::{BufRead, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "pintaildb-server",
    version,
    about = "PintailDB over the Postgres wire protocol"
)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serves the databases the configuration file describes.
    Serve {
        /// The configuration file (TOML).
        #[arg(long, short)]
        config: PathBuf,
    },
    /// Asks a running server's HTTP listener whether it is ready (`/readyz`); exits 0 if so, 1 if not. For container
    /// health checks, which have no curl.
    Healthcheck {
        /// The server's configuration file, whose `[http] listen` is asked.
        #[arg(long, short, conflicts_with = "address")]
        config: Option<PathBuf>,
        /// The address of the HTTP listener (default 127.0.0.1:9187).
        #[arg(long)]
        address: Option<SocketAddr>,
    },
    /// Runs the fragments of queries that a cluster's coordinator sends (experimental). The secret of the cluster is
    /// read from the environment variable PINTAILDB_CLUSTER_SECRET. Without TLS, every address has to be a loopback one.
    // not in the help until a server can be a coordinator
    #[command(hide = true)]
    Worker {
        /// Where the coordinator listens for workers.
        #[arg(long)]
        coordinator: SocketAddr,
        /// Where the worker listens; port 0 takes a free one.
        #[arg(long, default_value = "127.0.0.1:0")]
        listen: SocketAddr,
        /// Where the other processes of the cluster call this worker, if not where it listens (`--listen 0.0.0.0:...`).
        #[arg(long)]
        advertise: Option<SocketAddr>,
        /// The certificate of the cluster's own CA (PEM), which turns TLS on.
        #[arg(long, value_name = "FILE", requires_all = ["tls_cert", "tls_key"])]
        tls_ca: Option<PathBuf>,
        /// This worker's certificate, for TLS servers and clients, signed by that CA (PEM).
        #[arg(long, value_name = "FILE", requires = "tls_ca")]
        tls_cert: Option<PathBuf>,
        /// The private key of that certificate (PEM).
        #[arg(long, value_name = "FILE", requires = "tls_ca")]
        tls_key: Option<PathBuf>,
        /// The name the certificates of the cluster are for (default: the address each process is called at).
        #[arg(long, value_name = "NAME", requires = "tls_ca")]
        tls_name: Option<String>,
        /// A file of SQL the worker runs as it starts, such as CREATE SECRET, for the object stores it reads, and SET.
        /// Only its owner may be able to read it (0600). Without one, the worker has the credentials of its
        /// environment (AWS_ACCESS_KEY_ID, ...) and the persistent secrets of its user.
        #[arg(long, value_name = "FILE")]
        init: Option<PathBuf>,
        /// The most threads each fragment runs on (default: as many as the machine has cores).
        #[arg(long)]
        threads: Option<std::num::NonZeroUsize>,
    },
    /// Reads a password from standard input and prints the `[[users]]` entry that lets `name` log in with it.
    HashPassword {
        /// The user's name.
        name: String,
        /// The databases the user may open (default: all).
        #[arg(long = "database", short)]
        databases: Vec<String>,
    },
}

fn main() {
    let args = Args::parse();
    let result = match args.command {
        Command::Serve { config } => serve(&config),
        Command::Worker {
            coordinator,
            listen,
            advertise,
            tls_ca,
            tls_cert,
            tls_key,
            tls_name,
            init,
            threads,
        } => {
            let tls = tls_ca.zip(tls_cert).zip(tls_key).map(|((ca, cert), key)| TlsFiles {
                ca,
                cert,
                key,
                name: tls_name,
            });
            worker(coordinator, listen, advertise, tls, init.as_deref(), threads)
        }
        Command::HashPassword { name, databases } => hash_password(&name, databases),
        Command::Healthcheck { config, address } => healthcheck(config.as_deref(), address),
    };
    if let Err(error) = result {
        eprintln!("pintaildb-server: {error}");
        std::process::exit(1);
    }
}

/// The environment variable a worker reads the secret of its cluster from: arguments show in the list of processes.
const CLUSTER_SECRET: &str = "PINTAILDB_CLUSTER_SECRET";

fn worker(
    coordinator: SocketAddr,
    listen: SocketAddr,
    advertise: Option<SocketAddr>,
    tls: Option<TlsFiles>,
    init: Option<&Path>,
    threads: Option<std::num::NonZeroUsize>,
) -> Result<(), String> {
    init_logging(&config::Log::default());
    let secret = std::env::var(CLUSTER_SECRET).map_err(|_| format!("{CLUSTER_SECRET} is not set"))?;
    let options = pintaildb_cluster::WorkerOptions {
        coordinator,
        listen,
        advertise,
        security: SecurityOptions { secret, tls },
        init: init.map(|path| private_file("--init", path)).transpose()?,
        threads: threads
            .or_else(|| std::thread::available_parallelism().ok())
            .map_or(1, |threads| threads.get()),
    };
    pintaildb_cluster::run_worker(options, |address| tracing::info!("a worker, listening on {address}"))
        .map_err(|error| error.to_string())
}

fn serve(path: &Path) -> Result<(), String> {
    let config = Config::load(path)?;
    init_logging(&config.log);
    if config.users.is_empty() {
        return Err(format!("{}: no [[users]], so nobody could log in", path.display()));
    }
    let tls = config.tls.is_some();
    // the certificate is read before the port is taken
    let server = Server::new(config.clone())?;
    let runtime = tokio::runtime::Runtime::new().map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind(config.listen)
            .await
            .map_err(|error| format!("listening on {}: {error}", config.listen))?;
        let security = if !tls {
            "without TLS"
        } else if config.plaintext {
            "with TLS, or without it"
        } else {
            "with TLS"
        };
        tracing::info!("listening on {}, {security}", config.listen);
        let http = match &config.http {
            Some(http) => {
                let listener = tokio::net::TcpListener::bind(http.listen)
                    .await
                    .map_err(|error| format!("listening on {} (http): {error}", http.listen))?;
                tracing::info!("/healthz, /readyz and /metrics on http://{}", http.listen);
                Some(listener)
            }
            None => None,
        };
        // the operations endpoints keep answering while the server stops, so `/readyz` tells it
        let operations = async {
            match http {
                Some(listener) => pintaildb_server::http::serve(server.clone(), listener).await,
                None => std::future::pending().await,
            }
        };
        if let Some(backup) = &config.backup {
            tracing::info!(
                "backups every {} minutes to {}, the newest {} of each database kept",
                backup.interval_minutes,
                backup.dir.display(),
                backup.keep
            );
            tokio::spawn(server.clone().run_backups());
        }
        let flight = match &config.flight {
            Some(flight) => {
                let listener = tokio::net::TcpListener::bind(flight.listen)
                    .await
                    .map_err(|error| format!("listening on {} (flight): {error}", flight.listen))?;
                tracing::info!("Arrow Flight SQL on {}, {security}", flight.listen);
                Some(listener)
            }
            None => None,
        };
        let flight = async {
            match flight {
                Some(listener) => pintaildb_server::flight::serve(server.clone(), listener).await,
                None => std::future::pending().await,
            }
        };
        let notebook = match &config.notebook {
            Some(notebook) => {
                let listener = tokio::net::TcpListener::bind(notebook.listen)
                    .await
                    .map_err(|error| format!("listening on {} (notebook): {error}", notebook.listen))?;
                let scheme = if tls { "https" } else { "http" };
                tracing::info!(
                    "the notebook on {scheme}://{}, its notebooks in {}",
                    notebook.listen,
                    notebook.dir.display()
                );
                if !tls {
                    tracing::warn!("the notebook has no TLS: passwords cross the network as they are typed");
                }
                Some(listener)
            }
            None => None,
        };
        let notebook = async {
            match notebook {
                Some(listener) => pintaildb_server::notebook::serve(server.clone(), listener).await,
                None => std::future::pending().await,
            }
        };
        #[cfg(unix)]
        tokio::spawn(reload_on_hangup(server.clone(), path.to_path_buf()));
        let serving = server.clone().serve(listener);
        let stopped = async {
            stop_signal().await?;
            let grace = Duration::from_millis(config.shutdown_grace_ms);
            tracing::info!(
                "stopping; {} sessions have {} ms to end",
                server.session_count(),
                grace.as_millis()
            );
            tokio::select! {
                report = server.shutdown(grace) => {
                    if report.sessions_closed > 0 {
                        tracing::info!("closed {} sessions", report.sessions_closed);
                    }
                    if !report.queries_ended {
                        tracing::warn!("some interrupted queries had not ended by the checkpoint");
                    }
                    if !report.databases.is_empty() {
                        tracing::info!("checkpointed and closed {}", report.databases.join(", "));
                    }
                    for (name, error) in &report.errors {
                        tracing::error!("checkpoint of {name} failed: {error}");
                    }
                    if report.errors.is_empty() { Ok(()) } else { Err("stopped with errors".to_string()) }
                }
                // a second signal stops at once
                _ = stop_signal() => Err("stopped without waiting".to_string()),
            }
        };
        tokio::pin!(serving, operations, flight, notebook, stopped);
        let failure = tokio::select! {
            served = &mut serving => match served {
                // `serve` ends without an error only once shutdown has started: let it finish
                Ok(()) => return stopped.await,
                Err(error) => format!("listener: {error}"),
            },
            served = &mut operations => format!("http: {}", served.err().map_or("ended".into(), |e| e.to_string())),
            served = &mut flight => served.err().unwrap_or_else(|| "flight: ended".into()),
            served = &mut notebook => format!("notebook: {}", served.err().map_or("ended".into(), |e| e.to_string())),
            done = &mut stopped => return done,
        };
        // a listener failed: stop as a signal would, so the databases are still checkpointed
        tracing::error!("{failure}; stopping");
        let report = server.shutdown(Duration::from_millis(config.shutdown_grace_ms)).await;
        for (name, error) in &report.errors {
            tracing::error!("checkpoint of {name} failed: {error}");
        }
        Err(failure)
    })
}

/// Logs to standard error as `[log]` says: text or JSON lines, from `level` up.
fn init_logging(log: &config::Log) {
    let level = match log.level {
        LogLevel::Error => tracing::Level::ERROR,
        LogLevel::Warn => tracing::Level::WARN,
        LogLevel::Info => tracing::Level::INFO,
        LogLevel::Debug => tracing::Level::DEBUG,
    };
    let lines = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(level)
        .with_ansi(false);
    match log.format {
        LogFormat::Text => lines.init(),
        LogFormat::Json => lines.json().flatten_event(true).init(),
    }
}

/// On each SIGHUP, opens the audit file again (for rotation by renaming it), then reads the configuration file again
/// and takes its `[[users]]`; a file that doesn't load keeps the users the server has.
#[cfg(unix)]
async fn reload_on_hangup(server: std::sync::Arc<Server>, path: PathBuf) {
    use tokio::signal::unix::{SignalKind, signal};
    let mut hangup = match signal(SignalKind::hangup()) {
        Ok(hangup) => hangup,
        Err(error) => {
            tracing::warn!("no reload of [[users]] on SIGHUP: {error}");
            return;
        }
    };
    while hangup.recv().await.is_some() {
        match server.reopen_audit() {
            Ok(true) => tracing::info!("audit file reopened"),
            Ok(false) => {}
            Err(error) => tracing::error!("audit file not reopened, its lines go to the old one: {error}"),
        }
        match Config::load(&path).and_then(|config| server.reload_users(&config)) {
            Ok(report) => tracing::info!("reloaded [[users]] from {}: {report}", path.display()),
            Err(error) => tracing::error!("[[users]] not reloaded, the server keeps its users: {error}"),
        }
    }
}

/// SIGTERM (what `docker stop` and Kubernetes send) or SIGINT (Ctrl-C).
async fn stop_signal() -> Result<(), String> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate()).map_err(|error| error.to_string())?;
        tokio::select! {
            _ = terminate.recv() => Ok(()),
            interrupted = tokio::signal::ctrl_c() => interrupted.map_err(|error| error.to_string()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await.map_err(|error| error.to_string())
}

/// `GET /readyz` of the HTTP listener of `config`, or at `address`.
fn healthcheck(config: Option<&Path>, address: Option<SocketAddr>) -> Result<(), String> {
    let mut address = match (config, address) {
        (Some(path), _) => {
            Config::load(path)?
                .http
                .ok_or_else(|| format!("{}: no [http] section to ask", path.display()))?
                .listen
        }
        (None, Some(address)) => address,
        (None, None) => SocketAddr::from(([127, 0, 0, 1], 9187)),
    };
    // a listener on every address is reached on this machine's own
    if address.ip().is_unspecified() {
        address.set_ip(if address.is_ipv4() {
            std::net::Ipv4Addr::LOCALHOST.into()
        } else {
            std::net::Ipv6Addr::LOCALHOST.into()
        });
    }
    let timeout = Duration::from_secs(3);
    let mut socket = TcpStream::connect_timeout(&address, timeout).map_err(|error| format!("{address}: {error}"))?;
    socket
        .set_read_timeout(Some(timeout))
        .map_err(|error| error.to_string())?;
    socket
        .write_all(b"GET /readyz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .map_err(|error| format!("{address}: {error}"))?;
    let mut response = String::new();
    socket
        .read_to_string(&mut response)
        .map_err(|error| format!("{address}: {error}"))?;
    let status = response.split(' ').nth(1).unwrap_or_default();
    let body = response.split_once("\r\n\r\n").map_or("", |(_, body)| body).trim();
    if status == "200" {
        println!("{body}");
        Ok(())
    } else {
        Err(format!("{address}: {status} {body}"))
    }
}

fn hash_password(name: &str, databases: Vec<String>) -> Result<(), String> {
    let mut password = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut password)
        .map_err(|error| error.to_string())?;
    let password = password.trim_end_matches(['\r', '\n']);
    if password.is_empty() {
        return Err("no password on standard input".to_string());
    }
    let (salt, salted) = pintaildb_server::hash_password(password);
    let databases = if databases.is_empty() {
        vec!["*".to_string()]
    } else {
        databases
    };
    let quoted: Vec<String> = databases.iter().map(|d| format!("{d:?}")).collect();
    println!("[[users]]");
    println!("name = {name:?}");
    println!("salt = \"{}\"", config::to_hex(&salt));
    println!("salted_password = \"{}\"", config::to_hex(&salted));
    println!("databases = [{}]", quoted.join(", "));
    Ok(())
}
