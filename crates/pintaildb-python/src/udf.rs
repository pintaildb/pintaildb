//! Python functions as SQL scalar functions (`Connection.create_function`). The engine calls a function a chunk at
//! a time (`ScalarUdfExecutor`); the chunk goes to Python as Arrow. A `native` function is called once per row
//! with Python values; an `arrow` function once per chunk with `pyarrow` arrays. Results come back as Arrow
//! (through pyarrow) and are written into the result vector with `pintaildb::arrow_into_vector`. No `Value` per row.

use crate::convert;
use crate::pytypes::PyTypes;
use pintaildb::arrow::array::{Array, ArrayRef};
use pintaildb::arrow::compute::concat;
use pintaildb::arrow::datatypes::DataType;
use pintaildb::udf::{ScalarUdf, ScalarUdfBindInput, ScalarUdfExecutor, Vector};
use pintaildb::{DataChunk, Error, ErrorKind, LogicalType, LogicalTypeId};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyTuple};
use pyo3_arrow::input::AnyArray;
use pyo3_arrow::{PyArray, PyDataType};
use std::sync::Arc;

/// How a Python function is called.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// once per row, with Python values
    Native,
    /// once per chunk, with a `pyarrow.Array` per argument
    Arrow,
}

/// A Python function registered as a scalar function.
pub struct PythonFunction {
    pub name: String,
    pub function: Py<PyAny>,
    pub kind: Kind,
    pub return_type: LogicalType,
    /// call the function on rows with NULL arguments too (`null_handling="special"`)
    pub special_handling: bool,
    /// a row whose call raises is NULL (`exception_handling="return_null"`), for native functions
    pub return_null_on_error: bool,
}

/// What the engine runs: the function, shared by every call it binds.
pub struct Udf(pub Arc<PythonFunction>);

impl ScalarUdf for Udf {
    fn bind(&self, _input: &ScalarUdfBindInput<'_>) -> pintaildb::Result<Arc<dyn ScalarUdfExecutor>> {
        Ok(Arc::new(Executor(self.0.clone())))
    }
}

struct Executor(Arc<PythonFunction>);

impl ScalarUdfExecutor for Executor {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> pintaildb::Result<()> {
        let function = &self.0;
        let rows = arguments.len();
        let types: Vec<LogicalType> = arguments.columns().iter().map(|c| c.logical_type().clone()).collect();
        let names: Vec<String> = (0..types.len()).map(|i| format!("arg{i}")).collect();
        let schema = Arc::new(pintaildb::arrow_schema_of(&names, &types));
        let batch = pintaildb::chunk_batch(&mut arguments.clone(), &schema, &types)?;
        // the engine's worker threads run without the GIL; each call takes it
        let array = Python::attach(|py| match function.kind {
            Kind::Native => function.call_native(py, batch.columns(), &types, rows),
            Kind::Arrow => function.call_arrow(py, batch.columns(), &schema, rows),
        })
        .map_err(|e| Python::attach(|py| python_error(py, &function.name, &e)))?;
        pintaildb::arrow_into_vector(&array, result)
    }
}

/// A Python exception as the error of the query that called `name`.
fn python_error(py: Python<'_>, name: &str, error: &PyErr) -> Error {
    let kind = error.get_type(py).name().map(|n| n.to_string()).unwrap_or_default();
    Error::new(
        ErrorKind::InvalidInput,
        format!(
            "Python exception occurred while executing the UDF '{name}': {kind}: {}",
            error.value(py)
        ),
    )
}

/// The Arrow type a result of SQL type `ty` travels back from Python in. Types Arrow carries as text (UUID, ...)
/// travel as text and are cast on arrival.
fn transport_type(ty: &LogicalType) -> DataType {
    pintaildb::arrow_type(ty)
}

impl PythonFunction {
    fn call_native(
        &self,
        py: Python<'_>,
        columns: &[ArrayRef],
        types: &[LogicalType],
        rows: usize,
    ) -> PyResult<ArrayRef> {
        let t = PyTypes::new(py)?;
        let values = columns
            .iter()
            .zip(types)
            .map(|(array, ty)| convert::column(&t, ty, array.as_ref()))
            .collect::<PyResult<Vec<_>>>()?;
        let transport = transport_type(&self.return_type);
        let as_text = transport == DataType::Utf8 && self.return_type.id() != LogicalTypeId::Varchar;
        let function = self.function.bind(py);
        let mut out = Vec::with_capacity(rows);
        for row in 0..rows {
            if !self.special_handling && columns.iter().any(|c| c.is_null(row)) {
                out.push(py.None());
                continue;
            }
            let args = PyTuple::new(py, values.iter().map(|column| column[row].clone_ref(py)))?;
            match function.call1(args) {
                Ok(value) if as_text && !value.is_none() => out.push(value.str()?.into_any().unbind()),
                Ok(value) => out.push(value.unbind()),
                Err(_) if self.return_null_on_error => out.push(py.None()),
                Err(e) => return Err(e),
            }
        }
        let pyarrow = py.import("pyarrow")?;
        let kwargs = PyDict::new(py);
        kwargs.set_item("type", PyDataType::new(transport).into_pyarrow(py)?)?;
        let array = pyarrow.call_method("array", (PyList::new(py, out)?,), Some(&kwargs))?;
        let array = array.extract::<PyArray>()?.into_inner().0;
        Ok(array)
    }

    fn call_arrow(
        &self,
        py: Python<'_>,
        columns: &[ArrayRef],
        schema: &pintaildb::arrow::datatypes::SchemaRef,
        rows: usize,
    ) -> PyResult<ArrayRef> {
        let args = columns
            .iter()
            .zip(schema.fields())
            .map(|(array, field)| Ok(PyArray::new(array.clone(), field.clone()).to_pyarrow(py)?.unbind()))
            .collect::<PyResult<Vec<_>>>()?;
        let returned = self.function.bind(py).call1(PyTuple::new(py, args)?)?;
        let chunks = returned.extract::<AnyArray>()?.into_chunked_array()?.into_inner().0;
        let array = match chunks.len() {
            1 => chunks.into_iter().next().expect("one chunk"),
            0 => pintaildb::arrow::array::new_empty_array(&transport_type(&self.return_type)),
            _ => {
                let parts: Vec<&dyn Array> = chunks.iter().map(|c| c.as_ref()).collect();
                concat(&parts).map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?
            }
        };
        if array.len() != rows {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "the function returned {} values for {rows} rows",
                array.len()
            )));
        }
        Ok(array)
    }
}

/// The SQL type a Python annotation or type spec stands for, as SQL type text: `int` is BIGINT, `str` VARCHAR,
/// `list[int]` BIGINT[], a string is itself.
pub fn type_text(spec: &Bound<'_, PyAny>) -> PyResult<String> {
    let py = spec.py();
    if let Ok(text) = spec.extract::<String>() {
        return Ok(text);
    }
    let typing = py.import("typing")?;
    let origin = typing.call_method1("get_origin", (spec,))?;
    if !origin.is_none() {
        let args = typing.call_method1("get_args", (spec,))?;
        let builtins = py.import("builtins")?;
        if origin.is(&builtins.getattr("list")?) && args.len()? == 1 {
            return Ok(format!("{}[]", type_text(&args.get_item(0)?)?));
        }
    }
    let name = |module: &str, attr: &str| -> PyResult<bool> { Ok(spec.is(&py.import(module)?.getattr(attr)?)) };
    let text = if name("builtins", "bool")? {
        "BOOLEAN"
    } else if name("builtins", "int")? {
        "BIGINT"
    } else if name("builtins", "float")? {
        "DOUBLE"
    } else if name("builtins", "str")? {
        "VARCHAR"
    } else if name("builtins", "bytes")? {
        "BLOB"
    } else if name("datetime", "datetime")? {
        "TIMESTAMP"
    } else if name("datetime", "date")? {
        "DATE"
    } else if name("datetime", "time")? {
        "TIME"
    } else if name("datetime", "timedelta")? {
        "INTERVAL"
    } else if name("uuid", "UUID")? {
        "UUID"
    } else {
        return Err(pyo3::exceptions::PyTypeError::new_err(format!(
            "{} has no SQL type: give the type as a string, such as \"INTEGER\"",
            spec.repr()?
        )));
    };
    Ok(text.to_owned())
}
