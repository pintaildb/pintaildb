//! `sqlite_scan(file, table)`: the rows of a table as typed vectors.

use std::sync::Arc;

use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
use pintaildb_core::function::cast::{CastMode, cast_vector};
use pintaildb_core::function::udf::{TableUdf, TableUdfBindInput, TableUdfBinding, TableUdfRun, TableUdfScan};

use crate::btree::{Rows, Stored, estimate_rows};
use crate::file::{SqliteFile, TextEncoding};
use crate::schema::{Column, Default, Place, Table, decode_text, find_table};

/// A chunk ends early once its texts and blobs take this much.
const MAX_CHUNK_BYTES: usize = 16 << 20;

/// `sqlite_scan(file, table, all_varchar := false)`.
pub struct SqliteScan;

struct BoundScan {
    file: Arc<SqliteFile>,
    path: String,
    table: Table,
    all_varchar: bool,
}

fn read_table(file: &SqliteFile, name: &str, all_varchar: bool) -> Result<Table> {
    let mut table = find_table(file, name)?;
    if all_varchar {
        for column in &mut table.columns {
            column.ty = LogicalType::VARCHAR;
        }
    }
    Ok(table)
}

impl TableUdf for SqliteScan {
    fn files(&self, input: &TableUdfBindInput) -> Vec<String> {
        // the second argument is the table
        let path = input.parameters.first().filter(|path| !path.is_null());
        path.and_then(|path| path.try_to_string().ok()).into_iter().collect()
    }

    fn bind(&self, input: TableUdfBindInput) -> Result<TableUdfBinding> {
        if input.parameters.iter().any(Value::is_null) {
            return Err(Error::new(
                ErrorKind::Binder,
                "sqlite_scan needs a file and a table, not NULL",
            ));
        }
        let path = pintaildb_core::execution::file_system::expand_path(&input.parameters[0].try_to_string()?);
        let name = input.parameters[1].try_to_string()?;
        let all_varchar = input
            .named_parameters
            .iter()
            .any(|(name, value)| name == "all_varchar" && matches!(value.data(), ValueData::Bool(true)));
        let file = Arc::new(SqliteFile::open(&path)?);
        let table = read_table(&file, &name, all_varchar)?;
        let rows = estimate_rows(&file, table.root)?;
        file.check_unchanged()?;
        Ok(TableUdfBinding {
            names: table.columns.iter().map(|column| column.name.clone()).collect(),
            types: table.columns.iter().map(|column| column.ty.clone()).collect(),
            cardinality: Some((rows, false)),
            scan: Arc::new(BoundScan {
                file,
                path,
                table,
                all_varchar,
            }),
        })
    }
}

impl TableUdfScan for BoundScan {
    fn init(&self, column_ids: &[usize]) -> Result<Box<dyn TableUdfRun>> {
        // a prepared statement runs long after its bind
        let (file, root) = if self.file.is_newest() {
            (self.file.clone(), self.table.root)
        } else {
            let file = SqliteFile::open(&self.path)?;
            let table = read_table(&file, &self.table.name, self.all_varchar)?;
            if table.columns != self.table.columns || table.without_rowid != self.table.without_rowid {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "The SQLite table \"{}\" has other columns than when the statement was prepared. Prepare it again",
                        self.table.name
                    ),
                ));
            }
            (Arc::new(file), table.root)
        };
        let columns: Vec<Option<Column>> = column_ids
            .iter()
            .map(|&id| self.table.columns.get(id).cloned())
            .collect();
        // the columns in the order the record has them
        let mut in_record: Vec<(usize, usize)> = columns
            .iter()
            .enumerate()
            .filter_map(|(output, column)| match column.as_ref()?.place {
                Place::Record(place) => Some((place, output)),
                Place::Rowid => None,
            })
            .collect();
        in_record.sort_unstable();
        Ok(Box::new(ScanRun {
            rows: Rows::new(root, self.table.without_rowid),
            table: self.table.name.clone(),
            all_varchar: self.all_varchar,
            places: in_record.iter().map(|&(place, _)| place).collect(),
            outputs: in_record.iter().map(|&(_, output)| output).collect(),
            columns,
            file,
            done: false,
        }))
    }
}

struct ScanRun {
    file: Arc<SqliteFile>,
    rows: Rows,
    table: String,
    all_varchar: bool,
    /// the columns of the scan; `None` for one that only counts rows
    columns: Vec<Option<Column>>,
    /// the places in the record that are read, and the column of the scan each goes to
    places: Vec<usize>,
    outputs: Vec<usize>,
    done: bool,
}

/// The values of a column for the rows of a chunk.
enum Values {
    Integers(Vec<i64>),
    Reals(Vec<f64>),
    Booleans(Vec<bool>),
    /// the bytes of all, and where those of each row end. A DATE or TIMESTAMP is cast from its text.
    Bytes {
        bytes: Vec<u8>,
        ends: Vec<usize>,
    },
}

struct Builder {
    values: Values,
    nulls: Vec<usize>,
}

impl Builder {
    fn new(ty: &LogicalType) -> Builder {
        let values = match ty.id() {
            LogicalTypeId::BigInt => Values::Integers(Vec::with_capacity(STANDARD_VECTOR_SIZE)),
            LogicalTypeId::Double => Values::Reals(Vec::with_capacity(STANDARD_VECTOR_SIZE)),
            LogicalTypeId::Boolean => Values::Booleans(Vec::with_capacity(STANDARD_VECTOR_SIZE)),
            _ => Values::Bytes {
                bytes: Vec::new(),
                ends: Vec::with_capacity(STANDARD_VECTOR_SIZE),
            },
        };
        Builder {
            values,
            nulls: Vec::new(),
        }
    }

    fn push_null(&mut self) {
        let row = match &mut self.values {
            Values::Integers(values) => {
                values.push(0);
                values.len()
            }
            Values::Reals(values) => {
                values.push(0.0);
                values.len()
            }
            Values::Booleans(values) => {
                values.push(false);
                values.len()
            }
            Values::Bytes { bytes, ends } => {
                ends.push(bytes.len());
                ends.len()
            }
        };
        self.nulls.push(row - 1);
    }

    fn bytes(&self) -> usize {
        match &self.values {
            Values::Bytes { bytes, .. } => bytes.len(),
            _ => 0,
        }
    }

    /// Adds `value`; `false` if the column's type has no such value.
    fn push(&mut self, value: Stored<'_>, ty: &LogicalType, encoding: TextEncoding, all_varchar: bool) -> bool {
        match (&mut self.values, value) {
            (_, Stored::Null) => self.push_null(),
            (Values::Integers(values), Stored::Integer(value)) => values.push(value),
            (Values::Reals(values), Stored::Real(value)) => values.push(value),
            // SQLite stores a REAL without a fraction as an integer
            (Values::Reals(values), Stored::Integer(value)) => values.push(value as f64),
            (Values::Booleans(values), Stored::Integer(value @ (0 | 1))) => values.push(value == 1),
            (Values::Bytes { bytes, ends }, value) => {
                let timed = matches!(ty.id(), LogicalTypeId::Date | LogicalTypeId::Timestamp);
                match value {
                    Stored::Text(text) => match decode_text(text, encoding) {
                        Some(text) => bytes.extend_from_slice(text.as_bytes()),
                        None => return false,
                    },
                    // a number can be seconds, milliseconds or days: only who wrote it knows
                    _ if timed => return false,
                    Stored::Integer(value) => bytes.extend_from_slice(value.to_string().as_bytes()),
                    Stored::Real(value) => bytes.extend_from_slice(format!("{value:?}").as_bytes()),
                    Stored::Blob(blob) if ty.id() == LogicalTypeId::Blob || std::str::from_utf8(blob).is_ok() => {
                        bytes.extend_from_slice(blob);
                    }
                    Stored::Blob(blob) if all_varchar => {
                        // as a BLOB is shown
                        for &byte in blob {
                            if matches!(byte, b' '..=b'~') && byte != b'\\' {
                                bytes.push(byte);
                            } else {
                                bytes.extend_from_slice(format!("\\x{byte:02X}").as_bytes());
                            }
                        }
                    }
                    Stored::Blob(_) | Stored::Null => return false,
                }
                ends.push(bytes.len());
            }
            _ => return false,
        }
        true
    }

    fn finish(self, ty: &LogicalType, rows: usize) -> Result<Vector> {
        let texts = matches!(ty.id(), LogicalTypeId::Date | LogicalTypeId::Timestamp);
        let mut vector = Vector::new(if texts { LogicalType::VARCHAR } else { ty.clone() }, rows);
        match self.values {
            Values::Integers(values) => vector.data_mut::<i64>()[..rows].copy_from_slice(&values),
            Values::Reals(values) => vector.data_mut::<f64>()[..rows].copy_from_slice(&values),
            Values::Booleans(values) => vector.data_mut::<bool>()[..rows].copy_from_slice(&values),
            Values::Bytes { bytes, ends } => vector.set_strs_owned(bytes, &ends),
        }
        for row in self.nulls {
            vector.set_null(row, true);
        }
        if texts {
            let mut result = Vector::new(ty.clone(), rows);
            cast_vector(&vector, &mut result, rows, CastMode::Strict)?;
            return Ok(result);
        }
        Ok(vector)
    }
}

/// What to do about a value that does not fit.
const ADVICE: &str = "SQLite does not hold a column to its type. Read every column as text with all_varchar: \
                      sqlite_scan(file, table, all_varchar = true), or ATTACH ... (TYPE sqlite, ALL_VARCHAR true)";

fn mismatch(table: &str, column: &Column, value: Stored<'_>) -> Error {
    let found = match value {
        Stored::Null => "NULL".to_string(),
        Stored::Integer(value) => format!("the integer {value}"),
        Stored::Real(value) => format!("the number {value:?}"),
        Stored::Text(text) => match std::str::from_utf8(text) {
            Ok(text) => format!("the text '{}'", text.chars().take(50).collect::<String>()),
            Err(_) => "a text that is not valid".to_string(),
        },
        Stored::Blob(blob) => format!("a blob of {} bytes", blob.len()),
    };
    Error::new(
        ErrorKind::Conversion,
        format!(
            "The column \"{}\" of the SQLite table \"{table}\" is declared as \"{}\" and read as {}, but a row has \
             {found}.\n{ADVICE}",
            column.name, column.declared, column.ty
        ),
    )
}

/// The value of a row that is older than `column`, with the conversion SQLite makes to the column's type.
fn with_default(column: &Column, encoding: TextEncoding, add: impl FnOnce(Stored<'_>) -> Result<()>) -> Result<()> {
    let numeric = matches!(
        column.ty.id(),
        LogicalTypeId::BigInt | LogicalTypeId::Double | LogicalTypeId::Boolean
    );
    match &column.default {
        Default::Null => add(Stored::Null),
        Default::Integer(value) => add(Stored::Integer(*value)),
        Default::Real(value) if column.ty.id() == LogicalTypeId::BigInt && value.fract() == 0.0 => {
            add(Stored::Integer(*value as i64))
        }
        Default::Real(value) => add(Stored::Real(*value)),
        Default::Text(text) => match (text.trim().parse::<i64>(), text.trim().parse::<f64>()) {
            (Ok(value), _) if numeric => add(Stored::Integer(value)),
            (_, Ok(value)) if numeric => add(Stored::Real(value)),
            _ => {
                let units = text.encode_utf16();
                let bytes = match encoding {
                    TextEncoding::Utf8 => text.as_bytes().to_vec(),
                    TextEncoding::Utf16Le => units.flat_map(u16::to_le_bytes).collect(),
                    TextEncoding::Utf16Be => units.flat_map(u16::to_be_bytes).collect(),
                };
                add(Stored::Text(&bytes))
            }
        },
        Default::Blob(bytes) => add(Stored::Blob(bytes)),
        Default::Expression => Err(Error::not_implemented(format!(
            "A row has no value for the column \"{}\", whose default is an expression",
            column.name
        ))),
    }
}

impl ScanRun {
    fn read(&mut self, output: &mut DataChunk) -> Result<usize> {
        if self.places.is_empty() && self.columns.iter().all(Option::is_none) {
            // count(*): no row is looked at
            let rows = self.rows.skip(&self.file, STANDARD_VECTOR_SIZE)?;
            for index in 0..self.columns.len() {
                *output.column_mut(index) = Vector::constant_null(LogicalType::BIGINT);
            }
            return Ok(rows);
        }
        let mut builders: Vec<Option<Builder>> = self
            .columns
            .iter()
            .map(|column| Some(Builder::new(&column.as_ref()?.ty)))
            .collect();
        let encoding = self.file.encoding();
        let mut rows = 0;
        while rows < STANDARD_VECTOR_SIZE {
            let Some(mut row) = self.rows.next(&self.file)? else {
                break;
            };
            let mut bytes = 0;
            row.values(&self.file, &self.places, |index, value| {
                let output = self.outputs[index];
                let (Some(column), Some(builder)) = (&self.columns[output], &mut builders[output]) else {
                    return Ok(());
                };
                let mut add = |value: Stored<'_>| {
                    if builder.push(value, &column.ty, encoding, self.all_varchar) {
                        Ok(())
                    } else {
                        Err(mismatch(&self.table, column, value))
                    }
                };
                match value {
                    Some(value) => add(value)?,
                    None => with_default(column, encoding, add)?,
                }
                bytes += builder.bytes();
                Ok(())
            })?;
            for (column, builder) in self.columns.iter().zip(&mut builders) {
                if let (Some(column), Some(builder)) = (column, builder)
                    && column.place == Place::Rowid
                {
                    builder.push(Stored::Integer(row.rowid), &column.ty, encoding, self.all_varchar);
                }
            }
            rows += 1;
            if bytes >= MAX_CHUNK_BYTES {
                break;
            }
        }
        for (index, (column, builder)) in self.columns.iter().zip(builders).enumerate() {
            let vector = match (column, builder) {
                (Some(column), Some(builder)) => builder.finish(&column.ty, rows).map_err(|error| {
                    Error::new(
                        error.kind,
                        format!(
                            "The column \"{}\" of the SQLite table \"{}\" is read as {}: {}\n{ADVICE}",
                            column.name, self.table, column.ty, error.message
                        ),
                    )
                })?,
                _ => Vector::constant_null(LogicalType::BIGINT),
            };
            *output.column_mut(index) = vector;
        }
        Ok(rows)
    }
}

impl TableUdfRun for ScanRun {
    fn next(&mut self, output: &mut DataChunk) -> Result<()> {
        let rows = if self.done { 0 } else { self.read(output)? };
        // before any row is given on: were the pages those of one moment?
        self.file.check_unchanged()?;
        self.done = rows == 0;
        output.set_len(rows);
        Ok(())
    }
}
