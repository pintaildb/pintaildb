//! The notebook served in the background of another program, on threads of its own: what the Python package's
//! `notebook` starts. `pintaildb notebook` itself serves in the foreground, until a signal stops it ([`crate::main`]).

use crate::{App, Startup, idle, listen, new_token, open_browser, open_database, serve, shown_name, state};
use pintaildb::{Database, Error, ErrorKind};
use std::future::Future;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

/// How long stopping waits for the requests still running, and then for the threads they run on.
pub(crate) const STOP_WAIT: Duration = Duration::from_secs(5);
/// How often stopping interrupts the kernel, in case a query had not begun when the last interrupt came.
const INTERRUPT_EVERY: Duration = Duration::from_millis(50);

/// Whether the server has ended, and what rings when it has.
#[derive(Default)]
struct Ended {
    ended: Mutex<bool>,
    rings: Condvar,
}

/// Says the server has ended when its thread does, however it does.
struct EndsWith(Arc<Ended>);

impl Drop for EndsWith {
    fn drop(&mut self) {
        *self.0.ended.lock().unwrap_or_else(|p| p.into_inner()) = true;
        self.0.rings.notify_all();
    }
}

/// A notebook being served. It goes on until [`Server::stop`], the page's own Stop, the time it stops after with nobody
/// using it, or the end of the process; dropping this doesn't stop it.
pub struct Server {
    url: String,
    name: String,
    stop: Arc<Notify>,
    ended: Arc<Ended>,
}

impl Server {
    /// Opens what `files` name, as `pintaildb notebook FILES` does, and serves it. With `no_stop` the page can't stop
    /// it; with `stop_after` it stops when nobody has used it for that long. `listen` is the address to listen on:
    /// [`crate::LOCAL`], or one that other computers reach.
    pub fn open(
        files: &[PathBuf],
        dir: Option<&Path>,
        read_only: bool,
        listen: IpAddr,
        port: u16,
        no_stop: bool,
        stop_after: Option<Duration>,
    ) -> pintaildb::Result<Server> {
        let startup = Startup::of(files, dir, None).map_err(invalid)?;
        let database = open_database(startup.database.as_deref(), read_only)?;
        Self::start(Arc::new(database), &startup, listen, port, no_stop, stop_after)
    }

    /// Serves `database`, which the program has open, with `notebook` shown first. The notebook runs on connections
    /// of its own, and keeps the database open until it stops. The rest is as for [`Server::open`].
    pub fn on(
        database: Arc<Database>,
        notebook: Option<PathBuf>,
        dir: Option<&Path>,
        listen: IpAddr,
        port: u16,
        no_stop: bool,
        stop_after: Option<Duration>,
    ) -> pintaildb::Result<Server> {
        let startup = Startup::of(notebook.as_slice(), dir, Some(&database)).map_err(invalid)?;
        Self::start(database, &startup, listen, port, no_stop, stop_after)
    }

    fn start(
        database: Arc<Database>,
        startup: &Startup,
        ip: IpAddr,
        port: u16,
        no_stop: bool,
        stop_after: Option<Duration>,
    ) -> pintaildb::Result<Server> {
        let token = new_token().ok_or_else(|| Error::new(ErrorKind::Io, "the system's random source failed"))?;
        let name = shown_name(&database);
        let app = App::new(database, name.clone(), token)?
            .with_notebooks(&startup.folder, startup.notebook.clone())
            .map_err(io)?
            .with_state(state::default_dir())
            .with_stop_after(stop_after);
        let stop = Arc::new(Notify::new());
        let app = Arc::new(if no_stop { app } else { app.with_stop(stop.clone()) });
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("pintaildb-notebook")
            .enable_all()
            .build()
            .map_err(io)?;
        let listener = runtime.block_on(listen(ip, port)).map_err(io)?;
        let url = app.urls(listener.local_addr().map_err(io)?).swap_remove(0);
        let unused = idle::unused(app.clone());
        let ended = Arc::new(Ended::default());
        let (stopped, ends) = (stop.clone(), EndsWith(ended.clone()));
        std::thread::Builder::new()
            .name("pintaildb-notebook-server".into())
            .spawn(move || {
                // dropped last, when the database is let go of
                let _ends = ends;
                // when it fails, there is nobody to tell: `wait` says it has ended
                let _ = runtime.block_on(serve_until(app, listener, async move {
                    tokio::select! {
                        _ = stopped.notified() => {}
                        _ = unused => {}
                    }
                }));
                runtime.shutdown_timeout(STOP_WAIT);
            })
            .map_err(io)?;
        Ok(Server { url, name, stop, ended })
    }

    /// The address to open in a browser, with the token the page needs.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The database's name, as the page shows it.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Opens the page in the user's browser.
    pub fn open_browser(&self) -> std::io::Result<()> {
        open_browser(&self.url)
    }

    /// Asks the server to stop, its running queries too; [`Server::wait`] says when it has.
    pub fn stop(&self) {
        self.stop.notify_one();
    }

    /// Waits up to `time` for the server to end; whether it has. Then it has let go of the database,
    /// unless a request outlasted [`STOP_WAIT`].
    pub fn wait(&self, time: Duration) -> bool {
        let ended = self.ended.ended.lock().unwrap_or_else(|p| p.into_inner());
        let (ended, _) = self
            .ended
            .rings
            .wait_timeout_while(ended, time, |ended| !*ended)
            .unwrap_or_else(|p| p.into_inner());
        *ended
    }
}

/// Serves `app` until `stop` completes, and then until its requests have ended or [`STOP_WAIT`] has passed, its queries
/// interrupted.
pub(crate) async fn serve_until(
    app: Arc<App>,
    listener: tokio::net::TcpListener,
    stop: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let stopping = Arc::new(Notify::new());
    let shutdown = {
        let (app, stopping) = (app.clone(), stopping.clone());
        async move {
            stop.await;
            app.kernel.stop();
            stopping.notify_one();
        }
    };
    let too_long = {
        let app = app.clone();
        async move {
            stopping.notified().await;
            let until = tokio::time::Instant::now() + STOP_WAIT;
            while tokio::time::Instant::now() < until {
                app.kernel.stop();
                tokio::time::sleep(INTERRUPT_EVERY).await;
            }
        }
    };
    tokio::select! {
        served = serve(app, listener, shutdown) => served,
        _ = too_long => Ok(()),
    }
}

fn io(error: std::io::Error) -> Error {
    Error::new(ErrorKind::Io, error.to_string())
}

fn invalid(message: String) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}
