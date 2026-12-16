//! Python dataframes read as a table function while the query runs (`arrow_scan` / `pandas_scan` of the C++
//! package), rather than converted whole while it binds.
//!
//! The replacement scan of a connection gives, for the name of a Python object, a call of [`SCAN_FUNCTION`] with a
//! number that stands for the object in [`OBJECTS`]. The function's bind reads the object's schema; its scan opens
//! an Arrow stream of the object when the query runs and converts it a chunk (2048 rows) at a time, so the rows are
//! never in memory twice. With the columns the query reads (projection pushdown), the stream gives only those: a
//! pandas frame converts only those columns, a Polars LazyFrame computes only those, and a pyarrow dataset reads only
//! those from its files.

use crate::lock;
use pintaildb::arrow::datatypes::SchemaRef;
use pintaildb::arrow::error::ArrowError;
use pintaildb::arrow::record_batch::{RecordBatch, RecordBatchReader};
use pintaildb::udf::{
    TableUdf, TableUdfBindInput, TableUdfBinding, TableUdfOverload, TableUdfRun, TableUdfScan, TableUdfSet,
};
use pintaildb::{DataChunk, Error, ErrorKind, LogicalType, Replacement, Result, Value};
use pyo3::prelude::*;
use pyo3::types::PyList;
use pyo3_arrow::PySchema;
use pyo3_arrow::input::AnyRecordBatch;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

/// The table function the replacement scan calls.
pub const SCAN_FUNCTION: &str = "__pintaildb_python_scan";

/// Rows per chunk, as the engine's vectors hold (`STANDARD_VECTOR_SIZE`).
const CHUNK_ROWS: usize = 2048;

/// The objects calls of [`SCAN_FUNCTION`] stand for, with the name the query gave each, by the number the call
/// passes. A connection takes out what it put in when its statement ends; the bound scans keep their objects.
static OBJECTS: LazyLock<Mutex<Objects>> = LazyLock::new(Mutex::default);
/// Objects by number, each with the table name it was read for.
type Objects = HashMap<u64, (String, Py<PyAny>)>;

static NEXT_OBJECT: AtomicU64 = AtomicU64::new(1);

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

/// Registers [`SCAN_FUNCTION`] for every connection of `connection`'s database (again, if it is there: the same
/// overload takes its own place).
pub fn register(connection: &mut pintaildb::Connection) -> Result<()> {
    connection.register_table_functions(TableUdfSet {
        name: SCAN_FUNCTION.to_string(),
        functions: vec![Arc::new(TableUdfOverload {
            name: SCAN_FUNCTION.to_string(),
            arguments: vec![LogicalType::UBIGINT],
            named_parameters: Vec::new(),
            projection_pushdown: true,
            function: Arc::new(PythonScanFunction),
        })],
    })
}

/// The call that reads `object` in place of the table `name`; its number goes in `issued`, for [`release`].
pub fn replacement(name: &str, object: Py<PyAny>, issued: &Mutex<Vec<u64>>) -> Replacement {
    let id = NEXT_OBJECT.fetch_add(1, Ordering::Relaxed);
    lock(&OBJECTS).insert(id, (name.to_string(), object));
    lock(issued).push(id);
    Replacement::TableFunction {
        name: SCAN_FUNCTION.to_string(),
        parameters: vec![Value::ubigint(id)],
    }
}

/// Takes the objects of `ids` out of [`OBJECTS`].
pub fn release(ids: Vec<u64>) {
    let mut objects = lock(&OBJECTS);
    for id in ids {
        objects.remove(&id);
    }
}

/// What kind of object a scan reads, which says how to read its schema and open a stream of some of its columns.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// anything with an Arrow PyCapsule method: pyarrow tables, batches and readers, Polars frames, ...
    Capsule,
    /// a pandas DataFrame, converted through pyarrow a batch at a time
    Pandas,
    /// a Polars LazyFrame, collected when the scan starts
    LazyFrame,
    /// a pyarrow dataset, scanned when the scan starts
    Dataset,
}

/// The kind of `object`, or `None` if the scan can't read it.
pub fn kind(object: &Bound<'_, PyAny>) -> Option<Kind> {
    let class = crate::arrow_io::class_path(object);
    match class.as_ref().map(|(package, name)| (package.as_str(), name.as_str())) {
        Some(("pandas", "DataFrame")) => return Some(Kind::Pandas),
        Some(("polars", "LazyFrame")) => return Some(Kind::LazyFrame),
        Some(("pyarrow", _))
            if object.hasattr("scanner").unwrap_or(false) && object.hasattr("schema").unwrap_or(false) =>
        {
            return Some(Kind::Dataset);
        }
        _ => {}
    }
    (object.hasattr("__arrow_c_stream__").unwrap_or(false) || object.hasattr("__arrow_c_array__").unwrap_or(false))
        .then_some(Kind::Capsule)
}

/// The batches of `stream`, as the scan reads them.
type Stream = Box<dyn RecordBatchReader + Send>;

fn python_error(name: &str, error: PyErr) -> Error {
    let message = Python::attach(|py| error.value(py).to_string());
    invalid(format!("Could not read Python object \"{name}\" as Arrow: {message}"))
}

fn arrow_error(name: &str, error: ArrowError) -> Error {
    invalid(format!("Could not read Python object \"{name}\" as Arrow: {error}"))
}

/// The table function of the scan (`arrow_scan`).
struct PythonScanFunction;

impl TableUdf for PythonScanFunction {
    fn bind(&self, input: TableUdfBindInput) -> Result<TableUdfBinding> {
        let id: u64 = input
            .parameters
            .first()
            .and_then(|value| value.try_to_string().ok())
            .and_then(|text| text.parse().ok())
            .ok_or_else(|| invalid(format!("{SCAN_FUNCTION}: no Python object")))?;
        let (name, object) = Python::attach(|py| {
            lock(&OBJECTS)
                .get(&id)
                .map(|(name, object)| (name.clone(), object.clone_ref(py)))
        })
        .ok_or_else(|| invalid(format!("{SCAN_FUNCTION}: the Python object of this scan is gone")))?;
        let source = Python::attach(|py| Source::open(py, &name, object)).map_err(|e| python_error(&name, e))?;
        let names = source.schema.fields().iter().map(|f| f.name().clone()).collect();
        let types = source
            .schema
            .fields()
            .iter()
            .map(|f| pintaildb::arrow_logical_type(f.data_type()))
            .collect::<Result<Vec<_>>>()?;
        Ok(TableUdfBinding {
            names,
            cardinality: source.rows.map(|rows| (rows, true)),
            types,
            scan: Arc::new(source),
        })
    }
}

/// A bound scan: the object, its schema, and the stream its bind opened to read the schema, for the first scan to
/// read (a pyarrow RecordBatchReader can be read only once).
struct Source {
    name: String,
    object: Py<PyAny>,
    kind: Kind,
    schema: SchemaRef,
    rows: Option<u64>,
    opened: Mutex<Option<Stream>>,
}

impl Source {
    fn open(py: Python<'_>, name: &str, object: Py<PyAny>) -> PyResult<Self> {
        let bound = object.bind(py);
        let kind = kind(bound).ok_or_else(|| pyo3::exceptions::PyTypeError::new_err("not an Arrow-readable object"))?;
        let mut opened = None;
        let schema = match kind {
            Kind::Capsule => {
                let stream = bound.extract::<AnyRecordBatch>()?.into_reader()?;
                let schema = stream.schema();
                opened = Some(stream);
                schema
            }
            Kind::Pandas => helper(py, "pandas_schema")?
                .call1((bound,))?
                .extract::<PySchema>()?
                .into_inner(),
            Kind::LazyFrame => {
                let empty = bound.call_method1("head", (0,))?.call_method0("collect")?;
                empty.extract::<AnyRecordBatch>()?.into_reader()?.schema()
            }
            Kind::Dataset => bound.getattr("schema")?.extract::<PySchema>()?.into_inner(),
        };
        // the rows of a frame or table, for the planner; a reader, a lazy frame or a dataset can't say cheaply
        let rows = match kind {
            Kind::Capsule | Kind::Pandas if !bound.hasattr("read_next_batch")? => bound.len().ok().map(|n| n as u64),
            _ => None,
        };
        Ok(Self {
            name: name.to_string(),
            object,
            kind,
            schema,
            rows,
            opened: Mutex::new(opened),
        })
    }

    /// A stream of the columns `columns` of the object; the batches of a stream that can't give only those still
    /// have all of its columns (the scan picks them out).
    fn stream(&self, py: Python<'_>, columns: &[usize]) -> PyResult<(Stream, bool)> {
        let all = columns.len() == self.schema.fields().len() && columns.iter().enumerate().all(|(i, &c)| i == c);
        let object = self.object.bind(py);
        let names: Vec<&str> = columns.iter().map(|&c| self.schema.field(c).name().as_str()).collect();
        let stream = match self.kind {
            Kind::Capsule => {
                if let Some(stream) = lock(&self.opened).take() {
                    return Ok((stream, all));
                }
                return Ok((object.extract::<AnyRecordBatch>()?.into_reader()?, all));
            }
            Kind::Pandas => {
                let columns = if all {
                    py.None().into_bound(py)
                } else {
                    PyList::new(py, columns)?.into_any()
                };
                helper(py, "pandas_reader")?.call1((object, columns))?
            }
            Kind::LazyFrame => {
                let frame = if all {
                    object.clone()
                } else {
                    object.call_method1("select", (PyList::new(py, &names)?,))?
                };
                frame.call_method0("collect")?
            }
            Kind::Dataset => {
                let kwargs = pyo3::types::PyDict::new(py);
                kwargs.set_item("columns", PyList::new(py, &names)?)?;
                object
                    .call_method("scanner", (), Some(&kwargs))?
                    .call_method0("to_reader")?
            }
        };
        Ok((stream.extract::<AnyRecordBatch>()?.into_reader()?, true))
    }
}

/// A function of `pintaildb._scan`, the Python half of the scan.
fn helper<'py>(py: Python<'py>, name: &str) -> PyResult<Bound<'py, PyAny>> {
    py.import("pintaildb._scan")?.getattr(name)
}

impl TableUdfScan for Source {
    fn init(&self, column_ids: &[usize]) -> Result<Box<dyn TableUdfRun>> {
        let (stream, projected) =
            Python::attach(|py| self.stream(py, column_ids)).map_err(|e| python_error(&self.name, e))?;
        Ok(Box::new(Run {
            name: self.name.clone(),
            stream,
            pick: (!projected).then(|| column_ids.to_vec()),
            current: None,
        }))
    }
}

/// A running scan: its stream, the columns to pick out of the stream's batches (when it gives them all), and the
/// batch it reads and the next row of it.
struct Run {
    name: String,
    stream: Stream,
    pick: Option<Vec<usize>>,
    current: Option<(RecordBatch, usize)>,
}

impl TableUdfRun for Run {
    fn next(&mut self, output: &mut DataChunk) -> Result<()> {
        loop {
            if let Some((batch, next_row)) = &mut self.current {
                if *next_row < batch.num_rows() {
                    let count = (batch.num_rows() - *next_row).min(CHUNK_ROWS);
                    let slice = batch.slice(*next_row, count);
                    *next_row += count;
                    if let Some(chunk) = pintaildb::arrow_chunks(&slice)?.into_iter().next() {
                        *output = chunk;
                        return Ok(());
                    }
                    continue;
                }
                self.current = None;
            }
            // the stream may call into Python (a pandas frame's batches), which takes the GIL itself
            let Some(batch) = self.stream.next() else {
                return Ok(());
            };
            let batch = batch.map_err(|e| arrow_error(&self.name, e))?;
            let batch = match &self.pick {
                Some(columns) => batch.project(columns).map_err(|e| arrow_error(&self.name, e))?,
                None => batch,
            };
            self.current = Some((batch, 0));
        }
    }
}
