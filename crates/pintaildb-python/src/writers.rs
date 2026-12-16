//! `Relation.write_csv` / `to_csv` and `write_parquet` / `to_parquet`: the relation's query written to a file with
//! `COPY (query) TO 'file' (options)`, its keyword arguments made `COPY` options as the C++ baseline's package makes
//! them, with the same checks of their types and the same messages.

use crate::error;
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyInt, PyList, PyMapping, PyString};

/// The keyword arguments `write_csv` takes.
pub const CSV_ARGUMENTS: &[&str] = &[
    "sep",
    "na_rep",
    "header",
    "quotechar",
    "escapechar",
    "date_format",
    "timestamp_format",
    "quoting",
    "encoding",
    "compression",
    "overwrite",
    "per_thread_output",
    "use_tmp_file",
    "partition_by",
    "write_partition_columns",
];

/// The keyword arguments `write_parquet` takes.
pub const PARQUET_ARGUMENTS: &[&str] = &[
    "compression",
    "field_ids",
    "row_group_size_bytes",
    "row_group_size",
    "overwrite",
    "per_thread_output",
    "use_tmp_file",
    "partition_by",
    "write_partition_columns",
    "append",
    "filename_pattern",
    "file_size_bytes",
];

/// The `COPY` options of one call, and whether an existing file must be refused (`overwrite=False`).
pub struct CopyOptions<'py> {
    py: Python<'py>,
    /// the method, as the messages name it: `to_csv` or `to_parquet`
    method: &'static str,
    kwargs: Option<Bound<'py, PyDict>>,
    pub options: Vec<(&'static str, String)>,
    pub refuse_existing: bool,
}

/// A text as a SQL string literal.
pub fn string_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn is_int(value: &Bound<'_, PyAny>) -> bool {
    value.is_instance_of::<PyInt>() && !value.is_instance_of::<PyBool>()
}

impl<'py> CopyOptions<'py> {
    /// Checks that `kwargs` names only `allowed` arguments, as Python checks a signature's.
    pub fn new(
        py: Python<'py>,
        method: &'static str,
        python_name: &str,
        allowed: &[&str],
        kwargs: Option<&Bound<'py, PyDict>>,
        format: &str,
    ) -> PyResult<Self> {
        if let Some(kwargs) = kwargs {
            for key in kwargs.keys() {
                let key: String = key.extract()?;
                if !allowed.contains(&key.as_str()) {
                    return Err(pyo3::exceptions::PyTypeError::new_err(format!(
                        "{python_name}() got an unexpected keyword argument '{key}'"
                    )));
                }
            }
        }
        Ok(Self {
            py,
            method,
            kwargs: kwargs.cloned(),
            options: vec![("FORMAT", format.to_string())],
            refuse_existing: false,
        })
    }

    /// The argument `name`, if it was given and isn't `None`.
    pub fn get(&self, name: &str) -> PyResult<Option<Bound<'py, PyAny>>> {
        let Some(kwargs) = &self.kwargs else { return Ok(None) };
        Ok(kwargs.get_item(name)?.filter(|value| !value.is_none()))
    }

    fn refuse(&self, message: impl Into<String>) -> PyErr {
        error::raise(self.py, "InvalidInputException", message)
    }

    fn wrong_type(&self, argument: &str, what: &str) -> PyErr {
        self.refuse(format!("{} only accepts '{argument}' as {what}", self.method))
    }

    /// A string argument, quoted.
    pub fn string(&mut self, argument: &str, option: &'static str) -> PyResult<()> {
        let Some(value) = self.get(argument)? else {
            return Ok(());
        };
        if !value.is_instance_of::<PyString>() {
            return Err(self.wrong_type(argument, "a string"));
        }
        let text: String = value.extract()?;
        self.options.push((option, string_literal(&text)));
        Ok(())
    }

    /// A boolean argument.
    pub fn boolean(&mut self, argument: &str, option: &'static str) -> PyResult<()> {
        if let Some(value) = self.boolean_value(argument)? {
            self.options.push((option, value.to_string()));
        }
        Ok(())
    }

    fn boolean_value(&self, argument: &str) -> PyResult<Option<bool>> {
        let Some(value) = self.get(argument)? else {
            return Ok(None);
        };
        if !value.is_instance_of::<PyBool>() {
            return Err(self.wrong_type(argument, "a boolean"));
        }
        Ok(Some(value.extract()?))
    }

    /// `overwrite`: `OVERWRITE_OR_IGNORE`, and with `False` an existing single file is refused, which `COPY` would
    /// replace.
    pub fn overwrite(&mut self) -> PyResult<()> {
        if let Some(overwrite) = self.boolean_value("overwrite")? {
            self.options.push(("OVERWRITE_OR_IGNORE", overwrite.to_string()));
            self.refuse_existing = !overwrite;
        }
        Ok(())
    }

    /// An integer argument, or with `or_text` a string too (a size such as `'10MB'`, or `'auto'`).
    pub fn integer(&mut self, argument: &str, option: &'static str, or_text: Option<&str>) -> PyResult<()> {
        let Some(value) = self.get(argument)? else {
            return Ok(());
        };
        if is_int(&value) {
            self.options.push((option, value.str()?.extract()?));
        } else if or_text.is_some() && value.is_instance_of::<PyString>() {
            let text: String = value.extract()?;
            self.options.push((option, string_literal(&text)));
        } else {
            return Err(self.wrong_type(argument, or_text.unwrap_or("an integer")));
        }
        Ok(())
    }

    /// `partition_by`: a list of column names.
    pub fn partition_by(&mut self) -> PyResult<()> {
        let Some(value) = self.get("partition_by")? else {
            return Ok(());
        };
        let names: Option<Vec<String>> = value.cast::<PyList>().ok().and_then(|list| {
            list.iter()
                .map(|item| item.is_instance_of::<PyString>().then(|| item.extract().ok()).flatten())
                .collect()
        });
        let Some(names) = names else {
            return Err(self.wrong_type("partition_by", "a list of strings"));
        };
        let quoted: Vec<String> = names
            .iter()
            .map(|name| format!("\"{}\"", name.replace('"', "\"\"")))
            .collect();
        self.options.push(("PARTITION_BY", format!("({})", quoted.join(", "))));
        Ok(())
    }

    /// `quoting`: `'ALL'` / `'FORCE'` or `csv.QUOTE_ALL`, which quote every value.
    pub fn quoting(&mut self) -> PyResult<()> {
        let Some(value) = self.get("quoting")? else {
            return Ok(());
        };
        if value.is_instance_of::<PyString>() {
            let text: String = value.extract()?;
            if !matches!(text.to_lowercase().as_str(), "force" | "all") {
                return Err(
                    self.refuse("to_csv 'quoting' supported options are ALL or FORCE (both set FORCE_QUOTE=True)")
                );
            }
        } else if is_int(&value) {
            if value.extract::<i64>().ok() != Some(1) {
                return Err(self.refuse("Only csv.QUOTE_ALL is a supported option for 'quoting' currently"));
            }
        } else {
            return Err(self.refuse("to_csv only accepts 'quoting' as a string or a constant from the 'csv' package"));
        }
        self.options.push(("FORCE_QUOTE", "*".to_string()));
        Ok(())
    }

    /// `encoding`: UTF-8 is the only one.
    pub fn encoding(&mut self) -> PyResult<()> {
        let Some(value) = self.get("encoding")? else {
            return Ok(());
        };
        if !value.is_instance_of::<PyString>() {
            return Err(self.wrong_type("encoding", "a string"));
        }
        let text: String = value.extract()?;
        if !matches!(text.to_lowercase().as_str(), "utf-8" | "utf8") {
            return Err(self.refuse("The only supported encoding option is 'UTF8"));
        }
        Ok(())
    }

    /// `field_ids`: a dictionary of field ids (nested for nested columns), or `'auto'`.
    pub fn field_ids(&mut self) -> PyResult<()> {
        let Some(value) = self.get("field_ids")? else {
            return Ok(());
        };
        if let Ok(mapping) = value.cast::<PyMapping>() {
            let text = self.field_id_struct(mapping)?;
            self.options.push(("FIELD_IDS", text));
        } else if value.is_instance_of::<PyString>() {
            let text: String = value.extract()?;
            self.options.push(("FIELD_IDS", string_literal(&text)));
        } else {
            return Err(self.refuse("to_parquet only accepts 'field_ids' as a dictionary or 'auto'"));
        }
        Ok(())
    }

    fn field_id_struct(&self, mapping: &Bound<'py, PyMapping>) -> PyResult<String> {
        let mut entries = Vec::new();
        for item in mapping.items()?.iter() {
            let (key, value): (Bound<'py, PyAny>, Bound<'py, PyAny>) = item.extract()?;
            if !key.is_instance_of::<PyString>() {
                return Err(self.refuse("NestedDictToStruct only accepts a dictionary with string keys"));
            }
            let key: String = key.extract()?;
            let value = if let Ok(nested) = value.cast::<PyMapping>() {
                self.field_id_struct(nested)?
            } else if is_int(&value) {
                value.str()?.extract()?
            } else {
                return Err(self.refuse(
                    "NestedDictToStruct only accepts a dictionary with integer values or nested dictionaries",
                ));
            };
            entries.push(format!("{}: {value}", string_literal(&key)));
        }
        Ok(format!("{{{}}}", entries.join(", ")))
    }

    /// Whether the write makes one file, which `overwrite=False` refuses to replace.
    pub fn single_file(&self) -> bool {
        !self.options.iter().any(|(name, value)| {
            matches!(*name, "PARTITION_BY" | "FILE_SIZE_BYTES" | "APPEND")
                || (*name == "PER_THREAD_OUTPUT" && value == "true")
        })
    }

    /// The options as `COPY` lists them.
    pub fn listed(&self) -> String {
        self.options
            .iter()
            .map(|(name, value)| format!("{name} {value}"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The options of `write_csv(file_name, **kwargs)`.
pub fn csv_options<'py>(
    py: Python<'py>,
    python_name: &str,
    kwargs: Option<&Bound<'py, PyDict>>,
) -> PyResult<CopyOptions<'py>> {
    let mut o = CopyOptions::new(py, "to_csv", python_name, CSV_ARGUMENTS, kwargs, "csv")?;
    o.string("sep", "DELIMITER")?;
    o.string("na_rep", "NULL")?;
    o.boolean("header", "HEADER")?;
    o.string("quotechar", "QUOTE")?;
    o.string("escapechar", "ESCAPE")?;
    o.string("date_format", "DATEFORMAT")?;
    o.string("timestamp_format", "TIMESTAMPFORMAT")?;
    o.quoting()?;
    o.encoding()?;
    o.string("compression", "COMPRESSION")?;
    o.overwrite()?;
    o.boolean("per_thread_output", "PER_THREAD_OUTPUT")?;
    o.boolean("use_tmp_file", "USE_TMP_FILE")?;
    o.partition_by()?;
    o.boolean("write_partition_columns", "WRITE_PARTITION_COLUMNS")?;
    Ok(o)
}

/// The options of `write_parquet(file_name, **kwargs)`.
pub fn parquet_options<'py>(
    py: Python<'py>,
    python_name: &str,
    kwargs: Option<&Bound<'py, PyDict>>,
) -> PyResult<CopyOptions<'py>> {
    let mut o = CopyOptions::new(py, "to_parquet", python_name, PARQUET_ARGUMENTS, kwargs, "parquet")?;
    o.string("compression", "COMPRESSION")?;
    o.field_ids()?;
    o.integer(
        "row_group_size_bytes",
        "ROW_GROUP_SIZE_BYTES",
        Some("an integer or 'auto' string"),
    )?;
    o.integer("row_group_size", "ROW_GROUP_SIZE", None)?;
    o.partition_by()?;
    o.boolean("write_partition_columns", "WRITE_PARTITION_COLUMNS")?;
    o.boolean("append", "APPEND")?;
    o.overwrite()?;
    o.boolean("per_thread_output", "PER_THREAD_OUTPUT")?;
    o.boolean("use_tmp_file", "USE_TMP_FILE")?;
    o.string("filename_pattern", "FILENAME_PATTERN")?;
    o.integer("file_size_bytes", "FILE_SIZE_BYTES", Some("an integer or string"))?;
    Ok(o)
}
