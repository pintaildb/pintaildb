// Ported from the C++ baseline's avro extension @ 4d95356, src/avro_reader.cpp (`AvroFile`, `AvroScanState`, `read_single_avro_file`) and
// src/avro_metadata.cpp, with `read_avro` as the C++ baseline's `MultiFileFunction` makes it of the single-file
// function (cpp-baseline/src/common/multi_file: globbing, `filename`, `union_by_name`, hive partitions, and
// `MultiFileColumnMapper` by name).

//! Reading Avro files: [`AvroReader`] reads the chunks of one file, from Rust; the table functions `read_avro`,
//! `read_single_avro_file` and `avro_metadata` read them from SQL.

use std::sync::Arc;

use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
use pintaildb_core::function::udf::{TableUdf, TableUdfBindInput, TableUdfBinding, TableUdfRun, TableUdfScan};

use crate::container::{AvroFile, BlockInfo};
use crate::decode::{Cursor, DecoderBox, Skip, create_decoder};
use crate::types::{AvroColumn, Node, transform_column, transform_schema};

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}
fn binder(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Binder, message)
}

/// The columns a file is read as (the part of `AvroFile` that its schema decides).
#[derive(Debug, Clone)]
pub struct FileColumns {
    /// the root of the schema
    pub node: Node,
    /// whether the root is a record (perhaps in a union with null), whose fields are the columns
    pub root_is_struct: bool,
    pub columns: Vec<AvroColumn>,
}

impl FileColumns {
    /// `AvroFile::AvroFile`: the root record's fields are pulled up into columns; any other root is one column,
    /// named after its type (`avro_schema` if it has no name).
    pub fn of(file: &AvroFile) -> Result<FileColumns> {
        let node = transform_schema(&file.schema, &mut Vec::new())?;
        let root_name = file.schema.name().unwrap_or("avro_schema");
        let root = transform_column(root_name, &node, None)?;
        let root_is_struct = root.ty.id() == LogicalTypeId::Struct;
        let columns = if root_is_struct { root.children } else { vec![root] };
        Ok(FileColumns {
            node,
            root_is_struct,
            columns,
        })
    }
}

/// How each row starts: a record root, perhaps wrapped in a union.
enum RootShape {
    /// the root is one column
    Single,
    /// the root is a record whose fields are the columns; with the branch count of the union around it and the
    /// branch that is the record
    Record {
        union: Option<(usize, usize)>,
        fields: Vec<Node>,
    },
}

/// The block being read: its rows, uncompressed, and where the next row starts.
struct CurrentBlock {
    info: BlockInfo,
    /// the rows, unless they are those of the file as they are (no codec)
    data: Option<Vec<u8>>,
    position: usize,
    remaining: u64,
}

/// Reads the rows of one Avro file into chunks of typed vectors (`AvroScanState`).
pub struct AvroReader {
    file: Arc<AvroFile>,
    columns: FileColumns,
    shape: RootShape,
    /// for each field of a record root (or the root itself), the decoder it is read with, if it is read
    slots: Vec<Option<usize>>,
    skips: Vec<Skip>,
    decoders: Vec<DecoderBox>,
    /// the columns read, in the order they were asked for: which decoder makes each
    projection: Vec<usize>,
    next_block: usize,
    block: Option<CurrentBlock>,
}

impl AvroReader {
    /// A reader of the columns `projection` (indexes into [`FileColumns::columns`]) of `file`.
    pub fn new(file: Arc<AvroFile>, columns: FileColumns, projection: &[usize]) -> Result<AvroReader> {
        let shape = if columns.root_is_struct {
            match &columns.node {
                Node::Record(fields) => RootShape::Record {
                    union: None,
                    fields: fields.iter().map(|(_, node, _)| node.clone()).collect(),
                },
                Node::Union { branches, members } => {
                    let branch = members.iter().position(Option::is_some).expect("a record branch");
                    let Node::Record(fields) = &branches[branch] else {
                        return Err(Error::new(ErrorKind::Internal, "root union without a record"));
                    };
                    RootShape::Record {
                        union: Some((branches.len(), branch)),
                        fields: fields.iter().map(|(_, node, _)| node.clone()).collect(),
                    }
                }
                _ => return Err(Error::new(ErrorKind::Internal, "root STRUCT that is no record")),
            }
        } else {
            RootShape::Single
        };
        let nodes: Vec<&Node> = match &shape {
            RootShape::Single => vec![&columns.node],
            RootShape::Record { fields, .. } => fields.iter().collect(),
        };
        let mut slots = vec![None; nodes.len()];
        let mut decoders = Vec::new();
        let mut order = Vec::with_capacity(projection.len());
        for &column in projection {
            if column >= nodes.len() {
                return Err(Error::new(
                    ErrorKind::Internal,
                    format!("column {column} of an Avro file with {} columns", nodes.len()),
                ));
            }
            let slot = match slots[column] {
                Some(slot) => slot,
                None => {
                    decoders.push(create_decoder(nodes[column], &columns.columns[column].ty)?);
                    slots[column] = Some(decoders.len() - 1);
                    decoders.len() - 1
                }
            };
            order.push(slot);
        }
        let skips = nodes.iter().map(|node| Skip::of(node)).collect();
        let next_block = file.first_block();
        Ok(AvroReader {
            file,
            columns,
            shape,
            slots,
            skips,
            decoders,
            projection: order,
            next_block,
            block: None,
        })
    }

    /// A reader of all columns of the file at `path`.
    pub fn open(path: &str) -> Result<AvroReader> {
        let file = Arc::new(AvroFile::open(path)?);
        let columns = FileColumns::of(&file)?;
        let all: Vec<usize> = (0..columns.columns.len()).collect();
        Self::new(file, columns, &all)
    }

    pub fn file(&self) -> &AvroFile {
        &self.file
    }

    /// The columns of the file (all of them, not just those read).
    pub fn columns(&self) -> &[AvroColumn] {
        &self.columns.columns
    }

    /// The next block with rows left, uncompressed; `false` at the end of the file.
    fn load_block(&mut self) -> Result<bool> {
        loop {
            if self.block.as_ref().is_some_and(|b| b.remaining > 0) {
                return Ok(true);
            }
            let Some(info) = self.file.block_at(self.next_block)? else {
                self.block = None;
                return Ok(false);
            };
            self.next_block = info.next;
            let data = match self.file.codec.decompress(self.file.block_bytes(&info))? {
                std::borrow::Cow::Borrowed(_) => None,
                std::borrow::Cow::Owned(data) => Some(data),
            };
            self.block = Some(CurrentBlock {
                info,
                data,
                position: 0,
                remaining: info.count,
            });
        }
    }

    /// Reads up to `max_rows` rows into the decoders; gives how many.
    fn read_rows(&mut self, max_rows: usize) -> Result<usize> {
        let mut rows = 0;
        while rows < max_rows && self.load_block()? {
            let block = self.block.as_mut().expect("loaded");
            let wanted = (max_rows - rows).min(usize::try_from(block.remaining).unwrap_or(usize::MAX));
            if self.decoders.is_empty() {
                // no column is read (`count(*)`): the rows need not be decoded
                block.remaining -= wanted as u64;
                rows += wanted;
                continue;
            }
            let bytes = match &block.data {
                Some(data) => &data[..],
                None => self.file.block_bytes(&block.info),
            };
            let mut cursor = Cursor::new(&bytes[block.position..]);
            for _ in 0..wanted {
                read_row(&self.shape, &self.slots, &self.skips, &mut self.decoders, &mut cursor)?;
            }
            block.position += cursor.position();
            block.remaining -= wanted as u64;
            rows += wanted;
        }
        Ok(rows)
    }

    /// The next chunk of at most [`STANDARD_VECTOR_SIZE`] rows, a vector per column read; `None` at the end.
    pub fn next_chunk(&mut self) -> Result<Option<DataChunk>> {
        let rows = self.read_rows(STANDARD_VECTOR_SIZE)?;
        if rows == 0 {
            return Ok(None);
        }
        Ok(Some(DataChunk::from_columns(self.finish_vectors()?, rows)))
    }

    /// The vectors of the rows read, in the order of the projection.
    fn finish_vectors(&mut self) -> Result<Vec<Vector>> {
        let mut made: Vec<Option<Vector>> = vec![None; self.decoders.len()];
        for (column, slot) in self.slots.iter().enumerate() {
            if let Some(slot) = slot {
                made[*slot] = Some(self.decoders[*slot].finish(&self.columns.columns[column].ty));
            }
        }
        Ok(self
            .projection
            .iter()
            .map(|&slot| made[slot].clone().expect("every slot is made"))
            .collect())
    }
}

/// `AvroScanState::ReadRow`.
fn read_row(
    shape: &RootShape,
    slots: &[Option<usize>],
    skips: &[Skip],
    decoders: &mut [DecoderBox],
    cursor: &mut Cursor,
) -> Result<()> {
    if let RootShape::Record {
        union: Some((branches, record)),
        ..
    } = shape
    {
        let index = cursor.long()?;
        let index = usize::try_from(index)
            .ok()
            .filter(|i| i < branches)
            .ok_or_else(|| invalid("Invalid union tag"))?;
        if index != *record {
            // the NULL branch
            for decoder in decoders.iter_mut() {
                decoder.push_null();
            }
            return Ok(());
        }
    }
    for (slot, skip) in slots.iter().zip(skips) {
        match slot {
            Some(slot) => decoders[*slot].decode(cursor)?,
            None => skip.skip(cursor)?,
        }
    }
    Ok(())
}

//===--------------------------------------------------------------------===//
// Files and their options
//===--------------------------------------------------------------------===//

/// A file of a scan, with the options to open it with.
#[derive(Debug, Clone)]
struct FileEntry {
    path: String,
}

fn varchar_of(value: &Value) -> Result<String> {
    value.try_to_string()
}

/// The files an argument names: a path, a file struct, or a list of either. What is none of them is the bind's error.
fn named_files(value: &Value) -> Vec<String> {
    match value.data() {
        _ if value.is_null() => Vec::new(),
        ValueData::List(items) => items.iter().flat_map(named_files).collect(),
        ValueData::Struct(_) => file_from_struct(value).map(|file| file.path).into_iter().collect(),
        _ => varchar_of(value).into_iter().collect(),
    }
}

/// [`TableUdf::files`] of the functions here, whose first argument names their files.
fn files_of(input: &TableUdfBindInput) -> Vec<String> {
    input.parameters.first().map(named_files).unwrap_or_default()
}

/// A file given as a struct: `filename` and the options to open it with, which are checked as the file system
/// checks them.
fn file_from_struct(value: &Value) -> Result<FileEntry> {
    let ValueData::Struct(children) = value.data() else {
        return Err(invalid("A file struct cannot be NULL"));
    };
    let mut path = None;
    for ((name, _), child) in value.logical_type().struct_children().iter().zip(children) {
        match name.to_lowercase().as_str() {
            "filename" => path = Some(varchar_of(child)?),
            "validate_external_file_cache"
                if !child.is_null()
                    && pintaildb_core::function::cast::cast_value(child, &LogicalType::BOOLEAN).is_err() =>
            {
                return Err(invalid(format!(
                    "Invalid value for file option \"{name}\" - expected a BOOLEAN, but \"{}\" was provided",
                    child.try_to_string()?
                )));
            }
            "file_size" | "last_modified"
                if !child.is_null()
                    && pintaildb_core::function::cast::cast_value(child, &LogicalType::UBIGINT).is_err() =>
            {
                return Err(invalid(format!(
                    "Invalid value for file option \"{name}\" - expected a UBIGINT, but \"{}\" was provided",
                    child.try_to_string()?
                )));
            }
            _ => {}
        }
    }
    let path = path.ok_or_else(|| invalid("A file struct needs a \"filename\""))?;
    Ok(FileEntry { path })
}

/// The files a call names: a path or glob, a list of them, or a list of file structs. Globs are expanded.
fn expand_files(function: &str, value: &Value) -> Result<Vec<FileEntry>> {
    if value.is_null() {
        return Err(Error::new(
            ErrorKind::Parser,
            format!("\"{function}\" cannot take NULL list as parameter"),
        ));
    }
    let given: Vec<Value> = match (value.logical_type().id(), value.data()) {
        (LogicalTypeId::Varchar, _) => vec![value.clone()],
        (LogicalTypeId::List, ValueData::List(items)) => items.clone(),
        _ => {
            return Err(binder(format!(
                "No function matches the given name and argument types '{function}({})'. You might need to add \
                 explicit type casts.\n\tCandidate functions:\n\t{function}(path VARCHAR)\n\t{function}(paths ANY[])",
                value.logical_type()
            )));
        }
    };
    if given.is_empty() {
        return Err(Error::new(
            ErrorKind::Io,
            format!("\"{function}\" needs at least one file to read"),
        ));
    }
    let mut files = Vec::new();
    for item in &given {
        if item.is_null() {
            return Err(Error::new(
                ErrorKind::Parser,
                format!("\"{function}\" cannot take NULL input as parameter"),
            ));
        }
        let (pattern, from_struct) = match item.logical_type().id() {
            LogicalTypeId::Struct => (file_from_struct(item)?.path, true),
            _ => (varchar_of(item)?, false),
        };
        let found = pintaildb_core::execution::file_system::try_glob(&pattern)?;
        if found.is_empty() {
            return Err(Error::new(
                ErrorKind::Io,
                format!("No files found that match the pattern \"{pattern}\""),
            ));
        }
        let _ = from_struct;
        files.extend(found.into_iter().map(|path| FileEntry { path }));
    }
    Ok(files)
}

//===--------------------------------------------------------------------===//
// read_avro
//===--------------------------------------------------------------------===//

/// Where a column of the scan comes from.
#[derive(Debug, Clone)]
enum Source {
    /// a column of the files, by name
    Data,
    /// the name of the file (`filename`)
    Filename,
    /// a hive partition of the path, by key
    Hive(String),
}

#[derive(Debug, Clone)]
struct ScanColumn {
    name: String,
    ty: LogicalType,
    source: Source,
}

/// The bound call (`MultiFileBindData` with `AvroBindData`).
struct AvroScan {
    files: Vec<FileEntry>,
    /// the first file, read at bind
    first: Arc<AvroFile>,
    columns: Vec<ScanColumn>,
    union_by_name: bool,
}

/// `read_avro(path or list, ...)`.
pub struct ReadAvro;

/// The named parameters of `read_avro` (those of a multi-file reader).
pub fn read_avro_named_parameters() -> Vec<(String, LogicalType)> {
    let named = |name: &str, ty: LogicalType| (name.to_string(), ty);
    vec![
        named("filename", LogicalType::new(LogicalTypeId::Any)),
        named("hive_partitioning", LogicalType::BOOLEAN),
        named("union_by_name", LogicalType::BOOLEAN),
        named("hive_types", LogicalType::new(LogicalTypeId::Any)),
        named("hive_types_autocast", LogicalType::BOOLEAN),
        named("schema", LogicalType::new(LogicalTypeId::Any)),
        named("file_row_number", LogicalType::BOOLEAN),
        named("column_statistics", LogicalType::new(LogicalTypeId::Any)),
        named("allow_empty", LogicalType::BOOLEAN),
    ]
}

fn is_true(value: &Value) -> bool {
    matches!(value.data(), ValueData::Bool(true))
}

/// The columns of all files by name, types combined (`UnionByName::CombineUnionTypes`).
fn union_columns(files: &[FileEntry], first: &AvroFile) -> Result<Vec<(String, LogicalType)>> {
    let mut columns: Vec<(String, LogicalType)> = Vec::new();
    let mut add = |file_columns: &FileColumns| {
        for column in &file_columns.columns {
            match columns
                .iter_mut()
                .find(|(name, _)| name.eq_ignore_ascii_case(&column.name))
            {
                Some((_, ty)) => {
                    *ty = pintaildb_core::function::combine_types::force_max_logical_type(ty, &column.ty);
                }
                None => columns.push((column.name.clone(), column.ty.clone())),
            }
        }
    };
    add(&FileColumns::of(first)?);
    for file in &files[1..] {
        let file = AvroFile::open(&file.path)?;
        add(&FileColumns::of(&file)?);
    }
    Ok(columns)
}

impl TableUdf for ReadAvro {
    fn files(&self, input: &TableUdfBindInput) -> Vec<String> {
        files_of(input)
    }

    fn bind(&self, input: TableUdfBindInput) -> Result<TableUdfBinding> {
        let mut filename_column = None;
        let mut union_by_name = false;
        let mut hive_wanted = None;
        let mut hive_autocast = true;
        for (name, value) in &input.named_parameters {
            match name.as_str() {
                "filename" => {
                    filename_column = match (value.logical_type().id(), value.data()) {
                        (LogicalTypeId::Boolean, ValueData::Bool(true)) => Some("filename".to_string()),
                        (LogicalTypeId::Boolean, _) => None,
                        _ if value.is_null() => None,
                        _ => Some(value.try_to_string()?),
                    }
                }
                "union_by_name" => union_by_name = is_true(value),
                "hive_partitioning" => hive_wanted = Some(is_true(value)),
                "hive_types_autocast" => {
                    if value.is_null() {
                        return Err(invalid("Cannot use NULL as argument for hive_types_autocast"));
                    }
                    hive_autocast = is_true(value);
                }
                "file_row_number" if is_true(value) => {
                    return Err(binder("The file_row_number option is not supported by this reader"));
                }
                "allow_empty" => {}
                "hive_types" | "schema" | "column_statistics" => {
                    return Err(Error::not_implemented(format!(
                        "the read_avro option {name} is not supported by PintailDB yet"
                    )));
                }
                _ => {}
            }
        }
        let files = expand_files("read_avro", &input.parameters[0])?;
        let first = Arc::new(AvroFile::open(&files[0].path)?);
        let data_columns = if union_by_name {
            union_columns(&files, &first)?
        } else {
            FileColumns::of(&first)?
                .columns
                .into_iter()
                .map(|c| (c.name, c.ty))
                .collect()
        };
        let mut columns: Vec<ScanColumn> = data_columns
            .into_iter()
            .map(|(name, ty)| ScanColumn {
                name,
                ty,
                source: Source::Data,
            })
            .collect();
        if let Some(name) = filename_column {
            if columns.iter().any(|c| c.name == name) {
                return Err(binder(format!(
                    "Option filename adds column \"{name}\", but a column with this name is also in the file. Try \
                     setting a different name: filename='<filename column name>'"
                )));
            }
            columns.push(ScanColumn {
                name,
                ty: LogicalType::VARCHAR,
                source: Source::Filename,
            });
        }
        let paths: Vec<String> = files.iter().map(|f| f.path.clone()).collect();
        for (key, ty) in pintaildb_core::planner::binder::reader_hive_columns(&paths, hive_wanted, hive_autocast)? {
            match columns.iter_mut().find(|c| c.name.eq_ignore_ascii_case(&key)) {
                // a partition the files also have as a column overrides it
                Some(column) => {
                    column.ty = ty;
                    column.source = Source::Hive(key);
                }
                None => columns.push(ScanColumn {
                    name: key.clone(),
                    ty,
                    source: Source::Hive(key),
                }),
            }
        }
        let scan = AvroScan {
            files,
            first,
            columns,
            union_by_name,
        };
        Ok(TableUdfBinding {
            names: scan.columns.iter().map(|c| c.name.clone()).collect(),
            types: scan.columns.iter().map(|c| c.ty.clone()).collect(),
            cardinality: None,
            scan: Arc::new(scan),
        })
    }
}

impl TableUdfScan for AvroScan {
    fn init(&self, column_ids: &[usize]) -> Result<Box<dyn TableUdfRun>> {
        Ok(Box::new(AvroScanRun {
            files: self.files.clone(),
            first: Some(self.first.clone()),
            columns: self.columns.clone(),
            column_ids: column_ids.to_vec(),
            union_by_name: self.union_by_name,
            next_file: 0,
            current: None,
        }))
    }
}

/// What an output column of a file is made of.
enum Output {
    /// the vector of this read column, cast to the scan's type when the file's differs
    Read { index: usize, cast: Option<LogicalType> },
    /// the same value in every row: the file name, a hive partition, NULL for a column the file lacks
    Constant(Value),
}

/// The file being read.
struct FileScan {
    reader: AvroReader,
    outputs: Vec<Output>,
}

/// The scan of a `read_avro` call: its files, one after another.
struct AvroScanRun {
    files: Vec<FileEntry>,
    first: Option<Arc<AvroFile>>,
    columns: Vec<ScanColumn>,
    column_ids: Vec<usize>,
    union_by_name: bool,
    next_file: usize,
    current: Option<FileScan>,
}

impl AvroScanRun {
    /// `MultiFileColumnMapper` by name, for the columns the scan reads.
    fn open_file(&mut self, index: usize) -> Result<FileScan> {
        let entry = &self.files[index];
        let file = match self.first.take() {
            Some(first) if index == 0 => first,
            _ => Arc::new(AvroFile::open(&entry.path)?),
        };
        let file_columns = FileColumns::of(&file)?;
        let mut projection = Vec::new();
        let mut outputs = Vec::with_capacity(self.column_ids.len());
        for &id in &self.column_ids {
            let Some(column) = self.columns.get(id) else {
                outputs.push(Output::Constant(Value::null(LogicalType::BIGINT)));
                continue;
            };
            let output = match &column.source {
                Source::Filename => Output::Constant(Value::varchar(entry.path.clone())),
                Source::Hive(key) => Output::Constant(pintaildb_core::execution::csv::hive_value(
                    &entry.path,
                    key,
                    &column.ty,
                )?),
                Source::Data => {
                    let local = file_columns
                        .columns
                        .iter()
                        .position(|c| c.name.eq_ignore_ascii_case(&column.name));
                    match local {
                        Some(local) => {
                            let ty = &file_columns.columns[local].ty;
                            projection.push(local);
                            Output::Read {
                                index: projection.len() - 1,
                                cast: (ty != &column.ty).then(|| column.ty.clone()),
                            }
                        }
                        None if self.union_by_name => Output::Constant(Value::null(column.ty.clone())),
                        None => {
                            let candidates: Vec<&str> = file_columns.columns.iter().map(|c| c.name.as_str()).collect();
                            return Err(invalid(format!(
                                "Failed to read file \"{path}\": schema mismatch in glob: column \"{name}\" was read \
                                 from the original file \"{first}\", but could not be found in file \"{path}\".\n\
                                 Candidate names: {candidates}\nIf you are trying to read files with different \
                                 schemas, try setting union_by_name=True",
                                path = entry.path,
                                name = column.name,
                                first = self.files[0].path,
                                candidates = candidates.join(", "),
                            )));
                        }
                    }
                }
            };
            outputs.push(output);
        }
        let reader = AvroReader::new(file, file_columns, &projection)?;
        Ok(FileScan { reader, outputs })
    }
}

/// A vector of `count` rows that all hold `value`.
fn constant_vector(value: &Value, count: usize) -> Vector {
    let mut vector = Vector::constant(value);
    vector.flatten(count);
    vector
}

impl TableUdfRun for AvroScanRun {
    fn next(&mut self, output: &mut DataChunk) -> Result<()> {
        loop {
            if self.current.is_none() {
                if self.next_file >= self.files.len() {
                    output.set_len(0);
                    return Ok(());
                }
                let index = self.next_file;
                self.next_file += 1;
                self.current = Some(self.open_file(index)?);
            }
            let scan = self.current.as_mut().expect("opened");
            let rows = scan.reader.read_rows(STANDARD_VECTOR_SIZE)?;
            if rows == 0 {
                self.current = None;
                continue;
            }
            let mut read = scan.reader.finish_vectors()?;
            for (i, out) in scan.outputs.iter().enumerate() {
                let vector = match out {
                    Output::Read { index, cast: None } => {
                        std::mem::replace(&mut read[*index], Vector::new(LogicalType::SQLNULL, 0))
                    }
                    Output::Read { index, cast: Some(ty) } => {
                        let mut result = Vector::new(ty.clone(), rows);
                        pintaildb_core::function::cast::cast_vector(
                            &read[*index],
                            &mut result,
                            rows,
                            pintaildb_core::function::cast::CastMode::Strict,
                        )?;
                        result
                    }
                    Output::Constant(value) => constant_vector(value, rows),
                };
                *output.column_mut(i) = vector;
            }
            output.set_len(rows);
            return Ok(());
        }
    }
}

//===--------------------------------------------------------------------===//
// read_single_avro_file
//===--------------------------------------------------------------------===//

/// `read_single_avro_file(file)`: one file, given as a path or as a file struct.
pub struct ReadSingleAvroFile;

impl TableUdf for ReadSingleAvroFile {
    fn files(&self, input: &TableUdfBindInput) -> Vec<String> {
        files_of(input)
    }

    fn bind(&self, input: TableUdfBindInput) -> Result<TableUdfBinding> {
        let value = &input.parameters[0];
        let path = match value.logical_type().id() {
            LogicalTypeId::Struct => file_from_struct(value)?.path,
            _ => varchar_of(value)?,
        };
        let first = Arc::new(AvroFile::open(&path)?);
        let columns = FileColumns::of(&first)?
            .columns
            .into_iter()
            .map(|c| ScanColumn {
                name: c.name,
                ty: c.ty,
                source: Source::Data,
            })
            .collect();
        let scan = AvroScan {
            files: vec![FileEntry { path }],
            first,
            columns,
            union_by_name: false,
        };
        Ok(TableUdfBinding {
            names: scan.columns.iter().map(|c| c.name.clone()).collect(),
            types: scan.columns.iter().map(|c| c.ty.clone()).collect(),
            cardinality: None,
            scan: Arc::new(scan),
        })
    }
}

//===--------------------------------------------------------------------===//
// avro_metadata
//===--------------------------------------------------------------------===//

/// `avro_metadata(path)`: the key-value metadata of a file's header.
pub struct AvroMetadata;

struct AvroMetadataScan {
    entries: Vec<(String, Vec<u8>)>,
}

struct AvroMetadataRun {
    entries: Vec<(String, Vec<u8>)>,
    column_ids: Vec<usize>,
    offset: usize,
}

impl TableUdf for AvroMetadata {
    fn files(&self, input: &TableUdfBindInput) -> Vec<String> {
        files_of(input)
    }

    fn bind(&self, input: TableUdfBindInput) -> Result<TableUdfBinding> {
        let path = varchar_of(&input.parameters[0])?;
        let file = AvroFile::open(&path).map_err(|e| invalid(format!("Failed to read Avro file: {}", e.message)))?;
        Ok(TableUdfBinding {
            names: vec!["key".to_string(), "value".to_string()],
            types: vec![LogicalType::VARCHAR, LogicalType::VARCHAR],
            cardinality: Some((file.metadata.len() as u64, true)),
            scan: Arc::new(AvroMetadataScan { entries: file.metadata }),
        })
    }
}

impl TableUdfScan for AvroMetadataScan {
    fn init(&self, column_ids: &[usize]) -> Result<Box<dyn TableUdfRun>> {
        Ok(Box::new(AvroMetadataRun {
            entries: self.entries.clone(),
            column_ids: column_ids.to_vec(),
            offset: 0,
        }))
    }
}

impl TableUdfRun for AvroMetadataRun {
    fn next(&mut self, output: &mut DataChunk) -> Result<()> {
        let count = (self.entries.len() - self.offset).min(STANDARD_VECTOR_SIZE);
        let rows = &self.entries[self.offset..self.offset + count];
        for (i, &id) in self.column_ids.iter().enumerate() {
            let mut vector = Vector::new(LogicalType::VARCHAR, count);
            vector.set_strs(
                rows.iter()
                    .map(|(key, value)| if id == 0 { key.as_bytes() } else { value.as_slice() }),
            );
            *output.column_mut(i) = vector;
        }
        self.offset += count;
        output.set_len(count);
        Ok(())
    }
}
