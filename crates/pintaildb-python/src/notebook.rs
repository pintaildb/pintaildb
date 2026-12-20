//! The notebook web app from Python: `pintaildb.notebook(...)` and `Connection.notebook(...)` serve it in the
//! background ([`PyNotebook`]), and `python -m pintaildb notebook` runs the shell's command ([`notebook_main`]).

use crate::{SIGNAL_POLL, error};
use pintaildb::{Error, ErrorKind};
use pintaildb_notebook::idle;
use pintaildb_notebook::server::Server;
use pyo3::exceptions::PyKeyboardInterrupt;
use pyo3::prelude::*;
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

/// A notebook being served on this machine. It goes on until `stop()`, the page's own Stop or the end of the
/// program, also when nothing refers to this object any more.
#[pyclass(frozen, module = "pintaildb", name = "Notebook")]
pub struct PyNotebook {
    server: Server,
}

/// What [`Server`] started as a Python object, with its page open in the browser if asked for.
pub fn started(py: Python<'_>, server: pintaildb::Result<Server>, open_browser: bool) -> PyResult<Py<PyNotebook>> {
    let server = server.map_err(|e| error::engine(py, &e, None))?;
    let url = server.url().to_string();
    let opened = !open_browser || server.open_browser().is_ok();
    let notebook = Py::new(py, PyNotebook { server })?;
    // at the program's end its queries stop, and the database file is closed as it should be
    py.import("atexit")?
        .call_method1("register", (notebook.getattr(py, "stop")?,))?;
    if !opened {
        let message = std::ffi::CString::new(format!("Couldn't open a browser; open {url}"))?;
        PyErr::warn(py, &py.get_type::<pyo3::exceptions::PyRuntimeWarning>(), &message, 1)?;
    }
    Ok(notebook)
}

impl PyNotebook {
    /// Waits for the server to end without the GIL, letting Python's signal handlers run.
    fn until_ended(&self, py: Python<'_>) -> PyResult<()> {
        while !py.detach(|| self.server.wait(SIGNAL_POLL)) {
            py.check_signals()?;
        }
        Ok(())
    }
}

#[pymethods]
impl PyNotebook {
    /// The address of the page. It carries the token that lets a browser in.
    #[getter]
    fn url(&self) -> &str {
        self.server.url()
    }

    /// Whether the notebook is still being served.
    #[getter]
    fn running(&self) -> bool {
        !self.server.wait(Duration::ZERO)
    }

    /// Stops the notebook and the queries it runs. Stopping twice does nothing.
    fn stop(&self, py: Python<'_>) -> PyResult<()> {
        self.server.stop();
        self.until_ended(py)
    }

    /// Waits until the notebook is stopped, by `stop()` from another thread, from its page, by the time
    /// given as `stop_after`, or by Ctrl+C, which stops it.
    fn wait(&self, py: Python<'_>) -> PyResult<()> {
        match self.until_ended(py) {
            Err(signal) if signal.is_instance_of::<PyKeyboardInterrupt>(py) => self.stop(py),
            ended => ended,
        }
    }

    fn __enter__(slf: Py<Self>) -> Py<Self> {
        slf
    }

    #[pyo3(signature = (*_exc))]
    fn __exit__(&self, py: Python<'_>, _exc: &Bound<'_, pyo3::types::PyTuple>) -> PyResult<()> {
        self.stop(py)
    }

    fn __repr__(&self) -> String {
        if self.running() {
            format!("<pintaildb.Notebook on {}: {}>", self.server.name(), self.server.url())
        } else {
            format!("<pintaildb.Notebook on {}: stopped>", self.server.name())
        }
    }
}

/// Reads `stop_after`, a time as the command's `--stop-after` takes it.
pub(crate) fn stop_after(text: Option<&str>) -> pintaildb::Result<Option<Duration>> {
    text.map(idle::parse)
        .transpose()
        .map_err(|why| Error::new(ErrorKind::InvalidInput, format!("stop_after: {why}")))
}

/// Reads `listen`, the address to listen on; without one, only this computer reaches the notebook.
pub(crate) fn listen(text: Option<&str>) -> pintaildb::Result<IpAddr> {
    text.map_or(Ok(pintaildb_notebook::LOCAL), |text| {
        text.parse().map_err(|_| {
            let why = format!("listen: '{text}' is not an IP address, as 10.0.0.2 or 0.0.0.0");
            Error::new(ErrorKind::InvalidInput, why)
        })
    })
}

/// Opens `files` (a database, a notebook, or both) as `pintaildb notebook FILES` does, and serves them.
#[pyfunction]
#[pyo3(signature = (files, dir, port, open_browser, read_only, no_stop, stop_after, listen))]
#[allow(clippy::too_many_arguments)] // as `pintaildb.notebook` passes them
pub fn open_notebook(
    py: Python<'_>,
    files: Vec<PathBuf>,
    dir: Option<PathBuf>,
    port: u16,
    open_browser: bool,
    read_only: bool,
    no_stop: bool,
    stop_after: Option<String>,
    listen: Option<String>,
) -> PyResult<Py<PyNotebook>> {
    let server = self::stop_after(stop_after.as_deref()).and_then(|after| {
        let ip = self::listen(listen.as_deref())?;
        py.detach(|| Server::open(&files, dir.as_deref(), read_only, ip, port, no_stop, after))
    });
    started(py, server, open_browser)
}

/// Runs the command `pintaildb notebook` with `args`, the program's name first, until it ends; its exit code.
#[pyfunction]
pub fn notebook_main(py: Python<'_>, args: Vec<String>) -> i32 {
    py.detach(|| pintaildb_notebook::main(args))
}
