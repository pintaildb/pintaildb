//! Arrow across the Python boundary, through `pyo3-arrow` (the Arrow C data and stream interfaces in PyCapsules):
//! results out to pyarrow, pandas and Polars, and Python dataframes in, read by name through a replacement scan.

use pintaildb::arrow::array::{ArrayRef, AsArray};
use pintaildb::arrow::compute::{cast, concat_batches};
use pintaildb::arrow::datatypes::{DataType, Decimal128Type, Float64Type, Schema, SchemaRef, TimeUnit};
use pintaildb::arrow::error::ArrowError;
use pintaildb::arrow::record_batch::{RecordBatch, RecordBatchIterator, RecordBatchOptions, RecordBatchReader};
use pintaildb::{DataChunk, Database, Error, ErrorKind, LogicalType, LogicalTypeId, Replacement, ReplacementScan};
use pyo3::prelude::*;
use pyo3::types::PyDict;
use pyo3_arrow::PyTable;
use pyo3_arrow::input::AnyRecordBatch;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};

use crate::frame::PyFrame;
use crate::relation::PyRelation;
use crate::{ARROW_BATCH_ROWS, PyConnection, error, lock};

/// `batches`, of `schema`, joined into batches of `rows` rows (the last may have fewer). A result is kept in
/// batches of a chunk each; Arrow consumers do better with fewer, larger ones.
pub fn rechunk(schema: &SchemaRef, batches: Vec<RecordBatch>, rows: usize) -> Result<Vec<RecordBatch>, ArrowError> {
    rechunk_map(schema, batches, rows, Ok)
}

/// [`rechunk`], with `map` applied to each joined batch: on all threads, a batch each, as they don't depend on one
/// another (copying a large result into them on one thread took longer than the query).
fn rechunk_map(
    schema: &SchemaRef,
    batches: Vec<RecordBatch>,
    rows: usize,
    map: impl Fn(RecordBatch) -> Result<RecordBatch, ArrowError> + Sync,
) -> Result<Vec<RecordBatch>, ArrowError> {
    let rows = rows.max(1);
    // the pieces of each batch to come, cut from those there are (which shares their buffers)
    let mut groups: Vec<Vec<RecordBatch>> = Vec::new();
    let mut pending: Vec<RecordBatch> = Vec::new();
    let mut pending_rows = 0;
    for batch in batches {
        let mut start = 0;
        while start < batch.num_rows() {
            let take = (rows - pending_rows).min(batch.num_rows() - start);
            pending.push(batch.slice(start, take));
            pending_rows += take;
            start += take;
            if pending_rows == rows {
                groups.push(std::mem::take(&mut pending));
                pending_rows = 0;
            }
        }
    }
    if pending_rows > 0 || groups.is_empty() {
        groups.push(pending);
    }
    let join = |group: &[RecordBatch]| -> Result<RecordBatch, ArrowError> {
        match group {
            [one] => map(one.clone()),
            _ => map(concat_batches(schema, group)?),
        }
    };
    let threads = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(groups.len());
    if threads <= 1 {
        return groups.iter().map(|group| join(group)).collect();
    }
    let parts: Vec<Result<Vec<RecordBatch>, ArrowError>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|thread| {
                let mine = &groups[groups.len() * thread / threads..groups.len() * (thread + 1) / threads];
                let join = &join;
                scope.spawn(move || mine.iter().map(|group| join(group)).collect())
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
            .collect()
    });
    let mut out = Vec::with_capacity(groups.len());
    for part in parts {
        out.extend(part?);
    }
    Ok(out)
}

/// The `pandas.DataFrame` of a result whose columns have the SQL types `types`, made by pyarrow.
pub fn data_frame<'py>(
    py: Python<'py>,
    types: &[LogicalType],
    schema: &SchemaRef,
    batches: Vec<RecordBatch>,
) -> PyResult<Bound<'py, PyAny>> {
    let (schema, batches) = py
        .detach(|| {
            let pandas = pandas_schema(types, schema);
            let batches = rechunk_map(schema, batches, ARROW_BATCH_ROWS, |batch| match &pandas {
                Some(pandas) => pandas_batch(types, pandas, &batch),
                None => Ok(batch),
            })?;
            Ok((pandas.unwrap_or_else(|| schema.clone()), batches))
        })
        .map_err(|e: ArrowError| error::raise(py, "InvalidInputException", e.to_string()))?;
    PyTable::try_new(batches, schema)?
        .into_pyarrow(py)?
        .call_method0("to_pandas")
}

/// The schema of a result's pandas frame, if some of its columns would be Python objects in pandas: those whose
/// types the C++ baseline gives pandas otherwise (`NumpyResultConversion`), HUGEINT, UHUGEINT and DECIMAL as doubles
/// and DATE as `datetime64[us]`. NumPy has no 128-bit integer and no decimal, so pyarrow makes a `decimal.Decimal` of
/// each such value (and a `datetime.date` of each date), which takes far longer than the query. The type doesn't
/// depend on the values, so a query gives the same dtype whatever its rows are; integers beyond 2^53 and decimals of
/// more digits are rounded. Values inside a nested type stay as they are.
fn pandas_schema(types: &[LogicalType], schema: &SchemaRef) -> Option<SchemaRef> {
    if types.iter().all(|ty| pandas_type(ty).is_none()) {
        return None;
    }
    let fields = schema
        .fields()
        .iter()
        .zip(types)
        .map(|(field, ty)| match pandas_type(ty) {
            Some(data_type) => Arc::new(field.as_ref().clone().with_data_type(data_type)),
            None => field.clone(),
        });
    Some(Arc::new(Schema::new_with_metadata(
        fields.collect::<Vec<_>>(),
        schema.metadata().clone(),
    )))
}

/// The Arrow type a column of `ty` takes for pandas, where it isn't its own ([`pandas_schema`]).
fn pandas_type(ty: &LogicalType) -> Option<DataType> {
    match ty.id() {
        LogicalTypeId::HugeInt | LogicalTypeId::UHugeInt | LogicalTypeId::Decimal => Some(DataType::Float64),
        LogicalTypeId::Date => Some(DataType::Timestamp(TimeUnit::Microsecond, None)),
        _ => None,
    }
}

/// `batch`, of a result whose columns have the SQL types `types`, in the [`pandas_schema`] `schema`.
fn pandas_batch(types: &[LogicalType], schema: &SchemaRef, batch: &RecordBatch) -> Result<RecordBatch, ArrowError> {
    let columns = batch
        .columns()
        .iter()
        .zip(types)
        .map(|(array, ty)| -> Result<ArrayRef, ArrowError> {
            Ok(match ty.id() {
                LogicalTypeId::HugeInt => Arc::new(
                    array
                        .as_primitive::<Decimal128Type>()
                        .unary::<_, Float64Type>(|v| v as f64),
                ),
                // the bits of the UHUGEINT, as a DECIMAL(38, 0)
                LogicalTypeId::UHugeInt => Arc::new(
                    array
                        .as_primitive::<Decimal128Type>()
                        .unary::<_, Float64Type>(|v| v as u128 as f64),
                ),
                _ => match pandas_type(ty) {
                    Some(data_type) => cast(array, &data_type)?,
                    None => array.clone(),
                },
            })
        });
    let options = RecordBatchOptions::new().with_row_count(Some(batch.num_rows()));
    RecordBatch::try_new_with_options(schema.clone(), columns.collect::<Result<_, _>>()?, &options)
}

/// A reader over `batches`, for `pyo3-arrow` to export.
pub fn reader(schema: SchemaRef, batches: Vec<RecordBatch>) -> Box<dyn RecordBatchReader + Send> {
    Box::new(RecordBatchIterator::new(batches.into_iter().map(Ok), schema))
}

/// What a connection's replacement scan looks names up in: the objects `register` named, and the Python frame that
/// called `execute`, for the statement it runs.
pub struct ScanState {
    /// the database of the connection, which a relation read by name must be of (weak: closing the connection lets it go)
    database: Weak<Database>,
    /// what `register` named, by lowercase name
    pub registered: Mutex<HashMap<String, Py<PyAny>>>,
    /// the objects a relation read when it was made, by lowercase name, while it runs
    pub scoped: Mutex<HashMap<String, Py<PyAny>>>,
    pub frame: Mutex<Option<Py<PyAny>>>,
    /// while `Some`, the objects found in the frame are kept here, so a relation can read them again later
    pub captured: Mutex<Option<HashMap<String, Py<PyAny>>>>,
    /// the numbers the statement running gave its objects in the scan's registry ([`crate::scan::release`])
    pub issued: Mutex<Vec<u64>>,
}

/// The rows a replacement scan reads in place of a table: column names, types and chunks.
pub type Rows = (Vec<String>, Vec<LogicalType>, Arc<Vec<DataChunk>>);

impl ScanState {
    pub fn new(database: Weak<Database>) -> Self {
        Self {
            database,
            registered: Mutex::default(),
            scoped: Mutex::default(),
            frame: Mutex::default(),
            captured: Mutex::default(),
            issued: Mutex::default(),
        }
    }

    /// The replacement scan for `name`: a scan of the Arrow-compatible Python object of that name, if there is one,
    /// which reads it when the query runs ([`crate::scan`]), or the query of a relation of that name. It runs while
    /// the binder runs, which is without the GIL, so it takes the GIL to look.
    pub fn scan(self: &Arc<Self>, name: &str) -> Option<pintaildb::Result<Replacement>> {
        Python::attach(|py| {
            let object = self.lookup(py, name)?;
            Some(self.replace(py, name, object))
        })
    }

    /// What reads `object` in place of the table `name`.
    fn replace(
        self: &Arc<Self>,
        py: Python<'_>,
        name: &str,
        object: Bound<'_, PyAny>,
    ) -> pintaildb::Result<Replacement> {
        if let Ok(relation) = object.cast::<PyRelation>() {
            return self.relation(py, name, relation.get());
        }
        if let Ok(frame) = object.cast::<PyFrame>() {
            return self.frame(py, name, frame.get());
        }
        Ok(crate::scan::replacement(name, object.unbind(), &self.issued))
    }

    /// A frame read by name: its query, as for a relation ([`Self::relation`]). Not through its Arrow stream, which
    /// would run it on its connection, which may be the one binding now, and so wait for itself.
    fn frame(self: &Arc<Self>, py: Python<'_>, name: &str, frame: &PyFrame) -> pintaildb::Result<Replacement> {
        let (connection, sql, objects) = frame.source_for(py, self).map_err(|error| {
            Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "Python Object \"{name}\" of type \"Frame\" not suitable for replacement scan.\n{}",
                    error.value(py)
                ),
            )
        })?;
        self.query(name, "Frame", connection.get(), sql, objects)
    }

    /// A relation read by name, as the C++ baseline reads one (`PythonRelationRef`): its query, bound in place of the
    /// name, where the names of the objects it read when it was made stand for those objects. Not through its rows,
    /// which would run it on its connection, which may be the one binding now, and so wait for itself. Only on a
    /// connection to the relation's database: its names mean nothing in another one.
    fn relation(self: &Arc<Self>, py: Python<'_>, name: &str, relation: &PyRelation) -> pintaildb::Result<Replacement> {
        let (connection, sql, objects, has_values) = relation.source();
        if has_values {
            return Err(unsuitable(
                name,
                "Relation",
                "The relation was made with params=, and a query that names it can't take those values yet.",
            ));
        }
        let objects = objects.iter().map(|(k, v)| (k.clone(), v.clone_ref(py))).collect();
        self.query(name, "Relation", connection.get(), sql.to_string(), objects)
    }

    /// `sql`, the query of a relation or frame of `connection` named `name`, bound in place of the name, where the
    /// names of `objects` stand for those objects.
    fn query(
        self: &Arc<Self>,
        name: &str,
        kind: &str,
        connection: &PyConnection,
        sql: String,
        objects: HashMap<String, Py<PyAny>>,
    ) -> pintaildb::Result<Replacement> {
        let what = kind.to_lowercase();
        if connection.closed.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(unsuitable(
                name,
                kind,
                &format!("The connection the {what} was built on is closed, so it cannot be read."),
            ));
        }
        let theirs = lock(&connection.database).clone();
        let same = match (&theirs, self.database.upgrade()) {
            (Some(theirs), Some(ours)) => theirs.same_database(&ours),
            _ => false,
        };
        if !same {
            let subject = match theirs
                .as_ref()
                .and_then(|database| database.path().map(Path::to_path_buf))
            {
                Some(path) => format!("the database \"{}\"", path.display()),
                None => "an in-memory database".to_string(),
            };
            return Err(unsuitable(
                name,
                kind,
                &format!("The {what} reads {subject} and cannot be read on a connection to another database."),
            ));
        }
        // the objects are seen only inside its query: a name there may mean something else outside
        let state = self.clone();
        let scope: ReplacementScan = Arc::new(move |name: &str| {
            let object = objects.get(&name.to_lowercase())?;
            Some(Python::attach(|py| state.replace(py, name, object.bind(py).clone())))
        });
        Ok(Replacement::Query {
            sql,
            scope: Some(scope),
        })
    }

    /// The Python object `name` stands for: one `register` named (in any case), else one the running relation
    /// read when it was made, else a local, then a global, of the calling frame, if it can be read as Arrow.
    fn lookup<'py>(&self, py: Python<'py>, name: &str) -> Option<Bound<'py, PyAny>> {
        let key = name.to_lowercase();
        if let Some(object) = lock(&self.registered).get(&key) {
            return Some(object.bind(py).clone());
        }
        if let Some(object) = lock(&self.scoped).get(&key) {
            return Some(object.bind(py).clone());
        }
        let frame = lock(&self.frame).as_ref()?.bind(py).clone();
        for scope in ["f_locals", "f_globals"] {
            let Ok(variables) = frame.getattr(scope) else {
                continue;
            };
            if let Ok(object) = variables.get_item(name)
                && readable(&object)
            {
                if let Some(captured) = lock(&self.captured).as_mut() {
                    captured.insert(key, object.clone().unbind());
                }
                return Some(object);
            }
        }
        None
    }
}

/// The error for a relation or frame (`kind`) named `name` that a query can't read, for the reason `why`.
fn unsuitable(name: &str, kind: &str, why: &str) -> Error {
    Error::new(
        ErrorKind::InvalidInput,
        format!("Python Object \"{name}\" of type \"{kind}\" not suitable for replacement scan.\n{why}"),
    )
}

/// Whether `object` is something the scan reads: anything with an Arrow PyCapsule method (pyarrow tables, batches
/// and readers, Polars and recent pandas frames), a pandas DataFrame, or a Polars LazyFrame.
pub fn readable(object: &Bound<'_, PyAny>) -> bool {
    crate::scan::kind(object).is_some()
}

/// The top-level package and the name of `object`'s class.
pub fn class_path(object: &Bound<'_, PyAny>) -> Option<(String, String)> {
    let class = object.get_type();
    let module: String = class.getattr("__module__").ok()?.extract().ok()?;
    let name: String = class.getattr("__name__").ok()?.extract().ok()?;
    let package = module.split('.').next().unwrap_or_default().to_owned();
    Some((package, name))
}

/// All the record batches of `object`.
pub fn read(py: Python<'_>, object: &Bound<'_, PyAny>) -> PyResult<(SchemaRef, Vec<RecordBatch>)> {
    let mut object = object.clone();
    match class_path(&object) {
        Some((package, name)) if package == "polars" && name == "LazyFrame" => {
            object = object.call_method0("collect")?;
        }
        Some((package, name))
            if package == "pandas" && name == "DataFrame" && !object.hasattr("__arrow_c_stream__")? =>
        {
            let kwargs = PyDict::new(py);
            kwargs.set_item("preserve_index", false)?;
            object = py
                .import("pyarrow")?
                .getattr("Table")?
                .call_method("from_pandas", (object,), Some(&kwargs))?;
        }
        _ => {}
    }
    let reader = object.extract::<AnyRecordBatch>()?.into_reader()?;
    let schema = reader.schema();
    let batches = reader
        .collect::<Result<Vec<_>, ArrowError>>()
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
    Ok((schema, batches))
}

/// Record batches as the rows a replacement scan gives.
pub fn rows(schema: &SchemaRef, batches: &[RecordBatch]) -> pintaildb::Result<Rows> {
    let names = schema.fields().iter().map(|f| f.name().clone()).collect();
    let types = schema
        .fields()
        .iter()
        .map(|f| pintaildb::arrow_logical_type(f.data_type()))
        .collect::<pintaildb::Result<Vec<_>>>()?;
    let mut chunks = Vec::new();
    for batch in batches {
        chunks.extend(pintaildb::arrow_chunks(batch)?);
    }
    Ok((names, types, Arc::new(chunks)))
}

#[cfg(test)]
mod tests {
    use super::rechunk;
    use pintaildb::arrow::array::{ArrayRef, Int32Array};
    use pintaildb::arrow::datatypes::{DataType, Field, Schema};
    use pintaildb::arrow::record_batch::RecordBatch;
    use std::sync::Arc;

    #[test]
    fn rechunks() {
        let schema = Arc::new(Schema::new(vec![Field::new("i", DataType::Int32, false)]));
        let batch = |range: std::ops::Range<i32>| {
            let column: ArrayRef = Arc::new(Int32Array::from_iter_values(range));
            RecordBatch::try_new(schema.clone(), vec![column]).unwrap()
        };
        let out = rechunk(&schema, vec![batch(0..3), batch(3..7), batch(7..8)], 3).unwrap();
        assert_eq!(out.iter().map(RecordBatch::num_rows).collect::<Vec<_>>(), [3, 3, 2]);
        let empty = rechunk(&schema, vec![], 3).unwrap();
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].num_rows(), 0);
    }
}
