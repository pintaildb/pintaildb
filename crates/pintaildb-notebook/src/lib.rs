//! PintailDB Notebook: a local web app in which SQL is written in cells and each cell's result is shown under it.
//!
//! `pintaildb notebook [FILE]` opens the database, serves the web app (built into the binary, see `build.rs`) on
//! 127.0.0.1 (or the address given with `--listen`), and opens the browser at a URL that carries a random token. The page keeps the token and sends it as
//! `Authorization: Bearer` on every `/api` request; a request without it is refused, and so is one whose `Host` is
//! a name other than this machine's ([`remote::answers`]), which stops other sites from reaching the API through DNS rebinding.
//!
//! The engine is blocking and the server async: a request runs its SQL on a blocking thread
//! ([`tokio::task::spawn_blocking`]), as `pintaildb-server` does.

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use clap::Parser;
use kernel::{Failure, Kernel, Page};
use pintaildb::Database;
use serde::Deserialize;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path as FilePath, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Notify;

mod chain;
pub mod chart;
pub mod connections;
pub mod diff;
pub mod expect;
pub mod explore;
mod format;
pub mod headless;
pub mod history;
pub mod idle;
pub mod kernel;
mod location;
mod named;
pub mod notebooks;
mod params;
mod remote;
pub mod schedule;
pub mod server;
pub mod shared;
pub mod state;
mod upload;
pub mod versions;
pub mod webhook;

mod assets {
    include!(concat!(env!("OUT_DIR"), "/assets.rs"));
}

/// The port tried first; when it is taken, the system picks a free one.
pub const DEFAULT_PORT: u16 = 8765;

/// The address listened on unless told otherwise: only this computer reaches it.
pub const LOCAL: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// The command line of `pintaildb notebook`.
#[derive(Parser, Debug)]
#[command(
    name = "pintaildb notebook",
    version,
    about = "Write SQL in cells and see each result, in the browser",
    after_help = "FILES are a database, a notebook (.pnb), or both. A notebook alone opens the database it was saved \
                  with. With no database, the database is in memory."
)]
pub struct Options {
    /// The database file and/or the notebook (.pnb) to open.
    #[arg(num_args = 0..=2, value_name = "FILES")]
    pub files: Vec<PathBuf>,
    /// The folder of the notebooks the page lists and saves; default: the notebook's folder, else the database
    /// file's, else the current one.
    #[arg(long)]
    pub dir: Option<PathBuf>,
    /// The port to listen on.
    #[arg(long, default_value_t = DEFAULT_PORT)]
    pub port: u16,
    /// The address of this computer to listen on; 0.0.0.0 is all of them. With one other than 127.0.0.1, whoever can
    /// reach it and has the link can run any SQL, and so read and write files as you can. Nothing is encrypted.
    #[arg(long, value_name = "ADDRESS", default_value_t = LOCAL)]
    pub listen: IpAddr,
    /// Print the URL but don't open a browser.
    #[arg(long)]
    pub no_browser: bool,
    /// Open the database read-only.
    #[arg(long)]
    pub read_only: bool,
    /// Don't let the page stop the server, for one that others use too: only Ctrl+C here does.
    #[arg(long)]
    pub no_stop: bool,
    /// Stop the server when nobody has used the notebook for TIME, as 45m, 2h or 1d. A query that runs, and changes
    /// not yet committed, keep it going.
    #[arg(long, value_name = "TIME", value_parser = idle::parse, conflicts_with = "run")]
    pub stop_after: Option<Duration>,
    /// Run the notebook's cells here, in order, with no browser, and stop; the exit code is 1 when a cell fails.
    #[arg(long)]
    pub run: bool,
    /// With --run: the value of the notebook's input $NAME, in place of the one saved in it. Give it once an input.
    #[arg(long = "set", value_name = "NAME=VALUE", requires = "run")]
    pub set: Vec<String>,
    /// With --run: write what the cells show to FILE, a report as Export makes: HTML (.html) or Markdown (.md).
    #[arg(long, value_name = "FILE", requires = "run")]
    pub report: Option<PathBuf>,
    /// With --report or --history: the most rows of each result in the report and the snapshot, 1 to 1000.
    #[arg(long, value_name = "N", default_value_t = 50, requires = "run",
          value_parser = clap::value_parser!(u16).range(1..=headless::MAX_REPORT_ROWS as i64))]
    pub rows: u16,
    /// With --report or --history: leave each cell's SQL out of the report.
    #[arg(long, requires = "run")]
    pub no_sql: bool,
    /// With --run: record the run under DIR (its outcome, an HTML report, a snapshot of each result) and say which
    /// results changed since the run before.
    #[arg(long, value_name = "DIR", requires = "run")]
    pub history: Option<PathBuf>,
    /// With --history: the most runs of the notebook to keep.
    #[arg(long, value_name = "N", default_value_t = history::DEFAULT_KEEP, requires = "history",
          value_parser = clap::value_parser!(usize))]
    pub keep: usize,
    /// With --run: POST to URL (http:// or https://) when the run fails, and when it runs without errors after a
    /// run that failed (that needs --history).
    #[arg(long, value_name = "URL", requires = "run")]
    pub webhook: Option<String>,
    /// With --run: the inputs' values from FILE, a JSON object ({"region": "north", "year": 2026}); --set overrides
    /// it.
    #[arg(long, value_name = "FILE", requires = "run")]
    pub set_file: Option<PathBuf>,
    /// With --run: when every cell runs, write the result of each named cell to DIR as NAME.parquet (or .csv,
    /// .jsonl with --output-format), all its rows.
    #[arg(long, value_name = "DIR", requires = "run")]
    pub output: Option<PathBuf>,
    /// With --output: the files' format.
    #[arg(long, value_name = "FORMAT", default_value = "parquet", requires = "output",
          value_parser = ["parquet", "csv", "json"])]
    pub output_format: String,
    /// With --run: print a summary of the run as JSON on stdout (each cell's status, rows and error, the files
    /// written), and the usual lines on stderr.
    #[arg(long, requires = "run")]
    pub json: bool,
}

/// What the command line asks to open.
#[derive(Debug, PartialEq)]
pub struct Startup {
    /// `None`: in memory
    pub database: Option<PathBuf>,
    pub folder: PathBuf,
    /// the notebook to show first, as a path inside the folder
    pub notebook: Option<String>,
}

impl Options {
    /// Sorts out the files given: which is the database, which the notebook, and the folder.
    pub fn startup(&self) -> Result<Startup, String> {
        let startup = Startup::of(&self.files, self.dir.as_deref(), None)?;
        if self.run && startup.notebook.is_none() {
            return Err("--run needs a notebook (.pnb) to run".into());
        }
        Ok(startup)
    }
}

impl Startup {
    /// Sorts out `files`: which is the database, which the notebook, and the folder (`dir`, when given). With `open`,
    /// a database the program has open already, the files may only name a notebook, which runs on that database
    /// whatever it was saved with.
    pub fn of(files: &[PathBuf], dir: Option<&FilePath>, open: Option<&Database>) -> Result<Startup, String> {
        let (notebooks, databases): (Vec<&PathBuf>, Vec<&PathBuf>) =
            files.iter().partition(|f| f.extension().is_some_and(|e| e == "pnb"));
        if let (Some(_), Some(file)) = (open, databases.first()) {
            return Err(format!(
                "{} is not a notebook (.pnb): a notebook on an open connection uses that connection's database",
                file.display()
            ));
        }
        if notebooks.len() > 1 || databases.len() > 1 {
            return Err("give at most one database and one notebook (.pnb)".into());
        }
        let notebook = notebooks.first().copied();
        let folder_of = |file: &FilePath| match file.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
            _ => PathBuf::from("."),
        };
        // --dir, else the notebook's folder, else the database file's (its notebooks are kept next to it), else the
        // current one: in memory, or a data file (CSV, Parquet, JSON), which is often read from somewhere else
        let database_path = match open {
            // the path of a remote database has no folder here
            Some(open) => open.path().filter(|p| folder_of(p).is_dir()),
            None => databases.first().map(|p| p.as_path()),
        };
        let folder_path = match (dir, notebook, database_path) {
            (Some(dir), _, _) => dir.to_path_buf(),
            (None, Some(file), _) => folder_of(file),
            (None, None, Some(database)) if !pintaildb::is_data_file(database) => folder_of(database),
            (None, None, _) => PathBuf::from("."),
        };
        let folder = notebooks::Folder::new(&folder_path).map_err(|e| format!("{}: {e}", folder_path.display()))?;
        let opened = match notebook {
            Some(file) => Some(folder.relative(file).ok_or_else(|| {
                format!(
                    "{} is not inside the notebook folder {}",
                    file.display(),
                    folder.root().display()
                )
            })?),
            None => None,
        };
        let database = match (databases.first(), notebook) {
            _ if open.is_some() => None,
            (Some(database), _) => Some((*database).clone()),
            // a notebook alone opens the database it was saved with
            (None, Some(file)) => match std::fs::read(file) {
                Ok(bytes) => {
                    let saved = notebooks::parse(&bytes).map_err(|e| format!("{}: {e:?}", file.display()))?;
                    match saved.database.as_deref() {
                        None | Some(":memory:") => None,
                        Some(name) => {
                            let base = file
                                .parent()
                                .filter(|p| !p.as_os_str().is_empty())
                                .unwrap_or(FilePath::new("."));
                            let path = base.join(name);
                            if !path.exists() {
                                return Err(format!(
                                    "{} was saved with the database {}, which isn't there; give the database too",
                                    file.display(),
                                    path.display()
                                ));
                            }
                            Some(path)
                        }
                    }
                }
                // a notebook that doesn't exist yet is made on the first save
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(format!("{}: {e}", file.display())),
            },
            (None, None) => None,
        };
        Ok(Startup {
            database,
            folder: folder.root().to_path_buf(),
            notebook: opened,
        })
    }
}

/// What every request shares: the open database, the kernel that runs its SQL, the notebook folder, and the token
/// the page must send.
pub struct App {
    database: Arc<Database>,
    kernel: Kernel,
    /// what every session of the kernel starts with, also after a restart
    setup: Option<String>,
    /// the name the page shows: the file name, or `:memory:`
    name: String,
    /// the database file, made absolute; `None` in memory
    database_file: Option<PathBuf>,
    token: String,
    folder: notebooks::Folder,
    /// the notebook to show first
    opened: Option<String>,
    /// exports waiting to be downloaded
    exports: explore::Exports,
    /// the Untitled notebook, kept for every notebook this user runs; `None`: the page keeps it
    state: Option<state::Store>,
    /// whose app it is, when a shared server ([`shared`]) made it for one of its users
    shared: Option<shared::Owner>,
    /// what stops the server when the page asks (`/api/stop`); `None`: the page may not
    stop: Option<Arc<Notify>>,
    /// when it was last used
    activity: Arc<idle::Activity>,
    /// the server stops when nobody has used it for this long; `None`: it goes on
    stop_after: Option<Duration>,
}

impl App {
    /// An app whose notebooks are in the current folder; see [`App::with_notebooks`].
    pub fn new(
        database: impl Into<Arc<Database>>,
        name: impl Into<String>,
        token: impl Into<String>,
    ) -> pintaildb::Result<Self> {
        let database = database.into();
        let kernel = Kernel::start(&database)?;
        let folder =
            notebooks::Folder::new(".").map_err(|e| pintaildb::Error::new(pintaildb::ErrorKind::Io, e.to_string()))?;
        let database_file = database.path().and_then(|p| std::fs::canonicalize(p).ok());
        let exports = explore::Exports::new()
            .map_err(|e| pintaildb::Error::new(pintaildb::ErrorKind::Io, format!("no folder for exports: {e}")))?;
        Ok(App {
            database,
            kernel,
            setup: None,
            name: name.into(),
            database_file,
            token: token.into(),
            folder,
            opened: None,
            exports,
            state: None,
            shared: None,
            stop: None,
            activity: Arc::default(),
            stop_after: None,
        })
    }

    /// The links to open in a browser when the app is served at `address`, at least one: each carries the token.
    fn urls(&self, address: SocketAddr) -> Vec<String> {
        remote::addresses(address.ip())
            .into_iter()
            .map(|ip| format!("http://{}/?token={}", SocketAddr::new(ip, address.port()), self.token))
            .collect()
    }

    /// Keeps the Untitled notebook in `dir` (see [`state`]); without it the page keeps it.
    pub fn with_state(mut self, dir: Option<PathBuf>) -> Self {
        self.state = dir.map(state::Store::new);
        self
    }

    /// Lets the page stop the server: `/api/stop` rings `stop`, which whoever serves the app waits for.
    fn with_stop(mut self, stop: Arc<Notify>) -> Self {
        self.stop = Some(stop);
        self
    }

    /// Stops the server when nobody has used it for `time`; whoever serves the app waits for [`idle::unused`].
    fn with_stop_after(mut self, time: Option<Duration>) -> Self {
        self.stop_after = time;
        self
    }

    /// Keeps the notebooks in `folder`, and shows `opened` first.
    pub fn with_notebooks(mut self, folder: &FilePath, opened: Option<String>) -> std::io::Result<Self> {
        self.folder = notebooks::Folder::new(folder)?;
        self.opened = opened;
        // a file a cell names by a relative path is looked for in the notebook folder (after the current one), so a
        // notebook beside its data works wherever the server was started
        let root = self.folder.root().display().to_string().replace('\'', "''");
        let set = format!("SET file_search_path = '{root}'");
        // a shared server's databases may keep their configuration locked: nothing to tell its log then
        if explore::run_to_end(&self.kernel, &set).is_ok() {
            self.setup = Some(set);
        } else if self.shared.is_none() {
            eprintln!("Relative file names will be looked for in the current folder only.");
        }
        Ok(self)
    }
}

/// Opens the database at `path`, or one in memory.
fn open_database(path: Option<&FilePath>, read_only: bool) -> pintaildb::Result<Database> {
    match path {
        // (a Python program may have the file open already: the notebook then runs on that database)
        Some(path) => Database::open_shared(path, read_only),
        None => Database::open_in_memory(),
    }
}

/// The name the page shows for `database`.
fn shown_name(database: &Database) -> String {
    match database.path() {
        // a CSV, Parquet or JSON file opens as views over it, in an in-memory database
        Some(path) if pintaildb::is_data_file(path) => format!("in memory · views over {}", path.display()),
        Some(path) => path.display().to_string(),
        None => ":memory:".to_string(),
    }
}

/// Listens on `port` of `ip`, or on a free one when it is taken.
async fn listen(ip: IpAddr, port: u16) -> std::io::Result<TcpListener> {
    match TcpListener::bind((ip, port)).await {
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => TcpListener::bind((ip, 0)).await,
        Err(error) if error.kind() == std::io::ErrorKind::AddrNotAvailable => Err(std::io::Error::new(
            error.kind(),
            format!("cannot listen on {ip}: it isn't an address of this computer"),
        )),
        bound => bound,
    }
}

/// Runs `pintaildb notebook` with `args` (the program name first); returns the exit code.
pub fn main(args: impl IntoIterator<Item = String>) -> i32 {
    let args: Vec<String> = args.into_iter().collect();
    // `pintaildb notebook diff OLD NEW`
    if args.get(1).map(String::as_str) == Some("diff") {
        let program = format!("{} diff", args.first().map_or("pintaildb notebook", String::as_str));
        return diff::main(std::iter::once(program).chain(args.into_iter().skip(2)));
    }
    // `pintaildb notebook schedule [DIR]`
    if args.get(1).map(String::as_str) == Some("schedule") {
        let program = format!("{} schedule", args.first().map_or("pintaildb notebook", String::as_str));
        return schedule::main(std::iter::once(program).chain(args.into_iter().skip(2)));
    }
    let options = match Options::try_parse_from(args) {
        Ok(options) => options,
        Err(error) => {
            let code = if error.use_stderr() { 1 } else { 0 };
            let _ = error.print();
            return code;
        }
    };
    let startup = match options.startup() {
        Ok(startup) => startup,
        Err(error) => {
            eprintln!("pintaildb notebook: {error}");
            return 1;
        }
    };
    let database = match open_database(startup.database.as_deref(), options.read_only) {
        Ok(database) => database,
        Err(error) => {
            match &startup.database {
                Some(path) => eprintln!("pintaildb notebook: cannot open {}: {error}", path.display()),
                None => eprintln!("pintaildb notebook: {error}"),
            }
            return 1;
        }
    };
    for warning in database.take_warnings() {
        eprintln!("pintaildb notebook: warning: {warning}");
    }
    let name = shown_name(&database);
    let token = match new_token() {
        Some(token) => token,
        // a run here serves no page, so it needs no token
        None if options.run => String::new(),
        None => {
            eprintln!("pintaildb notebook: the system's random source failed");
            return 1;
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("pintaildb notebook: {error}");
            return 1;
        }
    };
    let app = App::new(database, name, token)
        .map_err(|e| e.to_string())
        .and_then(|app| {
            app.with_notebooks(&startup.folder, startup.notebook.clone())
                .map_err(|e| e.to_string())
        });
    if options.run {
        if let Some(Err(why)) = options.webhook.as_deref().map(webhook::check) {
            eprintln!("pintaildb notebook: {why}");
            return 1;
        }
        return match (app, &startup.notebook) {
            (Ok(app), Some(path)) => headless::main(
                &app,
                path,
                &headless::Settings {
                    sets: &options.set,
                    report: options.report.as_deref(),
                    rows: usize::from(options.rows),
                    code: !options.no_sql,
                    history: options.history.as_deref(),
                    keep: options.keep,
                    webhook: options.webhook.as_deref(),
                    set_file: options.set_file.as_deref(),
                    output: options.output.as_deref(),
                    output_format: match options.output_format.as_str() {
                        "csv" => explore::Format::Csv,
                        "json" => explore::Format::Json,
                        _ => explore::Format::Parquet,
                    },
                    json: options.json,
                },
            ),
            (Err(error), _) => {
                eprintln!("pintaildb notebook: {error}");
                1
            }
            (Ok(_), None) => 1,
        };
    }
    let stop = Arc::new(Notify::new());
    let app = match app {
        // the Untitled notebook outlives this run and this port
        Ok(app) => {
            let app = app.with_state(state::default_dir()).with_stop_after(options.stop_after);
            Arc::new(if options.no_stop {
                app
            } else {
                app.with_stop(stop.clone())
            })
        }
        Err(error) => {
            eprintln!("pintaildb notebook: {error}");
            return 1;
        }
    };
    let exports = app.exports.dir().to_path_buf();
    let served = runtime.block_on(run(app, &options, stop));
    // a request that can't be interrupted doesn't keep a stopped server going, nor leave its exports behind
    runtime.shutdown_timeout(server::STOP_WAIT);
    let _ = std::fs::remove_dir_all(&exports);
    match served {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("pintaildb notebook: {error}");
            1
        }
    }
}

/// Serves `app` until a signal, or the page by ringing `stop`, ends it.
async fn run(app: Arc<App>, options: &Options, stop: Arc<Notify>) -> std::io::Result<()> {
    let listener = listen(options.listen, options.port).await?;
    let address = listener.local_addr()?;
    if options.port != 0 && address.port() != options.port {
        eprintln!("Port {} is in use; using a free one.", options.port);
    }
    let urls = app.urls(address);
    let links = urls.iter().map(|url| format!("    {url}\n")).collect::<String>();
    if !assets::BUILT {
        eprintln!("The web app isn't built into this binary; see crates/pintaildb-notebook/README.md.");
    }
    println!("PintailDB Notebook on {}\n\n{links}\nPress Ctrl+C to stop.", app.name);
    if !address.ip().is_loopback() {
        eprintln!(
            "\nWarning: whoever can reach {} and has the link can run any SQL, and so read and change the database and \
             read and\nwrite files as you can. The link, the queries and their results cross the network unencrypted: \
             use this only on a\nnetwork you trust.",
            if address.ip().is_unspecified() {
                "this computer".to_string()
            } else {
                address.ip().to_string()
            }
        );
    } else if let Some(command) = remote::tunnel(address.port()) {
        println!(
            "\nYou are connected over ssh. To open the notebook on your own computer, run this there, leave it running, \
             and open\nthe link above in its browser:\n\n    {command}"
        );
    }
    if !options.no_browser && open_browser(&urls[0]).is_err() {
        eprintln!("Couldn't open a browser; open the URL above.");
    }
    let exports = app.exports.dir().to_path_buf();
    let unused = idle::unused(app.clone());
    server::serve_until(app, listener, async move {
        tokio::select! {
            _ = stop_signal() => eprintln!("Stopping…"),
            _ = stop.notified() => eprintln!("Stopping, as asked in the notebook page…"),
            after = unused => eprintln!("Stopping, as nobody used the notebook for {}…", idle::words(after)),
        }
        tokio::spawn(async move {
            // a second signal stops at once
            stop_signal().await;
            let _ = std::fs::remove_dir_all(&exports);
            std::process::exit(130);
        });
    })
    .await
}

/// Ctrl+C, or (on Unix) the signal a `kill` or a closed terminal sends.
async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut term), Ok(mut hangup)) = (signal(SignalKind::terminate()), signal(SignalKind::hangup())) else {
            let _ = tokio::signal::ctrl_c().await;
            return;
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
            _ = hangup.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Serves the notebook on `listener` until `shutdown` completes.
pub async fn serve(
    app: Arc<App>,
    listener: TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let address = listener.local_addr()?;
    axum::serve(listener, router(app, address))
        .with_graceful_shutdown(shutdown)
        .await
}

/// The routes: `/api/*` behind the token, everything else the web app's files.
pub fn router(app: Arc<App>, address: SocketAddr) -> Router {
    Router::new()
        .nest(
            "/api",
            api_routes()
                // not of a shared server: there it would end everyone's work
                .route("/stop", post(stop_server))
                // inside the token's check: a request without it is no use of the notebook
                .route_layer(middleware::from_fn_with_state(app.clone(), idle::count))
                .route_layer(middleware::from_fn_with_state(app.clone(), require_token)),
        )
        // a link the browser follows to save a file can't send the token: the ticket, made for one export and good
        // once, is the secret instead
        .route("/download/{ticket}", get(download))
        .fallback(asset)
        .layer(middleware::from_fn_with_state(address, check_host))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_NOTEBOOK_BYTES))
        .with_state(app)
}

/// The routes of an app a shared server ([`shared`]) has made for one user: as [`router`]'s, with the user found
/// by the server in place of the token and the host check.
pub(crate) fn user_routes(app: Arc<App>) -> Router {
    Router::new()
        .nest("/api", api_routes())
        .route("/download/{ticket}", get(download))
        .fallback(asset)
        .layer(axum::extract::DefaultBodyLimit::max(MAX_NOTEBOOK_BYTES))
        .with_state(app)
}

/// The `/api` routes, of either.
fn api_routes() -> Router<Arc<App>> {
    Router::new()
        .route("/info", get(info))
        .route("/run", post(run_sql))
        .route("/run-notebook", post(run_notebook))
        .route("/results/{id}", get(next_page))
        .route("/results/{id}", delete(close_result))
        .route("/cancel", post(cancel))
        .route("/restart", post(restart))
        .route("/notebooks", get(list_notebooks))
        .route(
            "/notebooks/{*path}",
            get(read_notebook).put(write_notebook).delete(delete_notebook),
        )
        .route("/rename", post(rename_notebook))
        .route("/versions", get(list_versions))
        .route("/versions/changes", get(version_changes))
        .route("/versions/restore", post(restore_version))
        .route("/trash", get(list_trash))
        .route("/trash/{id}", delete(remove_trashed))
        .route("/trash/{id}/restore", post(restore_trashed))
        .route("/schema", get(schema))
        .route("/peek", get(peek))
        .route("/values", post(values))
        .route("/profile", get(column_profile))
        .route("/explain", post(explain))
        .route("/refine", post(refine))
        .route("/chart", post(chart))
        .route("/format", post(format_sql))
        .route("/export", post(export))
        .route("/connections", get(list_connections).post(create_connection))
        .route("/connections/check", post(check_connection))
        .route("/connections/{name}", delete(remove_connection))
        .route("/untitled", get(read_untitled).put(keep_untitled))
        // a data file is far larger than a notebook: its own limit, checked as it is written
        .route(
            "/files/{name}",
            put(add_file).layer(axum::extract::DefaultBodyLimit::disable()),
        )
        .fallback(|| async { error(StatusCode::NOT_FOUND, "no such API route") })
}

/// The largest notebook a save may send.
const MAX_NOTEBOOK_BYTES: usize = 16 * 1024 * 1024;

/// `PUT /api/files/{name}`: keeps the body, a data file dropped on the page, in the notebook folder (see [`upload`]);
/// answers `{"name": ...}`, the name a cell reads it by.
async fn add_file(State(app): State<Arc<App>>, Path(name): Path<String>, mut body: axum::body::Body) -> Response {
    match keep_file(&app, name, &mut body).await {
        Ok(name) => Json(serde_json::json!({ "name": name })).into_response(),
        Err((status, message)) => {
            drop_rest(&mut body).await;
            error(status, &message)
        }
    }
}

/// Keeps `body` under `name`, and answers the name it got, or why it is refused.
async fn keep_file(app: &App, name: String, body: &mut axum::body::Body) -> Result<String, (StatusCode, String)> {
    upload::check_name(&name).map_err(|message| (StatusCode::BAD_REQUEST, message))?;
    let dir = app.folder.root().to_path_buf();
    let temporary = upload::temporary(&dir);
    if let Err(refused) = write_body(&temporary, body).await {
        let _ = tokio::fs::remove_file(&temporary).await;
        return Err(refused);
    }
    let failed = |message: String| (StatusCode::INTERNAL_SERVER_ERROR, message);
    match tokio::task::spawn_blocking(move || upload::place(&dir, &temporary, &name)).await {
        Ok(Ok(name)) => Ok(name),
        Ok(Err(e)) => Err(failed(format!("can't keep the file: {e}"))),
        Err(_) => Err(failed("keeping the file failed".into())),
    }
}

/// Reads what is left of a refused file, and drops it. A connection closed while bytes of the body are still coming is
/// reset, and the browser then shows that in place of the answer. Not without an end: a file larger than
/// [`upload::MAX_DROPPED`], or a slow one, does get its connection closed.
async fn drop_rest(body: &mut axum::body::Body) {
    use http_body_util::BodyExt;
    let rest = async {
        let mut dropped = 0;
        while let Some(Ok(frame)) = body.frame().await {
            dropped += frame.data_ref().map_or(0, |data| data.len() as u64);
            if dropped > upload::MAX_DROPPED {
                break;
            }
        }
    };
    let _ = tokio::time::timeout(upload::DROP_TIME, rest).await;
}

/// Writes a request's body to a new file, up to [`upload::MAX_BYTES`].
async fn write_body(file: &FilePath, body: &mut axum::body::Body) -> Result<(), (StatusCode, String)> {
    use http_body_util::BodyExt;
    use tokio::io::AsyncWriteExt;
    let failed = |e: std::io::Error| (StatusCode::INTERNAL_SERVER_ERROR, format!("can't write the file: {e}"));
    let mut out = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(file)
        .await
        .map_err(failed)?;
    let mut total = 0u64;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| (StatusCode::BAD_REQUEST, format!("the file didn't arrive whole: {e}")))?;
        let Ok(data) = frame.into_data() else { continue };
        total += data.len() as u64;
        if total > upload::MAX_BYTES {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("a file of at most {} GiB", upload::MAX_BYTES >> 30),
            ));
        }
        out.write_all(&data).await.map_err(failed)?;
    }
    out.flush().await.map_err(failed)
}

#[derive(Deserialize)]
struct FormatRequest {
    sql: String,
}

/// `POST /api/format` `{"sql"}`: the SQL laid out ([`format`]), `{"sql"}`; 422 when it can't be formatted safely.
async fn format_sql(Json(request): Json<FormatRequest>) -> Response {
    match tokio::task::spawn_blocking(move || format::format(&request.sql)).await {
        Ok(Some(sql)) => Json(serde_json::json!({ "sql": sql })).into_response(),
        Ok(None) => error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "this SQL can't be formatted without changing it",
        ),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "formatting failed"),
    }
}

/// `GET /api/notebooks`: the notebooks in the folder, newest first.
async fn list_notebooks(State(app): State<Arc<App>>) -> Response {
    let worker = app.clone();
    match tokio::task::spawn_blocking(move || worker.folder.list()).await {
        Ok(list) => Json(serde_json::json!({ "dir": app.folder.root().display().to_string(), "notebooks": list }))
            .into_response(),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "listing the notebooks failed"),
    }
}

/// `GET /api/notebooks/{path}`: a notebook and its version.
async fn read_notebook(State(app): State<Arc<App>>, Path(path): Path<String>) -> Response {
    let read = tokio::task::spawn_blocking(move || {
        app.folder.read(&path).map(|(notebook, version)| {
            let other = other_database(&app, &path, notebook.database.as_deref());
            (notebook, version, other)
        })
    })
    .await;
    match read {
        Ok(Ok((notebook, version, other))) => Json(serde_json::json!({
            "notebook": notebook,
            "version": version,
            // the database the notebook was saved with, when it isn't the one open
            "other_database": other,
        }))
        .into_response(),
        Ok(Err(refusal)) => refused(refusal),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "reading the notebook failed"),
    }
}

#[derive(Deserialize)]
struct SaveRequest {
    notebook: notebooks::Notebook,
    /// the version the page read; `null` to make a new file
    base_version: Option<String>,
}

/// `PUT /api/notebooks/{path}` with `{"notebook", "base_version"}`: saves it if the file is still at that version;
/// answers with the new version. A notebook keeps the database it records; one that records none (a new one, or one
/// the page moves to the open database) records the open database, as a path from its own folder when it can.
async fn write_notebook(
    State(app): State<Arc<App>>,
    Path(path): Path<String>,
    Json(request): Json<SaveRequest>,
) -> Response {
    let mut notebook = request.notebook;
    // a page of the version before still sends its format; the file is written in this one
    if !notebooks::readable(&notebook.format) {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            &format!("this version writes {}", notebooks::FORMAT),
        );
    }
    let written = tokio::task::spawn_blocking(move || {
        if notebook.database.is_none() {
            notebook.database = Some(database_from(&app, &path));
        }
        app.folder.write(&path, &notebook, request.base_version.as_deref())
    })
    .await;
    match written {
        Ok(Ok(version)) => Json(serde_json::json!({ "version": version })).into_response(),
        Ok(Err(refusal)) => refused(refusal),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "saving the notebook failed"),
    }
}

/// The database `recorded` by notebook `path`, when it isn't the open one.
fn other_database(app: &App, path: &str, recorded: Option<&str>) -> Option<String> {
    let recorded = recorded?;
    let same = match (recorded, &app.database_file) {
        (":memory:", None) => true,
        (":memory:", Some(_)) | (_, None) => false,
        (name, Some(open)) => {
            let notebook_dir = app.folder.root().join(path);
            let base = notebook_dir.parent().unwrap_or(app.folder.root());
            std::fs::canonicalize(base.join(name)).is_ok_and(|file| &file == open)
        }
    };
    (!same).then(|| recorded.to_string())
}

#[derive(Deserialize)]
struct RenameRequest {
    from: String,
    to: String,
    /// the version of `from` the page has; the rename is refused if the file changed since
    base_version: String,
    /// keep `from` (save a copy) instead of moving it
    #[serde(default)]
    copy: bool,
}

/// `POST /api/rename` with `{"from", "to", "base_version", "copy"}`: moves (or copies) a notebook to a new name in the
/// folder; refused if `to` exists. Answers with the version of the file at `to`.
async fn rename_notebook(State(app): State<Arc<App>>, Json(request): Json<RenameRequest>) -> Response {
    let renamed = tokio::task::spawn_blocking(move || {
        app.folder
            .rename(&request.from, &request.to, &request.base_version, request.copy)
    })
    .await;
    match renamed {
        Ok(Ok(version)) => Json(serde_json::json!({ "version": version })).into_response(),
        Ok(Err(refusal)) => refused(refusal),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "renaming the notebook failed"),
    }
}

#[derive(Deserialize)]
struct DeleteQuery {
    version: String,
}

/// `DELETE /api/notebooks/{path}?version=v`: moves the notebook to the trash, if the file is still at that version;
/// answers `{"id"}`, what it is called there.
async fn delete_notebook(
    State(app): State<Arc<App>>,
    Path(path): Path<String>,
    Query(query): Query<DeleteQuery>,
) -> Response {
    let deleted = tokio::task::spawn_blocking(move || app.folder.delete(&path, &query.version)).await;
    match deleted {
        Ok(Ok(id)) => Json(serde_json::json!({ "id": id })).into_response(),
        Ok(Err(refusal)) => refused(refusal),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "deleting the notebook failed"),
    }
}

/// Runs `work` on the notebook folder, off the threads that answer requests, and answers with what it gives.
async fn with_folder(
    app: Arc<App>,
    work: impl FnOnce(&notebooks::Folder) -> Result<serde_json::Value, notebooks::Refusal> + Send + 'static,
) -> Response {
    match tokio::task::spawn_blocking(move || work(&app.folder)).await {
        Ok(Ok(answer)) => Json(answer).into_response(),
        Ok(Err(refusal)) => refused(refusal),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "reading the notebook folder failed"),
    }
}

#[derive(Deserialize)]
struct VersionsQuery {
    path: String,
}

/// `GET /api/versions?path=p`: when each earlier version of the notebook was saved (`{"versions": [ms, ...]}`), the
/// newest first; the time names the version ([`versions`]).
async fn list_versions(State(app): State<Arc<App>>, Query(query): Query<VersionsQuery>) -> Response {
    with_folder(app, move |folder| {
        Ok(serde_json::json!({ "versions": folder.versions(&query.path)? }))
    })
    .await
}

#[derive(Deserialize)]
struct VersionQuery {
    path: String,
    id: u64,
}

/// `GET /api/versions/changes?path=p&id=ms`: what changed from that version to the notebook's file as it is, as
/// `pintaildb notebook diff` shows it, without the results: `{"changes": [{"kind", "text"}, ...]}`.
async fn version_changes(State(app): State<Arc<App>>, Query(query): Query<VersionQuery>) -> Response {
    with_folder(app, move |folder| {
        let then = folder.version_at(&query.path, query.id)?;
        let now = versions::without_results(folder.read(&query.path)?.0);
        Ok(serde_json::json!({ "changes": diff::changed(&then, &now) }))
    })
    .await
}

#[derive(Deserialize)]
struct RestoreRequest {
    path: String,
    id: u64,
    base_version: String,
}

/// `POST /api/versions/restore` with `{"path", "id", "base_version"}`: makes the notebook what it was then, if its
/// file is still at that version; what it is now becomes a version. Answers with the file's new version.
async fn restore_version(State(app): State<Arc<App>>, Json(request): Json<RestoreRequest>) -> Response {
    with_folder(app, move |folder| {
        let version = folder.restore_version(&request.path, request.id, &request.base_version)?;
        Ok(serde_json::json!({ "version": version }))
    })
    .await
}

/// `GET /api/trash`: the notebooks deleted, the latest first, and how many days each is kept.
async fn list_trash(State(app): State<Arc<App>>) -> Response {
    with_folder(app, |folder| {
        Ok(serde_json::json!({ "trash": folder.trash(), "days": versions::TRASH_DAYS }))
    })
    .await
}

/// `POST /api/trash/{id}/restore`: puts the notebook back; answers `{"path"}`, another than it had when that is taken.
async fn restore_trashed(State(app): State<Arc<App>>, Path(id): Path<u64>) -> Response {
    with_folder(app, move |folder| {
        Ok(serde_json::json!({ "path": folder.restore_deleted(id)? }))
    })
    .await
}

/// `DELETE /api/trash/{id}`: removes the notebook for good.
async fn remove_trashed(State(app): State<Arc<App>>, Path(id): Path<u64>) -> Response {
    with_folder(app, move |folder| {
        folder.remove_deleted(id)?;
        Ok(serde_json::json!({}))
    })
    .await
}

/// The open database as notebook `path` records it: from the notebook's folder when it is under it, else absolute.
fn database_from(app: &App, path: &str) -> String {
    let Some(file) = &app.database_file else {
        return ":memory:".into();
    };
    let notebook_dir = app.folder.root().join(path).parent().map(FilePath::to_path_buf);
    match notebook_dir.and_then(|dir| file.strip_prefix(dir).ok().map(FilePath::to_path_buf)) {
        Some(inside) => inside
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/"),
        None => file.display().to_string(),
    }
}

fn refused(refusal: notebooks::Refusal) -> Response {
    use notebooks::Refusal;
    match refusal {
        Refusal::BadPath(message) => error(StatusCode::BAD_REQUEST, &message),
        Refusal::Missing => error(StatusCode::NOT_FOUND, "no such notebook"),
        Refusal::Changed { version } => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "the notebook file changed since it was opened",
                "version": version,
            })),
        )
            .into_response(),
        Refusal::Invalid(message) => error(StatusCode::UNPROCESSABLE_ENTITY, &message),
        Refusal::Exists => error(StatusCode::CONFLICT, "a notebook of that name is already there"),
        Refusal::Io(e) => error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

/// Refuses a request for a host that isn't this server ([`remote::answers`]), and one that a page of another site sent
/// ([`remote::foreign`]); gives every answer its headers.
async fn check_host(State(address): State<SocketAddr>, request: Request, next: Next) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    if !remote::answers(address, host) {
        let port = address.port();
        return error(
            StatusCode::FORBIDDEN,
            &if address.ip().is_loopback() {
                format!(
                    "this server answers only on 127.0.0.1:{port} and localhost:{port}; over an ssh tunnel, use the \
                     same port on both sides"
                )
            } else {
                "this server answers only to its address: open the link it printed".to_string()
            },
        );
    }
    let origin = request.headers().get(header::ORIGIN).map(|o| o.to_str().unwrap_or(""));
    if origin.is_some_and(|origin| remote::foreign(origin, host)) {
        return error(StatusCode::FORBIDDEN, "this server takes no requests from other sites");
    }
    let mut response = next.run(request).await;
    secure(&mut response);
    response
}

/// The headers every answer carries: nothing sniffed, framed or referred, and the page's content security policy.
pub(crate) fn secure(response: &mut Response) {
    secure_with(response, CONTENT_SECURITY_POLICY);
}

/// As [`secure`], with policy `policy`.
pub(crate) fn secure_with(response: &mut Response, policy: &'static str) {
    let headers = response.headers_mut();
    headers.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
    // the page loads nothing from elsewhere: an image in a notebook someone sent can't call out
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(policy));
}

/// What the page may load: its own files, and images and fonts that are data in the page; styles inline too
/// (CodeMirror and the charts set them).
const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
     img-src 'self' data: blob:; font-src 'self' data:; connect-src 'self'; worker-src 'self' blob:; \
     object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// A shared server's ([`shared`]): as [`CONTENT_SECURITY_POLICY`], but its login and log-out forms post to it.
pub(crate) const SHARED_CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self'; style-src 'self'      'unsafe-inline'; img-src 'self' data: blob:; font-src 'self' data:; connect-src 'self'; worker-src 'self' blob:;      object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

async fn require_token(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    if !has_token(request.headers(), &app.token) {
        return error(
            StatusCode::UNAUTHORIZED,
            "open the link printed in the terminal; it carries the token",
        );
    }
    next.run(request).await
}

fn has_token(headers: &HeaderMap, token: &str) -> bool {
    let given = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .unwrap_or("");
    // compared in full whatever the first difference, so the time taken doesn't tell how much of a guess was right
    given.len() == token.len() && given.bytes().zip(token.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

/// `GET /api/info`: the database the notebook has open, and the engine's version, asked of the engine itself.
async fn info(State(app): State<Arc<App>>) -> Response {
    let database = app.database.clone();
    let version = tokio::task::spawn_blocking(move || -> pintaildb::Result<String> {
        let mut connection = database.connect()?;
        let result = connection.query("SELECT version()")?;
        Ok(result.value(0, 0).try_to_string().unwrap_or_default())
    })
    .await;
    match version {
        Ok(Ok(version)) => Json(serde_json::json!({
            "database": app.name,
            "read_only": app.database.is_read_only(),
            "version": version,
            "notebook_dir": app.folder.root().display().to_string(),
            "notebook": app.opened,
            // the Untitled notebook is kept by the server (`/api/untitled`)
            "keeps_state": app.state.is_some(),
            // the page may stop the server (`/api/stop`)
            "can_stop": app.stop.is_some(),
            // how long the server goes on with nobody using it, in words; null: until it is stopped
            "stop_after": app.stop_after.map(idle::words),
            // a shared server's user, the databases they may open, and where they log out and pick another
            "shared": app.shared.as_ref().map(|owner| serde_json::json!({
                "user": owner.user,
                "databases": owner.databases,
            })),
        }))
        .into_response(),
        Ok(Err(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "the query thread failed"),
    }
}

/// `POST /api/stop`: stops the server and the queries it runs, for every page open on it. 403 when it was started with
/// `--no-stop`.
async fn stop_server(State(app): State<Arc<App>>) -> Response {
    match &app.stop {
        Some(stop) => {
            // this answer still goes out: stopping waits for the requests begun
            stop.notify_one();
            StatusCode::ACCEPTED.into_response()
        }
        None => error(
            StatusCode::FORBIDDEN,
            "this server was started with --no-stop (no_stop in Python): stop it where it runs",
        ),
    }
}

fn no_state() -> Response {
    error(
        StatusCode::NOT_FOUND,
        "this notebook has no data folder to keep the Untitled notebook in (set PINTAILDB_NOTEBOOK_DATA)",
    )
}

/// Runs `work` on the store, off the async threads.
async fn with_store<T: Send + 'static>(
    app: Arc<App>,
    work: impl FnOnce(&state::Store) -> std::io::Result<T> + Send + 'static,
) -> Result<T, Response> {
    if app.state.is_none() {
        return Err(no_state());
    }
    match tokio::task::spawn_blocking(move || work(app.state.as_ref().expect("checked above"))).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(e)) => Err(error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("the data folder: {e}"),
        )),
        Err(_) => Err(error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the data folder: the thread failed",
        )),
    }
}

/// `GET /api/untitled`: the Untitled notebook's cells as last kept (`{"untitled": {"cells", "at"} | null}`).
async fn read_untitled(State(app): State<Arc<App>>) -> Response {
    match with_store(app, |store| Ok(store.untitled())).await {
        Ok(untitled) => Json(serde_json::json!({ "untitled": untitled })).into_response(),
        Err(response) => response,
    }
}

#[derive(Deserialize)]
struct KeepUntitled {
    untitled: Option<serde_json::Value>,
}

/// `PUT /api/untitled` with `{"untitled": {"cells": [...], "at": ms} | null}`: keeps it, or forgets it.
async fn keep_untitled(State(app): State<Arc<App>>, Json(request): Json<KeepUntitled>) -> Response {
    if request
        .untitled
        .as_ref()
        .is_some_and(|u| !u.get("cells").is_some_and(serde_json::Value::is_array))
    {
        return error(StatusCode::BAD_REQUEST, "the Untitled notebook is {\"cells\": [...]}");
    }
    match with_store(app, move |store| store.keep_untitled(request.untitled.as_ref())).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(response) => response,
    }
}

/// `GET /api/schema`: the tables and views with their columns, the notebook's temporary ones too, its open transaction,
/// and the function names.
async fn schema(State(app): State<Arc<App>>) -> Response {
    let database = app.database.clone();
    match tokio::task::spawn_blocking(move || explore::schema(&database)).await {
        Ok(Ok(schema)) => Json(schema.with_session(app.kernel.session())).into_response(),
        Ok(Err(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "the query thread failed"),
    }
}

#[derive(Deserialize)]
struct PeekQuery {
    database: String,
    schema: String,
    name: String,
    #[serde(default)]
    view: bool,
}

/// `GET /api/peek?database=&schema=&name=&view=`: the first rows of a table or view, and a table's row count
/// ([`explore::peek`]); an error of the SQL as a run's is.
async fn peek(State(app): State<Arc<App>>, Query(query): Query<PeekQuery>) -> Response {
    let database = app.database.clone();
    let peeked = tokio::task::spawn_blocking(move || {
        explore::peek(&database, &query.database, &query.schema, &query.name, query.view)
    })
    .await;
    match peeked {
        Ok(Ok(peek)) => Json(peek).into_response(),
        Ok(Err(e)) => sql_error(&e, None),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "the query thread failed"),
    }
}

#[derive(Deserialize)]
struct ProfileQuery {
    database: String,
    schema: String,
    name: String,
    column: String,
}

/// `GET /api/profile?database=&schema=&name=&column=`: a column's profile ([`explore::column_profile`]), read on a
/// connection of its own; an error of the SQL as a run's is.
async fn column_profile(State(app): State<Arc<App>>, Query(query): Query<ProfileQuery>) -> Response {
    let database = app.database.clone();
    let profiled = tokio::task::spawn_blocking(move || {
        explore::column_profile(&database, &query.database, &query.schema, &query.name, &query.column)
    })
    .await;
    match profiled {
        Ok(Ok(profile)) => Json(profile).into_response(),
        Ok(Err(e)) => sql_error(&e, None),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "the query thread failed"),
    }
}

#[derive(Deserialize)]
struct ValuesRequest {
    sql: String,
    #[serde(default)]
    params: Vec<params::Param>,
}

/// `POST /api/values` with `{"sql", "params"}`: the values of an input's choice ([`explore::choices`]), read on a
/// connection of their own, which sees the database's tables but not the notebook's temporary ones.
async fn values(State(app): State<Arc<App>>, Json(request): Json<ValuesRequest>) -> Response {
    let sql = match params::inline(&request.sql, &request.params) {
        Ok(sql) => sql,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let database = app.database.clone();
    let read = tokio::task::spawn_blocking(move || explore::choices(&database, &sql)).await;
    match read {
        Ok(Ok(choices)) => Json(choices).into_response(),
        Ok(Err(e)) => sql_error(&e, None),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "the query thread failed"),
    }
}

/// `sql` reading the inputs `params` ([`params`]), which are set on the notebook's connection first.
pub(crate) fn with_inputs(kernel: &Kernel, sql: &str, params: &[params::Param]) -> Result<String, Failure> {
    if params.is_empty() {
        return Ok(sql.to_string());
    }
    let setup = params::setup(params)
        .map_err(|message| Failure::Sql(pintaildb::Error::new(pintaildb::ErrorKind::Invalid, message)))?;
    kernel.run(&setup, 0)?;
    let names: Vec<&str> = params.iter().map(|p| p.name.as_str()).collect();
    Ok(params::rewrite(sql, &names).text)
}

#[derive(Deserialize)]
struct ExplainRequest {
    sql: String,
    #[serde(default)]
    analyze: bool,
    #[serde(default)]
    params: Vec<params::Param>,
}

/// `POST /api/explain` with `{"sql": ..., "analyze": bool}`: the plan of the cell's last statement as text. With
/// `analyze` the statement runs, in the notebook's session, and the plan has the time and rows of each operator.
async fn explain(State(app): State<Arc<App>>, Json(request): Json<ExplainRequest>) -> Response {
    let sql = request.sql;
    let worker = app.clone();
    let planned = {
        tokio::task::spawn_blocking(move || -> Result<String, Failure> {
            let sql = with_inputs(&worker.kernel, &sql, &request.params)?;
            let statement = explore::last_statement(&worker.database, &sql).map_err(Failure::Sql)?;
            explore::explain(&worker.kernel, &statement, request.analyze)
        })
        .await
    };
    match planned {
        Ok(Ok(plan)) => Json(serde_json::json!({ "plan": plan })).into_response(),
        // the error is of the SQL wrapped around the statement, not of the cell as written: no place to mark
        other => failure_response(other.map(|r| r.map(|_| ())), None),
    }
}

#[derive(Deserialize)]
struct RefineRequest {
    /// the SQL that made the result
    sql: String,
    #[serde(default)]
    params: Vec<params::Param>,
    #[serde(flatten)]
    refine: explore::Refine,
    rows: Option<usize>,
    /// the page's name for this run, to stop it by (`/api/cancel`)
    run: Option<String>,
}

/// `POST /api/refine` with `{"sql", "params", "filter": {"text", "columns"}, "sort": {"column", "descending"},
/// "rows", "run"}`: the cell's last statement, a query, run again filtered and sorted ([`explore::refined`]), for a
/// result with more rows than the page has read. Answers as `/api/run` does; the result it makes is the open one.
async fn refine(State(app): State<Arc<App>>, Json(request): Json<RefineRequest>) -> Response {
    let rows = request.rows.unwrap_or(PAGE_ROWS);
    let worker = app.clone();
    let ran = tokio::task::spawn_blocking(move || -> Result<Page, Failure> {
        let sql = with_inputs(&worker.kernel, &request.sql, &request.params)?;
        let statement = explore::last_statement(&worker.database, &sql).map_err(Failure::Sql)?;
        if let Some(refused) = explore::refuse_refine(&statement) {
            return Err(refused);
        }
        let refined = explore::refined(&statement, &request.refine);
        worker.kernel.run_as(&refined, rows, request.run.as_deref())
    })
    .await;
    match ran {
        Ok(Ok(page)) => {
            let mut response = arrow_response(&page);
            response
                .headers_mut()
                .insert("x-query", HeaderValue::from_static("true"));
            response
        }
        Ok(Err(failure)) => failure_response(Ok(Err(failure)), None),
        Err(e) => failure_response(Err(e), None),
    }
}

#[derive(Deserialize)]
struct ExportRequest {
    sql: String,
    format: explore::Format,
    /// the name to give the file, without its extension
    name: Option<String>,
    #[serde(default)]
    params: Vec<params::Param>,
}

/// `POST /api/export` with `{"sql": ..., "format": "csv" | "parquet" | "json"}`: writes the whole result of the
/// cell's last statement to a file (`COPY`, in the notebook's session) and answers with the link to fetch it from,
/// once, within two minutes.
async fn export(State(app): State<Arc<App>>, Json(request): Json<ExportRequest>) -> Response {
    let sql = request.sql;
    let worker = app.clone();
    let written = {
        let name = request.name.unwrap_or_else(|| "result".into());
        tokio::task::spawn_blocking(move || -> Result<(String, u64), Failure> {
            let sql = with_inputs(&worker.kernel, &sql, &request.params)?;
            let statement = explore::last_statement(&worker.database, &sql).map_err(Failure::Sql)?;
            worker.exports.export(&worker.kernel, &statement, request.format, &name)
        })
        .await
    };
    match written {
        Ok(Ok((ticket, bytes))) => {
            Json(serde_json::json!({ "url": format!("/download/{ticket}"), "bytes": bytes })).into_response()
        }
        other => failure_response(other.map(|r| r.map(|_| ())), None),
    }
}

/// `GET /api/connections`: the connections the database has (their secrets redacted), where persistent ones are
/// kept, and the kinds of connection the page can make, with their options.
async fn list_connections(State(app): State<Arc<App>>) -> Response {
    if app.shared.is_some() {
        return not_shared();
    }
    let worker = app.clone();
    let listed = tokio::task::spawn_blocking(move || -> Result<_, Failure> {
        let list = connections::list(&worker.kernel)?;
        Ok((list, connections::directory(&worker.kernel)))
    })
    .await;
    match listed {
        Ok(Ok((list, directory))) => Json(serde_json::json!({
            "connections": list,
            "directory": directory,
            "kinds": connections::KINDS,
        }))
        .into_response(),
        other => failure_response(other.map(|r| r.map(|_| ())), None),
    }
}

/// `POST /api/connections`: makes a connection, a persistent secret, or replaces the one of its name.
async fn create_connection(State(app): State<Arc<App>>, Json(new): Json<connections::New>) -> Response {
    if app.shared.is_some() {
        return not_shared();
    }
    let worker = app.clone();
    let made = tokio::task::spawn_blocking(move || connections::create(&worker.kernel, &new)).await;
    match made {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        other => failure_response(other, None),
    }
}

/// `DELETE /api/connections/{name}`: removes a connection.
async fn remove_connection(State(app): State<Arc<App>>, Path(name): Path<String>) -> Response {
    if app.shared.is_some() {
        return not_shared();
    }
    let worker = app.clone();
    let removed = tokio::task::spawn_blocking(move || connections::remove(&worker.kernel, &name)).await;
    match removed {
        Ok(Ok(true)) => StatusCode::NO_CONTENT.into_response(),
        Ok(Ok(false)) => error(StatusCode::NOT_FOUND, "no such connection"),
        other => failure_response(other.map(|r| r.map(|_| ())), None),
    }
}

/// A shared server's connections are its operator's: a persistent secret one user made would be every user's.
fn not_shared() -> Response {
    error(
        StatusCode::FORBIDDEN,
        "on a shared notebook server the connections are the server's, set up by its operator",
    )
}

#[derive(Deserialize)]
struct CheckRequest {
    path: String,
}

/// `POST /api/connections/check`: which connection a URL would use, and the first files there.
async fn check_connection(State(app): State<Arc<App>>, Json(request): Json<CheckRequest>) -> Response {
    let worker = app.clone();
    match tokio::task::spawn_blocking(move || connections::check(&worker.kernel, &request.path)).await {
        Ok(found) => Json(found).into_response(),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "the check stopped"),
    }
}

/// `GET /download/{ticket}`: an export's file, as an attachment; the ticket is good once.
async fn download(State(app): State<Arc<App>>, Path(ticket): Path<String>) -> Response {
    let Some(found) = app.exports.take(&ticket) else {
        return error(
            StatusCode::NOT_FOUND,
            "no such download: an export can be fetched once, within two minutes",
        );
    };
    let file = match tokio::fs::File::open(&found.path).await {
        Ok(file) => file,
        Err(e) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("cannot read the export: {e}"),
            );
        }
    };
    let length = file.metadata().await.map(|m| m.len()).ok();
    // the open file keeps its bytes; where a file in use can't be removed, the folder goes when the server stops
    let _ = std::fs::remove_file(&found.path);
    let body = axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(idle::Sending {
        file,
        _in_use: app.activity.begin(),
    }));
    let mut response = (StatusCode::OK, body).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(found.format.mime()));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(disposition) = HeaderValue::from_str(&format!("attachment; filename=\"{}\"", found.filename)) {
        headers.insert(header::CONTENT_DISPOSITION, disposition);
    }
    if let Some(length) = length {
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    }
    response
}

/// The rows of a page when the request doesn't say.
const PAGE_ROWS: usize = 2_000;

#[derive(Deserialize)]
struct RunRequest {
    sql: String,
    rows: Option<usize>,
    /// the page's name for this run, to stop it by (`/api/cancel`)
    run: Option<String>,
    /// the cell's name: its last statement, a query, is kept as a temporary view of that name too ([`named`])
    view: Option<String>,
    /// the view an earlier name of the cell made, dropped first
    forget: Option<String>,
    /// the notebook's inputs, set before the cell runs; its `$name`s read them ([`params`])
    #[serde(default)]
    params: Vec<params::Param>,
    /// what the cell expects of its result ([`expect`]): checked here, the outcome in `x-expect` and `x-expect-text`
    expect: Option<expect::Expect>,
}

/// Whether the result a run gave holds to `expect`. A result not read to its end is read on into a kept result
/// ([`Kernel::keep_rest`]), to count its rows.
pub(crate) fn expectation(app: &App, page: &Page, expect: &expect::Expect) -> expect::Outcome {
    let given: u64 = page.batches.iter().map(|b| b.num_rows() as u64).sum();
    let (rows, exact) = if page.done || expect.of != "rows" {
        (given, page.done)
    } else {
        app.kernel.keep_rest(page.id).unwrap_or((given, false))
    };
    let first = expect::first_value(&page.batches);
    expect.outcome(rows, exact, first.as_ref().map(|v| v.as_deref()))
}

/// `text` for a header: bytes other than printable ASCII, and `%`, as `%XX`, which the page decodes.
fn header_text(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if (0x20..0x7f).contains(&byte) && byte != b'%' {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `POST /api/run` with `{"sql": ..., "rows": n}`: runs the SQL and answers with the first rows of the last
/// statement's result as an Arrow IPC stream ([`arrow_response`]), or the error as JSON ([`sql_error`]).
async fn run_sql(State(app): State<Arc<App>>, Json(request): Json<RunRequest>) -> Response {
    if request.sql.trim().is_empty() {
        return error(StatusCode::BAD_REQUEST, "there is no SQL to run");
    }
    if let Some(name) = &request.view
        && let Err(message) = named::check_name(name)
    {
        return error(StatusCode::BAD_REQUEST, &message);
    }
    if let Some(Err(message)) = request.expect.as_ref().map(expect::Expect::check) {
        return error(StatusCode::BAD_REQUEST, &message);
    }
    let setup = match params::setup(&request.params) {
        Ok(setup) => setup,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let rows = request.rows.unwrap_or(PAGE_ROWS);
    let sql = request.sql;
    let view = request.view.clone();
    let worker = app.clone();
    let ran = {
        let sql = sql.clone();
        tokio::task::spawn_blocking(move || {
            let cell = CellRun {
                sql: &sql,
                view: request.view.as_deref(),
                forget: request.forget.as_deref(),
                params: &request.params,
                setup: &setup,
                rows,
                run: request.run.as_deref(),
            };
            run_cell(&worker, &cell).map(|ran| {
                let outcome = request.expect.as_ref().map(|e| expectation(&worker, &ran.page, e));
                (ran, outcome)
            })
        })
        .await
    };
    match ran {
        Ok(Ok((ran, outcome))) => {
            let mut response = arrow_response(&ran.page);
            let headers = response.headers_mut();
            if let Some(outcome) = outcome {
                headers.insert(
                    "x-expect",
                    HeaderValue::from_static(if outcome.passed() { "pass" } else { "fail" }),
                );
                if let Ok(text) = HeaderValue::from_str(&header_text(outcome.text())) {
                    headers.insert("x-expect-text", text);
                }
            }
            headers.insert(
                "x-query",
                HeaderValue::from_static(if ran.query { "true" } else { "false" }),
            );
            if ran.viewed
                && let Some(Ok(name)) = view.as_deref().map(HeaderValue::from_str)
            {
                headers.insert("x-view", name);
            }
            response
        }
        Ok(Err(CellFailure {
            failure: Failure::Sql(e),
            located,
            in_cell,
        })) => sql_error_at(&e, located, in_cell.then_some(sql.as_str())),
        Ok(Err(CellFailure { failure, .. })) => failure_response(Ok(Err(failure)), Some(&sql)),
        Err(e) => failure_response(Err(e), Some(&sql)),
    }
}

/// A cell to run: its SQL, its name, and the notebook's inputs.
pub(crate) struct CellRun<'a> {
    pub sql: &'a str,
    /// the cell's name: its last statement, a query, is kept as a temporary view of that name too ([`named`])
    pub view: Option<&'a str>,
    /// the view an earlier name of the cell made, dropped first
    pub forget: Option<&'a str>,
    /// the notebook's inputs, which the cell's `$name`s read ([`params`])
    pub params: &'a [params::Param],
    /// the statements that set them ([`params::setup`])
    pub setup: &'a str,
    pub rows: usize,
    /// the page's name for the run, to stop it by
    pub run: Option<&'a str>,
}

/// What [`run_cell`] ran: the first rows, whether they are a query's, and whether the cell's view was made.
pub(crate) struct Ran {
    pub page: Page,
    pub query: bool,
    pub viewed: bool,
}

/// Why [`run_cell`] failed, and for an engine error where it is in the cell as written.
pub(crate) struct CellFailure {
    pub failure: Failure,
    pub located: Option<location::Located>,
    /// whether the error's lines are the cell's (else they are SQL the cell didn't write, and are left out)
    pub in_cell: bool,
}

/// Runs a cell on the kernel (call it off the async threads): its inputs set first, `$name`s read from them, and its
/// last statement kept as its view when it is named.
pub(crate) fn run_cell(app: &App, cell: &CellRun<'_>) -> Result<Ran, CellFailure> {
    let names: Vec<&str> = cell.params.iter().map(|p| p.name.as_str()).collect();
    let rewritten = params::rewrite(cell.sql, &names);
    let sql = rewritten.text.as_str();
    // whether the rows are a query's, which can be charted, exported and planned again, or a statement's
    // (`Count`, `Success`)
    let last = explore::last_statement(&app.database, sql).ok();
    let query = last.as_deref().is_some_and(explore::is_query);
    // a named cell whose last statement is a query makes its view too; another runs as it is
    let script = match (cell.view, &last) {
        (Some(name), Some(last)) if query => named::Script::new(sql, last, name, cell.forget),
        (None, _) => cell.forget.and_then(|old| named::Script::forgetting(sql, old)),
        _ => None,
    };
    let viewed = script.is_some() && cell.view.is_some();
    // the inputs first, when there are any; then the cell, as a script that knows where its parts came from
    let script = match script {
        _ if cell.setup.is_empty() => script,
        script => {
            let mut script = script.unwrap_or_else(|| named::Script::plain(sql));
            script.prepend(cell.setup);
            Some(script)
        }
    };
    let text = script.as_ref().map_or(sql, |s| s.text.as_str());
    match app.kernel.run_as(text, cell.rows, cell.run) {
        Ok(page) => Ok(Ran { page, query, viewed }),
        Err(Failure::Sql(e)) => {
            let (located, in_cell) = match &script {
                Some(script) => {
                    let located = location::locate(&e.message, &script.text)
                        .map(|l| script.locate_in_cell(l, &rewritten.text))
                        .map(|l| {
                            let (offset, length) = rewritten.to_cell(l.offset, l.length);
                            let (line, column) = location::line_and_column(cell.sql, offset);
                            location::Located {
                                message: l.message,
                                line,
                                column,
                                offset,
                                length,
                            }
                        });
                    // a place only in the script (no place in the cell) isn't shown: its lines are the script's
                    let in_cell = located.is_some();
                    (located, in_cell)
                }
                None => (location::locate(&e.message, cell.sql), true),
            };
            Err(CellFailure {
                failure: Failure::Sql(e),
                located,
                in_cell,
            })
        }
        Err(failure) => Err(CellFailure {
            failure,
            located: None,
            in_cell: true,
        }),
    }
}

#[derive(Deserialize)]
struct RunNotebookRequest {
    /// the notebook to run, as a path in the folder
    path: String,
    /// values for its inputs, by name
    #[serde(default)]
    args: std::collections::BTreeMap<String, String>,
    /// the inputs of the notebook running it, which an arg `$name` reads
    #[serde(default)]
    params: Vec<params::Param>,
    /// the path of the notebook running it, which the run may not come back to
    from: Option<String>,
    /// the page's name for this run, to stop it by (`/api/cancel`)
    run: Option<String>,
}

/// `POST /api/run-notebook` with `{"path", "args", "params", "from", "run"}`: runs that notebook's cells in order on
/// this connection ([`chain`]), and answers with the cells it ran and, when it stopped early, why and where.
async fn run_notebook(State(app): State<Arc<App>>, Json(request): Json<RunNotebookRequest>) -> Response {
    if request.path.trim().is_empty() {
        return error(StatusCode::BAD_REQUEST, "no notebook is named to run");
    }
    let ran = tokio::task::spawn_blocking(move || {
        chain::run(
            &app,
            request.path.trim(),
            &request.args,
            &request.params,
            request.from.as_deref(),
            request.run.as_deref(),
        )
    })
    .await;
    match ran {
        Ok(outcome) => Json(outcome).into_response(),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "the kernel thread stopped"),
    }
}

#[derive(Deserialize)]
struct ChartRequest {
    /// the SQL that made the result
    sql: String,
    #[serde(default)]
    params: Vec<params::Param>,
    /// the grid's filter and sort, which the chart is of
    #[serde(flatten)]
    refine: explore::Refine,
    chart: explore::ChartBy,
    /// the page's name for this run, to stop it by (`/api/cancel`)
    run: Option<String>,
}

/// `POST /api/chart` with `{"sql", "params", "filter", "sort", "chart": {"x", "y", "by", "aggregate"}, "run"}`: a
/// chart of every row of the cell's last statement, a query, worked out by the engine ([`explore::chart_sql`]), for a
/// result with more rows than the page has read. Answers with all its rows as one Arrow stream; the result the page
/// reads stays open.
async fn chart(State(app): State<Arc<App>>, Json(request): Json<ChartRequest>) -> Response {
    let worker = app.clone();
    let ran = tokio::task::spawn_blocking(move || -> Result<Page, Failure> {
        let sql = with_inputs(&worker.kernel, &request.sql, &request.params)?;
        let statement = explore::last_statement(&worker.database, &sql).map_err(Failure::Sql)?;
        if let Some(refused) = explore::refuse_chart(&statement) {
            return Err(refused);
        }
        let source = explore::refined(&statement, &request.refine);
        let charted = explore::chart_sql(&source, &request.chart)
            .map_err(|message| Failure::Sql(pintaildb::Error::new(pintaildb::ErrorKind::InvalidInput, message)))?;
        let mut page = worker
            .kernel
            .run_as(&charted, kernel::MAX_PAGE_ROWS, request.run.as_deref())?;
        let id = page.id;
        while !page.done {
            let mut more = worker.kernel.page(id, kernel::MAX_PAGE_ROWS)?;
            more.batches.splice(0..0, std::mem::take(&mut page.batches));
            page = more;
        }
        Ok(page)
    })
    .await;
    match ran {
        Ok(Ok(page)) => arrow_response(&page),
        other => failure_response(other.map(|r| r.map(|_| ())), None),
    }
}

#[derive(Deserialize)]
struct PageRequest {
    rows: Option<usize>,
}

/// `GET /api/results/{id}?rows=n`: the next rows of an open result.
async fn next_page(State(app): State<Arc<App>>, Path(id): Path<u64>, Query(request): Query<PageRequest>) -> Response {
    let rows = request.rows.unwrap_or(PAGE_ROWS);
    let read = tokio::task::spawn_blocking(move || app.kernel.page(id, rows)).await;
    match read {
        Ok(Ok(page)) => arrow_response(&page),
        other => failure_response(other.map(|r| r.map(|_| ())), None),
    }
}

/// `DELETE /api/results/{id}`: closes a result the page no longer reads; its query stops.
async fn close_result(State(app): State<Arc<App>>, Path(id): Path<u64>) -> StatusCode {
    let _ = tokio::task::spawn_blocking(move || app.kernel.close(id)).await;
    StatusCode::NO_CONTENT
}

#[derive(Deserialize)]
struct CancelRequest {
    run: Option<String>,
}

/// `POST /api/cancel`, with `{"run": name}`: stops that run, running or waiting for its turn, and nothing else;
/// without a body, stops the query that is running. The run answers with an `INTERRUPT` error.
async fn cancel(State(app): State<Arc<App>>, body: axum::body::Bytes) -> StatusCode {
    let run = serde_json::from_slice::<CancelRequest>(&body).ok().and_then(|r| r.run);
    match run {
        Some(run) => app.kernel.cancel_run(&run),
        None => app.kernel.cancel(),
    }
    StatusCode::NO_CONTENT
}

/// `POST /api/restart`: the notebook's session starts again ([`Kernel::restart`]): settings, temporary tables, the named
/// cells' views and an open transaction are gone, the database stays. What runs or waits ends with an `INTERRUPT` error.
async fn restart(State(app): State<Arc<App>>) -> Response {
    let done = tokio::task::spawn_blocking(move || app.kernel.restart(&app.database, app.setup.as_deref())).await;
    failure_response(done, None)
}

/// The answer to a kernel job that failed (or one that didn't). `sql` is the cell's SQL the error is
/// to be placed in; `None` when the job ran other SQL (a page, or the cell's statement wrapped in EXPLAIN or COPY).
fn failure_response(done: Result<Result<(), Failure>, tokio::task::JoinError>, sql: Option<&str>) -> Response {
    match done {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(Failure::Sql(e))) => sql_error(&e, sql),
        Ok(Err(Failure::Gone)) => error(StatusCode::GONE, "this result was closed; run the cell again"),
        Ok(Err(Failure::Cut(rows))) => error(StatusCode::GONE, &cut_message(rows)),
        Ok(Err(Failure::Stopped)) | Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "the kernel thread stopped"),
    }
}

/// What the page says of a result cut when another run took the connection.
pub(crate) fn cut_message(rows: u64) -> String {
    let plural = if rows == 1 { "row" } else { "rows" };
    format!("kept the first {rows} {plural} when another cell ran; run the cell again for the rest")
}

/// A page as an Arrow IPC stream, with its id, whether it is the last, its row count and the time taken in headers.
fn arrow_response(page: &Page) -> Response {
    let mut body = Vec::new();
    let written = (|| -> Result<(), pintaildb::arrow::error::ArrowError> {
        let mut writer = arrow_ipc::writer::StreamWriter::try_new(&mut body, &page.schema)?;
        for batch in &page.batches {
            writer.write(batch)?;
        }
        writer.finish()
    })();
    if let Err(e) = written {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("cannot write the result as Arrow: {e}"),
        );
    }
    let rows: usize = page.batches.iter().map(|b| b.num_rows()).sum();
    let mut response = (StatusCode::OK, body).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/vnd.apache.arrow.stream"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert("x-result-id", HeaderValue::from(page.id));
    headers.insert(
        "x-done",
        HeaderValue::from_static(if page.done { "true" } else { "false" }),
    );
    headers.insert("x-rows", HeaderValue::from(rows));
    headers.insert("x-elapsed-ms", HeaderValue::from(page.elapsed.as_millis() as u64));
    response
}

/// An engine error as JSON: its kind and message, and where in `sql` it is when the engine says (line and column
/// from 1, and the offset and length in UTF-16 units, as the editor counts); the message then leaves out the `LINE`
/// lines the shell shows, as the editor marks the place instead.
fn sql_error(e: &pintaildb::Error, sql: Option<&str>) -> Response {
    let located = sql.and_then(|sql| location::locate(&e.message, sql));
    sql_error_at(e, located, sql)
}

/// [`sql_error`] with its place in the SQL found already.
fn sql_error_at(e: &pintaildb::Error, located: Option<location::Located>, sql: Option<&str>) -> Response {
    let message = match &located {
        Some(l) => l.message.as_str(),
        // the place is in SQL the page didn't write: leave out the lines that show it
        None if sql.is_none() => e
            .message
            .rfind("\n\nLINE ")
            .map_or(e.message.as_str(), |at| &e.message[..at]),
        None => e.message.as_str(),
    };
    let mut body = serde_json::json!({
        "error": format!("{} Error: {message}", e.kind.name()),
        "kind": e.kind.name(),
        "message": message,
    });
    if let Some(l) = &located {
        body["line"] = l.line.into();
        body["column"] = l.column.into();
        body["position"] = l.offset.into();
        body["length"] = l.length.into();
    }
    let status = if e.kind == pintaildb::ErrorKind::Interrupt {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    let mut response = (status, Json(body)).into_response();
    // an interrupted query is an answer, not a failure of the request: the page tells them apart by this header
    response
        .headers_mut()
        .insert("x-sql-error", HeaderValue::from_static("true"));
    response
}

/// A file of the web app; a path with no file extension is a page of the app and gets `index.html`.
async fn asset(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    let found = assets::ASSETS.iter().find(|(name, _, _)| *name == path).or_else(|| {
        let last = path.rsplit('/').next().unwrap_or("");
        if last.contains('.') {
            None
        } else {
            assets::ASSETS.iter().find(|(name, _, _)| *name == "index.html")
        }
    });
    let Some((name, mime, bytes)) = found else {
        return error(StatusCode::NOT_FOUND, "no such file");
    };
    // Vite names the files under assets/ by their content hash, so they never change; the page itself may
    let cache = if name.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    ([(header::CONTENT_TYPE, *mime), (header::CACHE_CONTROL, cache)], *bytes).into_response()
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(serde_json::json!({ "error": message }))).into_response()
}

/// 24 random bytes as hex.
fn new_token() -> Option<String> {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 24];
    ring::rand::SystemRandom::new().fill(&mut bytes).ok()?;
    Some(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn open_browser(url: &str) -> std::io::Result<()> {
    let mut command = if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else if cfg!(target_os = "windows") {
        let mut command = std::process::Command::new("cmd");
        command.args(["/C", "start", ""]);
        command
    } else {
        std::process::Command::new("xdg-open")
    };
    command
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|mut opener| {
            // waited for, so a long-lived program isn't left with the ended process
            std::thread::spawn(move || opener.wait());
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_48_hex_digits_and_differ() {
        let (a, b) = (new_token().unwrap(), new_token().unwrap());
        assert_eq!(a.len(), 48);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn only_the_exact_bearer_token_passes() {
        let mut headers = HeaderMap::new();
        assert!(!has_token(&headers, "abc"));
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer abd"));
        assert!(!has_token(&headers, "abc"));
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer abcd"));
        assert!(!has_token(&headers, "abc"));
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("abc"));
        assert!(!has_token(&headers, "abc"));
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer abc"));
        assert!(has_token(&headers, "abc"));
    }
}
