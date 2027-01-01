//! `pintaildb._pintaildb`: the native part of the `pintaildb` Python package (`docs/PYTHON_PACKAGE_DESIGN.md`).
//! A DB-API 2.0 connection over the public `pintaildb` API. The package's Python layer (`python/pintaildb`) defines
//! the exceptions and `connect`'s documentation, and re-exports what is here.

mod arrow_io;
mod convert;
mod error;
mod frame;
mod notebook;
mod params;
mod pytypes;
mod relation;
mod scan;
mod stream;
mod udf;
mod writers;

use arrow_io::ScanState;
use pintaildb::arrow::datatypes::SchemaRef;
use pintaildb::arrow::record_batch::RecordBatch;
use pintaildb::{Database, ErrorKind, LogicalType, QueryResult, Value};
use pintaildb_notebook::server::Server;
use pyo3::prelude::*;
use pyo3::types::{PyCapsule, PyDict, PyList, PyTuple};
use pyo3_arrow::{PyRecordBatchReader, PyTable};
use pytypes::PyTypes;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// Python objects a query reads, by lowercase name.
pub(crate) type Objects = HashMap<String, Py<PyAny>>;

/// Rows per record batch of a fetched result.
const BATCH_ROWS: usize = 2048;

/// The rows of the last statement a connection ran, and how far fetching has got: all of them (a relation's, or
/// those of `executemany`), or those received so far of a result still streaming ([`stream`]).
struct ResultSet {
    names: Vec<String>,
    types: Vec<LogicalType>,
    schema: SchemaRef,
    /// batches not fetched yet; `row` rows of the first are fetched already
    batches: VecDeque<RecordBatch>,
    row: usize,
    /// where the rest comes from, while the query streams it
    channel: Option<Arc<stream::Channel>>,
    /// stops the streaming query on Ctrl-C while a fetch waits for it
    interrupt: Option<pintaildb::InterruptHandle>,
    /// the statement, for its errors
    sql: String,
    /// the error the query failed with after its rows so far were read in ([`Self::drain`]), raised once they are
    /// fetched
    failed: Option<pintaildb::Error>,
    /// the session's `TimeZone` when the statement ran, which TIMESTAMP WITH TIME ZONE values are given in
    time_zone: Option<String>,
}

/// The connection's `TimeZone` (there with ICU, which [`connect`] loads).
pub(crate) fn time_zone(connection: &pintaildb::Connection) -> Option<String> {
    connection.setting("TimeZone")?.try_to_string().ok()
}

impl ResultSet {
    fn new(result: &QueryResult, time_zone: Option<String>) -> pintaildb::Result<Self> {
        Ok(Self {
            time_zone,
            names: result.names.clone(),
            types: result.types.clone(),
            schema: Arc::new(pintaildb::arrow_schema_of(&result.names, &result.types)),
            batches: pintaildb::record_batches(result, BATCH_ROWS)?.into(),
            row: 0,
            channel: None,
            interrupt: None,
            sql: String::new(),
            failed: None,
        })
    }

    /// Reads in the rest of a streaming result, so its query is done and lets go of the connection: what the
    /// connection does next can't end it early. An error of the query is kept for the fetch that reaches it.
    fn drain(&mut self, py: Python<'_>) -> PyResult<()> {
        let Some(channel) = self.channel.clone() else {
            return Ok(());
        };
        loop {
            match py.detach(|| channel.receive(SIGNAL_POLL)) {
                stream::Received::Waiting => {
                    if let Err(signal) = py.check_signals() {
                        channel.close();
                        if let Some(interrupt) = &self.interrupt {
                            interrupt.interrupt();
                        }
                        self.channel = None;
                        return Err(signal);
                    }
                }
                stream::Received::Message(stream::Message::Batch(batch)) => self.batches.push_back(batch),
                stream::Received::Message(stream::Message::Columns(..)) => {}
                stream::Received::Message(stream::Message::Error(e)) => {
                    self.failed = Some(e);
                    self.channel = None;
                    return Ok(());
                }
                stream::Received::Done | stream::Received::Closed => {
                    self.channel = None;
                    return Ok(());
                }
            }
        }
    }

    /// The batch to fetch from next, waiting for the query when it streams; `None` at the end. A wait lets go of
    /// the GIL and looks for Ctrl-C, which stops the query and raises `KeyboardInterrupt`.
    fn front(&mut self, py: Python<'_>) -> PyResult<Option<&RecordBatch>> {
        while self.batches.is_empty() {
            let Some(channel) = self.channel.clone() else {
                if let Some(e) = self.failed.take() {
                    return Err(error::engine(py, &e, Some(&self.sql)));
                }
                return Ok(None);
            };
            let received = py.detach(|| channel.receive(SIGNAL_POLL));
            match received {
                stream::Received::Waiting => {
                    if let Err(signal) = py.check_signals() {
                        channel.close();
                        if let Some(interrupt) = &self.interrupt {
                            interrupt.interrupt();
                        }
                        self.channel = None;
                        return Err(signal);
                    }
                }
                stream::Received::Message(stream::Message::Batch(batch)) => self.batches.push_back(batch),
                stream::Received::Message(stream::Message::Columns(..)) => {}
                stream::Received::Message(stream::Message::Error(e)) => {
                    self.channel = None;
                    return Err(error::engine(py, &e, Some(&self.sql)));
                }
                stream::Received::Closed => {
                    self.channel = None;
                    return Err(error::engine(py, &stream::closed_error(), None));
                }
                stream::Received::Done => self.channel = None,
            }
        }
        Ok(self.batches.front())
    }

    /// Up to `limit` more rows as tuples, a column of a batch at a time.
    fn fetch(&mut self, t: &PyTypes<'_>, limit: usize) -> PyResult<Vec<Py<PyAny>>> {
        let zoned = t.in_zone(self.time_zone.as_deref())?;
        let t = &zoned;
        let mut rows = Vec::new();
        while rows.len() < limit {
            let row = self.row;
            let Some(batch) = self.front(t.py)? else { break };
            let take = (batch.num_rows() - row).min(limit - rows.len());
            let part = batch.slice(row, take);
            let ended = row + take == batch.num_rows();
            let columns = part
                .columns()
                .iter()
                .zip(&self.types)
                .map(|(array, ty)| convert::column(t, ty, array.as_ref()))
                .collect::<PyResult<Vec<_>>>()?;
            let mut columns: Vec<_> = columns.into_iter().map(Vec::into_iter).collect();
            for _ in 0..take {
                let row = columns.iter_mut().map(|c| c.next().expect("a value per row"));
                rows.push(PyTuple::new(t.py, row)?.into_any().unbind());
            }
            self.row += take;
            if ended {
                self.batches.pop_front();
                self.row = 0;
            }
        }
        Ok(rows)
    }

    /// The batches not fetched yet, the first without the rows fetched of it.
    fn unfetched(&mut self) -> VecDeque<RecordBatch> {
        let mut batches = std::mem::take(&mut self.batches);
        if let Some(first) = batches.front_mut() {
            *first = first.slice(self.row, first.num_rows() - self.row);
        }
        self.row = 0;
        batches
    }

    /// The rows not fetched yet, as record batches of their schema, waiting for a streaming query to give them all;
    /// fetching then has nothing left.
    fn take_remaining(&mut self, py: Python<'_>) -> PyResult<(SchemaRef, Vec<RecordBatch>)> {
        let mut remaining = Vec::new();
        while self.front(py)?.is_some() {
            remaining.extend(self.unfetched());
        }
        Ok((self.schema.clone(), remaining))
    }

    /// A reader of the rows not fetched yet, in batches of `rows` rows, which reads a streaming query's as it gives
    /// them; fetching then has nothing left.
    fn take_reader(&mut self, rows: usize) -> stream::StreamReader {
        stream::StreamReader {
            schema: self.schema.clone(),
            pending: self.unfetched(),
            channel: self.channel.take(),
            rows: rows.max(1),
        }
    }
}

/// Rows per record batch of `fetch_record_batch` and the Arrow stream, by default (as in the C++ baseline).
pub(crate) const ARROW_BATCH_ROWS: usize = 1_000_000;

/// A connection to a PintailDB database, which is also its own DB-API cursor: `execute` runs a statement on it, and
/// `fetchone` / `fetchmany` / `fetchall` give the rows of the last one.
#[pyclass(frozen, module = "pintaildb", name = "Connection")]
pub struct PyConnection {
    /// `None` once closed: the database closes (writing its checkpoint) when its last connection does, not when
    /// Python gets round to the connection object, so the file can be opened again with other options
    database: Mutex<Option<Arc<Database>>>,
    /// `None` once closed; shared with the thread of a streaming query, which holds it while the query runs
    connection: Arc<Mutex<Option<pintaildb::Connection>>>,
    closed: std::sync::atomic::AtomicBool,
    result: Mutex<Option<ResultSet>>,
    /// the query whose result streams, while its thread is there to join
    stream: Mutex<Option<stream::ActiveStream>>,
    arraysize: AtomicUsize,
    /// what the connection's replacement scan reads Python objects from
    scans: Arc<ScanState>,
    /// stops the query running on the connection (Ctrl-C, `interrupt()`)
    interrupt: pintaildb::InterruptHandle,
}

/// How often a thread waiting for a query looks for Ctrl-C.
const SIGNAL_POLL: std::time::Duration = std::time::Duration::from_millis(50);

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What a statement is run with: no parameters, parameters in order, or by name.
enum Parameters {
    None,
    Positional(Vec<Value>),
    Named(HashMap<String, Value>),
}

impl Parameters {
    fn from_py(t: &PyTypes<'_>, parameters: Option<&Bound<'_, PyAny>>) -> PyResult<Self> {
        let Some(parameters) = parameters.filter(|p| !p.is_none()) else {
            return Ok(Self::None);
        };
        if let Ok(dict) = parameters.cast::<PyDict>() {
            let mut named = HashMap::with_capacity(dict.len());
            let mut spelled: HashMap<String, String> = HashMap::with_capacity(dict.len());
            for (key, value) in dict.iter() {
                let name: String = key.extract()?;
                let folded = name.to_lowercase();
                if let Some(other) = spelled.insert(folded.clone(), name.clone()) {
                    return Err(error::raise(
                        t.py,
                        "InvalidInputException",
                        format!(
                            "The parameters {other} and {name} differ only in case, and parameter names ignore case"
                        ),
                    ));
                }
                named.insert(folded, params::to_value(t, &value)?);
            }
            return Ok(Self::Named(named));
        }
        if parameters.is_instance_of::<pyo3::types::PyString>() {
            return Err(error::programming(
                t.py,
                "parameters must be a sequence or a dict, not a string",
            ));
        }
        let values = parameters
            .try_iter()?
            .map(|item| params::to_value(t, &item?))
            .collect::<PyResult<Vec<_>>>()?;
        Ok(Self::Positional(values))
    }
}

impl PyConnection {
    /// The connection's database, or the error of a closed connection.
    fn database(&self, py: Python<'_>) -> PyResult<Arc<Database>> {
        match &*lock(&self.database) {
            Some(database) if !self.closed.load(Ordering::Relaxed) => Ok(database.clone()),
            _ => Err(error::closed(py)),
        }
    }

    fn new(database: Arc<Database>, mut connection: pintaildb::Connection) -> Self {
        let scans = Arc::new(ScanState::new(Arc::downgrade(&database)));
        let scan = scans.clone();
        connection.add_replacement(move |name| scan.scan(name));
        let interrupt = connection.interrupt_handle();
        Self {
            interrupt,
            database: Mutex::new(Some(database)),
            connection: Arc::new(Mutex::new(Some(connection))),
            closed: Default::default(),
            result: Mutex::new(None),
            stream: Mutex::new(None),
            arraysize: AtomicUsize::new(1),
            scans,
        }
    }

    /// Runs `work` on the engine's connection without the GIL. While it runs, the replacement scan can read
    /// `objects` (a relation's), then the variables of the Python code that called into the connection. Gives
    /// back, with the outcome, the objects the scan found in those variables.
    pub(crate) fn engine<T: Send>(
        &self,
        py: Python<'_>,
        objects: Option<&HashMap<String, Py<PyAny>>>,
        work: impl FnOnce(&mut pintaildb::Connection) -> pintaildb::Result<T> + Send,
    ) -> PyResult<(pintaildb::Result<T>, Objects)> {
        // a result still streaming holds the connection: it is read in first, for it to be there to fetch after
        self.settle_stream(py)?;
        self.begin_scans(py, objects);
        let (outcome, signal) = self.run_interruptibly(py, work);
        let captured = self.end_scans();
        if let Some(signal) = signal {
            return Err(signal);
        }
        match outcome {
            Some(outcome) => Ok((outcome, captured)),
            None => Err(error::closed(py)),
        }
    }

    /// Lets the replacement scan read `objects` (a relation's), then the variables of the Python code that called
    /// into the connection, while a statement binds.
    fn begin_scans(&self, py: Python<'_>, objects: Option<&HashMap<String, Py<PyAny>>>) {
        // a call from Rust code pushes no frame: frame 0 is the caller's
        let frame = py
            .import("sys")
            .and_then(|sys| sys.call_method1("_getframe", (0,)))
            .ok()
            .map(Bound::unbind);
        *lock(&self.scans.frame) = frame;
        *lock(&self.scans.scoped) = objects
            .map(|objects| objects.iter().map(|(k, v)| (k.clone(), v.clone_ref(py))).collect())
            .unwrap_or_default();
        *lock(&self.scans.captured) = Some(HashMap::new());
    }

    /// Ends what [`Self::begin_scans`] began; gives the objects the scan found in the caller's variables.
    fn end_scans(&self) -> Objects {
        let frame = lock(&self.scans.frame).take();
        let scoped = std::mem::take(&mut *lock(&self.scans.scoped));
        let captured = lock(&self.scans.captured).take().unwrap_or_default();
        scan::release(std::mem::take(&mut *lock(&self.scans.issued)));
        drop((frame, scoped));
        captured
    }

    /// Stops the query of a result that is still streaming, if there is one, and waits for its thread, which then
    /// lets go of the connection. A result read to its end is not affected; one that wasn't raises on its next fetch.
    fn stop_stream(&self, py: Python<'_>) {
        let active = lock(&self.stream).take();
        if let Some(active) = active {
            active.stop(py);
            // a Ctrl-C while fetching interrupted it
            self.interrupt.clear();
        }
    }

    /// Reads in the rest of the result still streaming, if there is one, and lets its thread go: anything the
    /// connection runs but a new `execute` (which drops the result) leaves the result to fetch. A result a record
    /// batch reader took is the reader's, and closes.
    fn settle_stream(&self, py: Python<'_>) -> PyResult<()> {
        if lock(&self.stream).is_none() {
            return Ok(());
        }
        let result = lock(&self.result).take();
        let mut drained = Ok(());
        if let Some(mut result) = result {
            drained = result.drain(py);
            let mut slot = lock(&self.result);
            if slot.is_none() {
                *slot = Some(result);
            }
        }
        self.stop_stream(py);
        drained
    }

    /// Runs `sql` on a thread of its own and keeps its result, which streams: as in C++ (`PendingQueryResult` run to
    /// `IsResultReady`), this returns once the first chunk of rows is there, or the query is done, or it failed, and
    /// the rest come as they are fetched. So a short query's errors are those of `execute`, and only a result too
    /// large to buffer raises from a later fetch.
    fn run_streaming(&self, py: Python<'_>, sql: &str, run: stream::Run) -> PyResult<()> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(error::closed(py));
        }
        self.stop_stream(py);
        *lock(&self.result) = None;
        // the connection is free: no stream holds it now
        let zone = lock(&self.connection).as_ref().and_then(time_zone);
        self.begin_scans(py, None);
        let active = stream::start(self.connection.clone(), run);
        let channel = active.channel.clone();
        *lock(&self.stream) = Some(active);
        // wait for the columns and the first rows; the replacement scan reads Python objects while the statement
        // binds, which is before
        let mut signal = None;
        let mut columns = None;
        let mut first = VecDeque::new();
        let mut streaming = true;
        let failed = loop {
            match py.detach(|| channel.receive(SIGNAL_POLL)) {
                stream::Received::Waiting => {
                    if signal.is_none()
                        && let Err(e) = py.check_signals()
                    {
                        self.interrupt.interrupt();
                        signal = Some(e);
                    }
                }
                stream::Received::Message(stream::Message::Columns(names, types, schema)) => {
                    columns = Some((names, types, schema));
                }
                stream::Received::Message(stream::Message::Batch(batch)) => {
                    first.push_back(batch);
                    break None;
                }
                stream::Received::Message(stream::Message::Error(e)) => break Some(e),
                stream::Received::Done | stream::Received::Closed => {
                    streaming = false;
                    break None;
                }
            }
        };
        self.end_scans();
        if let Some(signal) = signal {
            self.stop_stream(py);
            return Err(signal);
        }
        if let Some(e) = failed {
            self.stop_stream(py);
            return Err(error::engine(py, &e, Some(sql)));
        }
        if !streaming {
            // done already: its thread is let go of now, not at the next statement
            self.stop_stream(py);
        }
        // a statement without a result has no columns
        if let Some((names, types, schema)) = columns {
            *lock(&self.result) = Some(ResultSet {
                names,
                types,
                schema,
                batches: first,
                row: 0,
                channel: streaming.then_some(channel),
                interrupt: Some(self.interrupt.clone()),
                sql: sql.to_string(),
                failed: None,
                time_zone: zone,
            });
        }
        Ok(())
    }

    /// Runs `work` on a thread of its own while this one, without the GIL, waits for it, looking for Python
    /// signals (Ctrl-C) every [`SIGNAL_POLL`]. A signal's handler raising (`KeyboardInterrupt`) interrupts the
    /// query; once it has stopped, that exception is given back with the outcome.
    fn run_interruptibly<T: Send>(
        &self,
        py: Python<'_>,
        work: impl FnOnce(&mut pintaildb::Connection) -> pintaildb::Result<T> + Send,
    ) -> (Option<pintaildb::Result<T>>, Option<PyErr>) {
        let (done, finished) = std::sync::mpsc::channel::<()>();
        // a receiver can't be shared, so the waits borrow it through a lock
        let finished = Mutex::new(finished);
        let mut signal = None;
        let outcome = std::thread::scope(|scope| {
            let worker = scope.spawn(move || {
                let mut guard = lock(&self.connection);
                let outcome = guard.as_mut().map(work);
                drop(guard);
                let _ = done.send(());
                outcome
            });
            loop {
                let ended = py.detach(|| lock(&finished).recv_timeout(SIGNAL_POLL).is_ok());
                if ended || worker.is_finished() {
                    break;
                }
                if signal.is_none()
                    && let Err(e) = py.check_signals()
                {
                    self.interrupt.interrupt();
                    signal = Some(e);
                }
            }
            match worker.join() {
                Ok(outcome) => outcome,
                Err(panic) => std::panic::resume_unwind(panic),
            }
        });
        if signal.is_some() {
            self.interrupt.clear();
        }
        (outcome, signal)
    }

    /// Runs `sql` with `parameters`, and keeps its result for fetching.
    fn run(&self, py: Python<'_>, sql: &str, parameters: Parameters) -> PyResult<()> {
        match parameters {
            Parameters::None => self.run_streaming(py, sql, stream::Run::Sql(sql.to_string())),
            Parameters::Positional(values) => {
                self.run_streaming(py, sql, stream::Run::Prepared(sql.to_string(), values))
            }
            // the engine streams prepared statements with values by position only
            Parameters::Named(_) => self.run_many(py, sql, vec![parameters]),
        }?;
        self.warn(py)
    }

    /// Raises what the database warns of since the last time as `RuntimeWarning`s.
    fn warn(&self, py: Python<'_>) -> PyResult<()> {
        let warnings = lock(&self.database)
            .as_ref()
            .map(|database| database.take_warnings())
            .unwrap_or_default();
        for warning in warnings {
            let message = std::ffi::CString::new(warning.replace('\0', ""))?;
            PyErr::warn(py, &py.get_type::<pyo3::exceptions::PyRuntimeWarning>(), &message, 1)?;
        }
        Ok(())
    }

    /// Runs `sql` with each of `parameters` in turn (prepared once), and keeps the last result for fetching.
    fn run_many(&self, py: Python<'_>, sql: &str, parameters: Vec<Parameters>) -> PyResult<()> {
        let (outcome, _) = self.engine(py, None, |connection| {
            let mut statement = None;
            let mut last = None;
            for parameters in parameters {
                let result = match parameters {
                    Parameters::None => connection.query(sql)?,
                    Parameters::Positional(values) => {
                        let statement = match &statement {
                            Some(statement) => statement,
                            None => statement.insert(connection.prepare(sql)?),
                        };
                        connection.execute(statement, &values)?
                    }
                    Parameters::Named(values) => {
                        let statement = match &statement {
                            Some(statement) => statement,
                            None => statement.insert(connection.prepare(sql)?),
                        };
                        connection.execute_named(statement, values)?
                    }
                };
                last = Some(result);
            }
            last.map(|result| ResultSet::new(&result, time_zone(connection)))
                .transpose()
        })?;
        match outcome {
            Err(e) => {
                *lock(&self.result) = None;
                Err(error::engine(py, &e, Some(sql)))
            }
            Ok(result) => {
                *lock(&self.result) = result;
                Ok(())
            }
        }
    }

    /// Runs `sql`, which takes no parameters, and drops its result; an error of kind `quiet` is not one.
    fn run_ignoring(&self, py: Python<'_>, sql: &str, quiet: Option<ErrorKind>) -> PyResult<()> {
        let (outcome, _) = self.engine(py, None, |connection| connection.query(sql).map(drop))?;
        match outcome {
            Err(e) if Some(e.kind) == quiet => Ok(()),
            Err(e) => Err(error::engine(py, &e, Some(sql))),
            Ok(()) => self.warn(py),
        }
    }

    /// The rows the last statement left to fetch, as Arrow record batches of `rows` rows.
    fn take_arrow(&self, py: Python<'_>, rows: usize) -> PyResult<(SchemaRef, Vec<RecordBatch>)> {
        let (schema, batches) = self.with_result(py, |result| result.take_remaining(py))?;
        let batches = py
            .detach(|| arrow_io::rechunk(&schema, batches, rows))
            .map_err(|e| error::raise(py, "InvalidInputException", e.to_string()))?;
        Ok((schema, batches))
    }

    fn fetch(&self, py: Python<'_>, limit: usize) -> PyResult<Vec<Py<PyAny>>> {
        let t = PyTypes::new(py)?;
        self.with_result(py, |result| result.fetch(&t, limit))
    }

    /// A reader of the rows the last statement left to fetch, in batches of `rows` rows, which reads a streaming
    /// result as its query gives it.
    fn take_reader(&self, py: Python<'_>, rows: usize) -> PyResult<stream::StreamReader> {
        self.with_result(py, |result| Ok(result.take_reader(rows)))
    }

    /// Runs `work` on the result of the last statement. The result is out of its lock meanwhile, as fetching from a
    /// streaming result waits without the GIL, and then goes back, unless a statement run meanwhile has its own.
    fn with_result<T>(&self, py: Python<'_>, work: impl FnOnce(&mut ResultSet) -> PyResult<T>) -> PyResult<T> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(error::closed(py));
        }
        let mut result = lock(&self.result)
            .take()
            .ok_or_else(|| error::programming(py, "No open result set: run a statement with execute() first"))?;
        let outcome = work(&mut result);
        let mut slot = lock(&self.result);
        if slot.is_none() {
            *slot = Some(result);
        }
        outcome
    }
}

impl PyConnection {
    /// A relation of the table function `function` over `paths` with `options` (`name := value`).
    fn read_file(
        slf: &Bound<'_, Self>,
        function: &str,
        paths: &Bound<'_, PyAny>,
        options: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<relation::PyRelation> {
        let mut arguments = vec![sql_literal(paths)?];
        if let Some(options) = options {
            for (name, value) in options.iter() {
                let name: String = name.extract()?;
                arguments.push(format!("{} := {}", name, sql_literal(&value)?));
            }
        }
        let relation = pintaildb::Relation::from_sql(format!("SELECT * FROM {function}({})", arguments.join(", ")));
        relation::bind(
            slf.py(),
            slf,
            relation,
            relation::unnamed(),
            HashMap::new(),
            Default::default(),
        )
    }
}

/// A Python value as a SQL literal: a string, number, boolean or `None`, or a list or dict of them.
pub(crate) fn sql_literal(value: &Bound<'_, PyAny>) -> PyResult<String> {
    use pyo3::types::{PyBool, PyFloat, PyInt, PyString};
    if value.is_none() {
        return Ok("NULL".to_owned());
    }
    if value.is_instance_of::<PyBool>() {
        return Ok(value.extract::<bool>()?.to_string());
    }
    if value.is_instance_of::<PyInt>() || value.is_instance_of::<PyFloat>() {
        return value.str()?.extract();
    }
    if value.is_instance_of::<PyString>() {
        let text: String = value.extract()?;
        return Ok(format!("'{}'", text.replace('\'', "''")));
    }
    if let Ok(dict) = value.cast::<PyDict>() {
        let fields = dict
            .iter()
            .map(|(k, v)| {
                let key: String = k.str()?.extract()?;
                Ok(format!("'{}': {}", key.replace('\'', "''"), sql_literal(&v)?))
            })
            .collect::<PyResult<Vec<_>>>()?;
        return Ok(format!("{{{}}}", fields.join(", ")));
    }
    if value.is_instance_of::<PyList>() || value.is_instance_of::<PyTuple>() {
        let items = value
            .try_iter()?
            .map(|item| sql_literal(&item?))
            .collect::<PyResult<Vec<_>>>()?;
        return Ok(format!("[{}]", items.join(", ")));
    }
    // a path such as pathlib.Path, by its text
    let text: String = value.str()?.extract()?;
    Ok(format!("'{}'", text.replace('\'', "''")))
}

#[pymethods]
impl PyConnection {
    /// Runs one statement, or several separated by `;` (without parameters), and keeps the result of the last
    /// for `fetchone` / `fetchmany` / `fetchall`. `parameters` is a sequence for `?` and `$1`, or a dict for
    /// `$name`. Returns the connection.
    #[pyo3(signature = (query, parameters = None))]
    fn execute<'py>(
        slf: &Bound<'py, Self>,
        query: &str,
        parameters: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, Self>> {
        let py = slf.py();
        let parameters = Parameters::from_py(&PyTypes::new(py)?, parameters)?;
        slf.get().run(py, query, parameters)?;
        Ok(slf.clone())
    }

    /// Runs `query` once for each item of `parameters`. Returns the connection.
    fn executemany<'py>(
        slf: &Bound<'py, Self>,
        query: &str,
        parameters: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, Self>> {
        let py = slf.py();
        let t = PyTypes::new(py)?;
        let parameters = parameters
            .try_iter()?
            .map(|item| Parameters::from_py(&t, Some(&item?)))
            .collect::<PyResult<Vec<_>>>()?;
        if !parameters.is_empty() {
            slf.get().run_many(py, query, parameters)?;
        }
        Ok(slf.clone())
    }

    /// The next row as a tuple, or `None` after the last.
    fn fetchone(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        Ok(self.fetch(py, 1)?.pop().unwrap_or_else(|| py.None()))
    }

    /// Up to `size` more rows (`arraysize` when not given) as a list of tuples.
    #[pyo3(signature = (size = None))]
    fn fetchmany<'py>(&self, py: Python<'py>, size: Option<usize>) -> PyResult<Bound<'py, PyList>> {
        let size = size.unwrap_or_else(|| self.arraysize.load(Ordering::Relaxed));
        PyList::new(py, self.fetch(py, size)?)
    }

    /// The rows not fetched yet, as a list of tuples.
    fn fetchall<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        PyList::new(py, self.fetch(py, usize::MAX)?)
    }

    /// The columns of the last result, as 7-tuples `(name, type, None, None, None, None, None)`, the type as its
    /// SQL name; `None` before any statement.
    #[getter]
    fn description<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyList>>> {
        let result = lock(&self.result);
        let Some(result) = result.as_ref() else {
            return Ok(None);
        };
        let columns = result.names.iter().zip(&result.types).map(|(name, ty)| {
            (
                name.as_str(),
                ty.to_string(),
                py.None(),
                py.None(),
                py.None(),
                py.None(),
                py.None(),
            )
        });
        Ok(Some(PyList::new(py, columns)?))
    }

    /// Always -1, as in the C++ baseline: a result's row count is known only once it is fetched.
    #[getter]
    fn rowcount(&self) -> i64 {
        -1
    }

    /// How many rows `fetchmany` fetches by default.
    #[getter]
    fn get_arraysize(&self) -> usize {
        self.arraysize.load(Ordering::Relaxed)
    }

    #[setter]
    fn set_arraysize(&self, size: usize) {
        self.arraysize.store(size.max(1), Ordering::Relaxed);
    }

    /// A new connection to the same database, with its own transaction and result.
    fn cursor(&self, py: Python<'_>) -> PyResult<PyConnection> {
        let database = self.database(py)?;
        let connection = database.connect().map_err(|e| error::engine(py, &e, None))?;
        Ok(PyConnection::new(database, connection))
    }

    /// Serves the notebook web app on this connection's database, in the background, and opens it in the browser
    /// unless `open_browser` is false. `notebook` is the notebook file (`.pnb`) to show first, and `dir` the folder of
    /// notebooks. When `port` is taken, a free one is used. With `no_stop` the page can't stop the
    /// notebook; with `stop_after`, as "2h", it stops when nobody has used it for that long. `listen` is an address of
    /// this computer for others to reach it by, unencrypted. The notebook has
    /// connections of its own: it sees the database's tables, not this connection's temporary ones or the objects
    /// given to `register`.
    // 8765: DEFAULT_PORT, as a literal so the signature Python sees shows it
    #[pyo3(signature = (
        notebook = None, *, dir = None, port = 8765, open_browser = true, no_stop = false, stop_after = None,
        listen = None
    ))]
    #[allow(clippy::too_many_arguments)] // the arguments of the Python method
    fn notebook(
        &self,
        py: Python<'_>,
        notebook: Option<PathBuf>,
        dir: Option<PathBuf>,
        port: u16,
        open_browser: bool,
        no_stop: bool,
        stop_after: Option<String>,
        listen: Option<String>,
    ) -> PyResult<Py<notebook::PyNotebook>> {
        let database = self.database(py)?;
        let server = notebook::stop_after(stop_after.as_deref()).and_then(|after| {
            let ip = notebook::listen(listen.as_deref())?;
            py.detach(|| Server::on(database, notebook, dir.as_deref(), ip, port, no_stop, after))
        });
        notebook::started(py, server, open_browser)
    }

    /// Starts a transaction; until `commit` or `rollback`, statements are not committed one at a time.
    fn begin(&self, py: Python<'_>) -> PyResult<()> {
        self.run_ignoring(py, "BEGIN TRANSACTION", None)
    }

    /// Commits the transaction `begin` started; without one, does nothing.
    fn commit(&self, py: Python<'_>) -> PyResult<()> {
        self.run_ignoring(py, "COMMIT", Some(ErrorKind::Transaction))
    }

    /// Rolls back the transaction `begin` started; without one, does nothing.
    fn rollback(&self, py: Python<'_>) -> PyResult<()> {
        self.run_ignoring(py, "ROLLBACK", Some(ErrorKind::Transaction))
    }

    /// Drops the result the connection still holds, unread rows and all, and stops its query if it still runs
    /// (`DbapiResult::Abort`). The connection stays open.
    fn abort(&self, py: Python<'_>) {
        self.stop_stream(py);
        *lock(&self.result) = None;
    }

    /// Whether [`Self::close`] closed the connection: the module's default connection opens a new one then.
    fn _is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    /// Closes the connection. The database closes with its last connection. Closing twice does nothing.
    fn close(&self, py: Python<'_>) {
        self.closed.store(true, Ordering::Relaxed);
        self.stop_stream(py);
        let connection = lock(&self.connection).take();
        let database = lock(&self.database).take();
        *lock(&self.result) = None;
        lock(&self.scans.registered).clear();
        // the connection first: the database's checkpoint, when this was its last connection, comes after
        py.detach(|| {
            drop(connection);
            drop(database);
        });
    }

    /// The rows not fetched yet as a `pyarrow.RecordBatchReader` of batches of `rows_per_batch` rows.
    #[pyo3(signature = (rows_per_batch = 1000000))] // ARROW_BATCH_ROWS, as a literal so the signature Python sees shows it
    fn fetch_record_batch<'py>(&self, py: Python<'py>, rows_per_batch: usize) -> PyResult<Bound<'py, PyAny>> {
        PyRecordBatchReader::new(Box::new(self.take_reader(py, rows_per_batch)?)).into_pyarrow(py)
    }

    /// The rows not fetched yet as a `pyarrow.Table`.
    #[pyo3(signature = (rows_per_batch = 1000000))] // ARROW_BATCH_ROWS, as a literal so the signature Python sees shows it
    fn arrow<'py>(&self, py: Python<'py>, rows_per_batch: usize) -> PyResult<Bound<'py, PyAny>> {
        let (schema, batches) = self.take_arrow(py, rows_per_batch)?;
        PyTable::try_new(batches, schema)?.into_pyarrow(py)
    }

    /// The same as `arrow`.
    #[pyo3(signature = (rows_per_batch = 1000000))] // ARROW_BATCH_ROWS, as a literal so the signature Python sees shows it
    fn fetch_arrow_table<'py>(&self, py: Python<'py>, rows_per_batch: usize) -> PyResult<Bound<'py, PyAny>> {
        self.arrow(py, rows_per_batch)
    }

    /// The same as `arrow` (the C++ baseline's newer name).
    #[pyo3(signature = (batch_size = 1000000))] // ARROW_BATCH_ROWS, as a literal so the signature Python sees shows it
    fn to_arrow_table<'py>(&self, py: Python<'py>, batch_size: usize) -> PyResult<Bound<'py, PyAny>> {
        self.arrow(py, batch_size)
    }

    /// The same as `fetch_record_batch` (the C++ baseline's newer name).
    #[pyo3(signature = (batch_size = 1000000))] // ARROW_BATCH_ROWS, as a literal so the signature Python sees shows it
    fn to_arrow_reader<'py>(&self, py: Python<'py>, batch_size: usize) -> PyResult<Bound<'py, PyAny>> {
        self.fetch_record_batch(py, batch_size)
    }

    /// The rows not fetched yet as a `pandas.DataFrame` (through pyarrow). HUGEINT, UHUGEINT and DECIMAL columns are
    /// float64, and DATE columns `datetime64[us]`.
    fn df<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let (types, (schema, batches)) =
            self.with_result(py, |result| Ok((result.types.clone(), result.take_remaining(py)?)))?;
        arrow_io::data_frame(py, &types, &schema, batches)
    }

    /// The same as `df`.
    fn fetchdf<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.df(py)
    }

    /// The rows not fetched yet as a `polars.DataFrame`, read from the Arrow stream (no pyarrow needed).
    fn pl<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let polars = py.import("polars")?;
        // all of it, read here: Polars reads a stream on threads of its own while this one keeps the GIL, which a
        // query may need (a Python function)
        let (schema, batches) = self.take_arrow(py, ARROW_BATCH_ROWS)?;
        let stream = Bound::new(py, PyRecordBatchReader::new(arrow_io::reader(schema, batches)))?;
        polars.getattr("DataFrame")?.call1((stream,))
    }

    /// The Arrow PyCapsule stream interface: any library that reads Arrow streams (pyarrow, Polars, ...) reads the
    /// rows not fetched yet from the connection itself, as in `polars.DataFrame(con.execute(...))`.
    #[pyo3(signature = (requested_schema = None))]
    fn __arrow_c_stream__<'py>(
        &self,
        py: Python<'py>,
        requested_schema: Option<Bound<'py, PyCapsule>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        // all of it, read here, as for `pl`: the stream's reader may read it on another thread while this one keeps
        // the GIL; `fetch_record_batch` streams
        let (schema, batches) = self.take_arrow(py, ARROW_BATCH_ROWS)?;
        let stream = Bound::new(py, PyRecordBatchReader::new(arrow_io::reader(schema, batches)))?;
        stream.call_method1("__arrow_c_stream__", (requested_schema,))
    }

    /// Runs `query`. A query that returns rows (the last statement, when there are several) becomes a
    /// `Relation`, bound now and run when its rows are asked for, named `alias` if one is given; any other statement
    /// runs now, and gives `None`.
    ///
    /// `params` are values for its parameter markers, as for `execute`: they are converted now, and bound each time
    /// the relation's rows are read, so a relation made from it reads them too.
    #[pyo3(signature = (query, *, alias = "", params = None))]
    fn sql(
        slf: &Bound<'_, Self>,
        query: &str,
        alias: &str,
        params: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Option<relation::PyRelation>> {
        let py = slf.py();
        let this = slf.get();
        let parameters = Parameters::from_py(&PyTypes::new(py)?, params)?;
        let (outcome, _) = this.engine(py, None, |c| c.extract_statements(query))?;
        let mut statements = outcome.map_err(|e| error::engine(py, &e, Some(query)))?;
        let Some(last) = statements.pop() else {
            return Ok(None);
        };
        if !statements.is_empty() && !matches!(parameters, Parameters::None) {
            return Err(error::raise(
                py,
                "InvalidInputException",
                "params= can only be given with a single statement",
            ));
        }
        let values = match parameters {
            Parameters::None => relation::Values::None,
            Parameters::Positional(values) => relation::Values::Positional {
                values,
                numbered: relation::has_numbered_marker(&last),
            },
            Parameters::Named(values) => relation::Values::Named(values),
        };
        for statement in &statements {
            this.run_ignoring(py, statement, None)?;
        }
        let (properties, _) = this.engine(py, None, |c| Ok(c.statement_properties(&last)))?;
        let returns_rows = matches!(
            properties.ok().flatten(),
            Some(pintaildb::StatementProperties {
                return_type: pintaildb::StatementReturnType::QueryResult,
                ..
            })
        );
        if !returns_rows {
            if values.is_none() {
                this.run_ignoring(py, &last, None)?;
            } else {
                let (outcome, _) = this.engine(py, None, |c| values.run(c, &last).map(drop))?;
                outcome.map_err(|e| error::engine(py, &e, Some(&last)))?;
            }
            return Ok(None);
        }
        let relation = pintaildb::Relation::from_sql(last);
        let alias = if alias.is_empty() {
            relation::unnamed()
        } else {
            alias.to_owned()
        };
        relation::bind(py, slf, relation, alias, HashMap::new(), values).map(Some)
    }

    /// The same as `sql`.
    #[pyo3(signature = (query, *, alias = "", params = None))]
    fn query(
        slf: &Bound<'_, Self>,
        query: &str,
        alias: &str,
        params: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Option<relation::PyRelation>> {
        Self::sql(slf, query, alias, params)
    }

    /// The same as `sql`.
    #[pyo3(signature = (query, *, alias = "", params = None))]
    fn from_query(
        slf: &Bound<'_, Self>,
        query: &str,
        alias: &str,
        params: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Option<relation::PyRelation>> {
        Self::sql(slf, query, alias, params)
    }

    /// The table or view `table_name` (`schema.name` for one in another schema) as a relation.
    fn table(slf: &Bound<'_, Self>, table_name: &str) -> PyResult<relation::PyRelation> {
        let (relation, alias) = match table_name.split_once('.') {
            Some((schema, name)) => (pintaildb::Relation::table_in(schema, name), name),
            None => (pintaildb::Relation::table(table_name), table_name),
        };
        relation::bind(
            slf.py(),
            slf,
            relation,
            alias.to_owned(),
            HashMap::new(),
            Default::default(),
        )
    }

    /// The same as `table`.
    fn view(slf: &Bound<'_, Self>, view_name: &str) -> PyResult<relation::PyRelation> {
        Self::table(slf, view_name)
    }

    /// A Python object that can be read as Arrow (pyarrow, pandas, Polars, ...) as a relation.
    fn from_arrow(slf: &Bound<'_, Self>, arrow_object: Bound<'_, PyAny>) -> PyResult<relation::PyRelation> {
        let py = slf.py();
        if !arrow_io::readable(&arrow_object) {
            let type_name = arrow_object.get_type().name()?;
            return Err(error::not_supported(
                py,
                format!("A {type_name} can not be read as Arrow"),
            ));
        }
        let alias = relation::unnamed();
        let objects = HashMap::from([(alias.clone(), arrow_object.unbind())]);
        relation::bind(
            py,
            slf,
            pintaildb::Relation::table(&alias),
            alias,
            objects,
            Default::default(),
        )
    }

    /// A frame (`Frame`) over `source`: a table or view by name, a `Relation`, or an object that can be read as Arrow
    /// (pyarrow, pandas, Polars, ...).
    fn frame(slf: &Bound<'_, Self>, source: &Bound<'_, PyAny>) -> PyResult<frame::PyFrame> {
        frame::frame_of(slf, source)
    }

    /// A frame of the Parquet file(s) `path_or_paths`; keyword arguments are `read_parquet`'s options.
    #[pyo3(signature = (path_or_paths, **options))]
    fn scan_parquet(
        slf: &Bound<'_, Self>,
        path_or_paths: &Bound<'_, PyAny>,
        options: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<frame::PyFrame> {
        frame::scan_of(slf, "read_parquet", path_or_paths, options)
    }

    /// A frame of the CSV file(s) `path_or_paths`; keyword arguments are `read_csv`'s options.
    #[pyo3(signature = (path_or_paths, **options))]
    fn scan_csv(
        slf: &Bound<'_, Self>,
        path_or_paths: &Bound<'_, PyAny>,
        options: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<frame::PyFrame> {
        frame::scan_of(slf, "read_csv", path_or_paths, options)
    }

    /// A frame of the JSON file(s) `path_or_paths`; keyword arguments are `read_json`'s options.
    #[pyo3(signature = (path_or_paths, **options))]
    fn scan_json(
        slf: &Bound<'_, Self>,
        path_or_paths: &Bound<'_, PyAny>,
        options: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<frame::PyFrame> {
        frame::scan_of(slf, "read_json", path_or_paths, options)
    }

    /// The same as `from_arrow`, for a pandas DataFrame.
    fn from_df(slf: &Bound<'_, Self>, df: Bound<'_, PyAny>) -> PyResult<relation::PyRelation> {
        Self::from_arrow(slf, df)
    }

    /// The rows of the CSV file(s) `path_or_paths` as a relation; keyword arguments are `read_csv`'s options
    /// (`header=True`, `delim="|"`, `columns={"a": "INTEGER"}`, ...).
    #[pyo3(signature = (path_or_paths, **options))]
    fn read_csv(
        slf: &Bound<'_, Self>,
        path_or_paths: &Bound<'_, PyAny>,
        options: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<relation::PyRelation> {
        Self::read_file(slf, "read_csv", path_or_paths, options)
    }

    /// The rows of the Parquet file(s) `path_or_paths` as a relation; keyword arguments are `read_parquet`'s
    /// options.
    #[pyo3(signature = (path_or_paths, **options))]
    fn read_parquet(
        slf: &Bound<'_, Self>,
        path_or_paths: &Bound<'_, PyAny>,
        options: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<relation::PyRelation> {
        Self::read_file(slf, "read_parquet", path_or_paths, options)
    }

    /// The rows of the JSON file(s) `path_or_paths` as a relation; keyword arguments are `read_json`'s options.
    #[pyo3(signature = (path_or_paths, **options))]
    fn read_json(
        slf: &Bound<'_, Self>,
        path_or_paths: &Bound<'_, PyAny>,
        options: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<relation::PyRelation> {
        Self::read_file(slf, "read_json", path_or_paths, options)
    }

    /// Adds the rows of `data` to the table `table_name`: an object that can be read as Arrow (pyarrow, pandas,
    /// Polars, ...), whose columns go in order, or by name with `by_name`; or a list of row tuples. Returns the
    /// connection.
    #[pyo3(signature = (table_name, data, by_name = false))]
    fn append<'py>(
        slf: &Bound<'py, Self>,
        table_name: &str,
        data: &Bound<'py, PyAny>,
        by_name: bool,
    ) -> PyResult<Bound<'py, Self>> {
        let py = slf.py();
        let this = slf.get();
        if arrow_io::readable(data) {
            let (schema, batches) = arrow_io::read(py, data)?;
            let (names, types, chunks) = arrow_io::rows(&schema, &batches).map_err(|e| error::engine(py, &e, None))?;
            let by_name = if by_name { "BY NAME " } else { "" };
            let sql = format!("INSERT INTO {table_name} {by_name}SELECT * FROM appended_data");
            let chunks = Arc::try_unwrap(chunks).unwrap_or_else(|shared| (*shared).clone());
            let (outcome, _) = this.engine(py, None, |c| {
                c.append_query(&sql, "appended_data", names, types, chunks)
            })?;
            outcome.map_err(|e| error::engine(py, &e, Some(&sql)))?;
            return Ok(slf.clone());
        }
        if by_name {
            return Err(error::not_supported(
                py,
                "by_name needs data that can be read as Arrow, not rows",
            ));
        }
        let t = PyTypes::new(py)?;
        let rows = data
            .try_iter()?
            .map(|row| {
                row?.try_iter()?
                    .map(|value| params::to_value(&t, &value?))
                    .collect::<PyResult<Vec<_>>>()
            })
            .collect::<PyResult<Vec<_>>>()?;
        let (outcome, _) = this.engine(py, None, |c| {
            let mut appender = match table_name.split_once('.') {
                Some((schema, table)) => c.appender_in(Some(schema), table)?,
                None => c.appender(table_name)?,
            };
            for row in rows {
                appender.append_row(row)?;
            }
            appender.close()
        })?;
        outcome.map_err(|e| error::engine(py, &e, None))?;
        Ok(slf.clone())
    }

    /// Makes the Python callable `function` the SQL scalar function `name`. `parameters` (a list) and
    /// `return_type` are SQL types, as strings ("INTEGER") or Python types (`int`, `str`, `list[int]`, ...); left
    /// out, they come from the function's annotations. `type="native"` calls it once per row with Python values,
    /// `type="arrow"` once per chunk with a `pyarrow.Array` per argument. With `null_handling="default"` a row
    /// with a NULL argument is NULL without a call (native functions); `"special"` calls the function anyway.
    /// `exception_handling="return_null"` makes a row whose call raises NULL instead of failing the query.
    /// `side_effects=True` makes it volatile: it is called for every row, never folded or cached. Results go
    /// back through pyarrow, which must be installed. Returns the connection.
    #[pyo3(signature = (
        name, function, parameters = None, return_type = None, *, r#type = "native",
        null_handling = "default", exception_handling = "default", side_effects = false
    ))]
    #[allow(clippy::too_many_arguments)]
    fn create_function<'py>(
        slf: &Bound<'py, Self>,
        name: &str,
        function: Bound<'py, PyAny>,
        parameters: Option<Bound<'py, PyAny>>,
        return_type: Option<Bound<'py, PyAny>>,
        r#type: &str,
        null_handling: &str,
        exception_handling: &str,
        side_effects: bool,
    ) -> PyResult<Bound<'py, Self>> {
        let py = slf.py();
        let this = slf.get();
        if !function.is_callable() {
            return Err(pyo3::exceptions::PyTypeError::new_err("function must be callable"));
        }
        let kind = match r#type.to_lowercase().as_str() {
            "native" => udf::Kind::Native,
            "arrow" => udf::Kind::Arrow,
            other => {
                return Err(error::raise(
                    py,
                    "InvalidInputException",
                    format!("Unknown UDF type \"{other}\": use \"native\" or \"arrow\""),
                ));
            }
        };
        let special_handling = match null_handling.to_lowercase().as_str() {
            "default" => false,
            "special" => true,
            other => {
                return Err(error::raise(
                    py,
                    "InvalidInputException",
                    format!("Unknown null_handling \"{other}\": use \"default\" or \"special\""),
                ));
            }
        };
        let return_null_on_error = match exception_handling.to_lowercase().as_str() {
            "default" => false,
            "return_null" => true,
            other => {
                return Err(error::raise(
                    py,
                    "InvalidInputException",
                    format!("Unknown exception_handling \"{other}\": use \"default\" or \"return_null\""),
                ));
            }
        };
        // types left out come from the annotations
        let hints = if parameters.is_none() || return_type.is_none() {
            Some(py.import("typing")?.call_method1("get_type_hints", (&function,))?)
        } else {
            None
        };
        let parameter_specs: Vec<Bound<'py, PyAny>> = match parameters {
            Some(parameters) => parameters.try_iter()?.collect::<PyResult<_>>()?,
            None => {
                let signature = py.import("inspect")?.call_method1("signature", (&function,))?;
                let hints = hints.as_ref().expect("hints were read");
                let mut specs = Vec::new();
                for name in signature.getattr("parameters")?.try_iter()? {
                    let name = name?;
                    let hint = hints.get_item(&name).map_err(|_| {
                        pyo3::exceptions::PyTypeError::new_err(format!(
                            "parameter {name} has no annotation: give the parameters' types"
                        ))
                    })?;
                    specs.push(hint);
                }
                specs
            }
        };
        let return_spec = match return_type {
            Some(spec) => spec,
            None => hints
                .as_ref()
                .expect("hints were read")
                .get_item("return")
                .map_err(|_| {
                    pyo3::exceptions::PyTypeError::new_err("the function has no return annotation: give return_type")
                })?,
        };
        let mut texts = parameter_specs
            .iter()
            .map(udf::type_text)
            .collect::<PyResult<Vec<_>>>()?;
        texts.push(udf::type_text(&return_spec)?);
        // the engine reads the type names, as a CAST does
        let sql = format!(
            "SELECT {}",
            texts
                .iter()
                .map(|t| format!("NULL::{t}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let (outcome, _) = this.engine(py, None, |c| {
            let statement = c.prepare(&sql)?;
            Ok(statement
                .result_columns()
                .map(|(_, types)| types.to_vec())
                .unwrap_or_default())
        })?;
        let mut types = outcome.map_err(|e| error::engine(py, &e, Some(&sql)))?;
        let return_type = types.pop().expect("the return type was read");
        let function = Arc::new(udf::PythonFunction {
            name: name.to_owned(),
            function: function.unbind(),
            kind,
            return_type: return_type.clone(),
            special_handling,
            return_null_on_error,
        });
        let set = pintaildb::udf::ScalarUdfSet {
            name: name.to_owned(),
            functions: vec![pintaildb::udf::ScalarUdfOverload {
                name: name.to_owned(),
                arguments: types,
                varargs: None,
                return_type,
                special_handling,
                volatile: side_effects,
                function: Arc::new(udf::Udf(function)),
            }],
        };
        let (outcome, _) = this.engine(py, None, |c| c.register_scalar_functions(set))?;
        outcome.map_err(|e| error::engine(py, &e, None))?;
        Ok(slf.clone())
    }

    /// Stops the query running on this connection, from another thread; it fails with `InterruptException`.
    fn interrupt(&self) {
        self.interrupt.interrupt();
    }

    /// Makes `name` stand for `python_object` (a pandas, Polars or pyarrow object, or anything with an Arrow
    /// PyCapsule method) in this connection's queries, where no table or view has that name. Returns the
    /// connection.
    fn register<'py>(slf: &Bound<'py, Self>, name: &str, python_object: Bound<'py, PyAny>) -> Bound<'py, Self> {
        lock(&slf.get().scans.registered).insert(name.to_lowercase(), python_object.unbind());
        slf.clone()
    }

    /// Undoes `register`. Returns the connection.
    fn unregister<'py>(slf: &Bound<'py, Self>, name: &str) -> Bound<'py, Self> {
        lock(&slf.get().scans.registered).remove(&name.to_lowercase());
        slf.clone()
    }

    fn __enter__(slf: Bound<'_, Self>) -> Bound<'_, Self> {
        slf
    }

    #[pyo3(signature = (*_args))]
    fn __exit__(&self, py: Python<'_>, _args: &Bound<'_, PyTuple>) -> bool {
        self.close(py);
        false
    }

    fn __iter__(slf: Bound<'_, Self>) -> Bound<'_, Self> {
        slf
    }

    fn __next__(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        Ok(self.fetch(py, 1)?.pop())
    }
}

/// Opens the database at `database` (`:memory:` or an empty string for one in memory) and connects to it.
/// `config` holds settings to `SET` on the connection.
#[pyfunction]
#[pyo3(signature = (database = ":memory:", read_only = false, config = None))]
fn connect(
    py: Python<'_>,
    database: &str,
    read_only: bool,
    config: Option<&Bound<'_, PyDict>>,
) -> PyResult<PyConnection> {
    let opened = py.detach(|| -> pintaildb::Result<(Database, pintaildb::Connection)> {
        let database = if database.is_empty() || database == ":memory:" {
            Database::open_in_memory()?
        } else {
            // the database this process has open on the file, if any: two of them would each undo the other's commits
            Database::open_shared(database, read_only)?
        };
        let mut connection = database.connect()?;
        // the table function the replacement scan reads Python objects with, for every connection of the database
        scan::register(&mut connection)?;
        // ICU, which the C++ baseline's package builds in: the `TimeZone` and `Calendar` settings, for the database
        connection.query("LOAD icu")?;
        Ok((database, connection))
    });
    let (database, connection) = opened.map_err(|e| error::engine(py, &e, None))?;
    let connection = PyConnection::new(Arc::new(database), connection);
    connection.warn(py)?;
    if let Some(config) = config {
        for (name, value) in config.iter() {
            let name: String = name.extract()?;
            let sql = format!("SET \"{}\" = {}", name.replace('"', "\"\""), setting_literal(&value)?);
            connection.run(py, &sql, Parameters::None)?;
        }
        *lock(&connection.result) = None;
    }
    Ok(connection)
}

/// A setting's value as a SQL literal.
fn setting_literal(value: &Bound<'_, PyAny>) -> PyResult<String> {
    if value.is_instance_of::<pyo3::types::PyBool>() {
        return Ok(value.extract::<bool>()?.to_string());
    }
    if value.is_instance_of::<pyo3::types::PyInt>() || value.is_instance_of::<pyo3::types::PyFloat>() {
        return value.str()?.extract();
    }
    let text: String = value.str()?.extract()?;
    Ok(format!("'{}'", text.replace('\'', "''")))
}

#[pymodule]
mod _pintaildb {
    #[pymodule_export]
    use super::frame::{
        _selector, PyDtNamespace, PyExpr, PyFrame, PyGroupBy, PyListNamespace, PySelector, PyStrNamespace, PyThen,
        PyWhen, all, call, col, concat, exclude, len, lit, row_number, sql_expr, when,
    };
    #[pymodule_export]
    use super::notebook::{PyNotebook, notebook_main, open_notebook};
    #[pymodule_export]
    use super::relation::PyRelation;
    #[pymodule_export]
    use super::{PyConnection, connect};
}
