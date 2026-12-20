// Ported from cpp-baseline/src/execution/operator/csv_scanner/ and cpp-baseline/src/common/csv_writer.cpp
// @ rust-port-baseline
//
//! Reading and writing CSV. A file is scanned a row at a time through C++'s state machine (`csv_state_machine`):
//! read whole, or one larger than a buffer a buffer at a time ([`Stream`]); by one thread, or by threads at once in
//! parts that start where its rows do ([`parallel_morsels`]). The sniffer is in `csv_sniffer`.

use super::csv_sniffer::{Parsing, can_cast, line_size_error, numeric_text, sniff};
pub use super::csv_state_machine::Dialect;
use super::csv_state_machine::{Field, Machine, NewLine, Scanned, ScannedInto, ValueScanner, skip_rows};
use super::file_system::Compression;
use crate::catalog::TableCatalogEntry;
use crate::function::cast::{CastMode, cast_vector, parse_strings};
use crate::function::dates::{strftime_text, strftime_text_nanos, strptime_micros};
use crate::function::json::{Json, value_to_json};
use pintaildb_common::memory_tag::MemoryTag;
use pintaildb_common::types::{LogicalType, LogicalTypeId, Timestamp};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_common::{Error, ErrorKind, Result};
use std::sync::Arc;

const CHUNK_ROWS: usize = pintaildb_common::STANDARD_VECTOR_SIZE;

/// What `read_csv` was told (`CSVReaderOptions`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CsvReadOptions {
    pub delimiter: Option<Vec<u8>>,
    pub quote: Option<Option<u8>>,
    pub escape: Option<Option<u8>>,
    pub comment: Option<Option<u8>>,
    pub header: Option<bool>,
    pub skip: Option<usize>,
    pub new_line: Option<NewLine>,
    pub strict_mode: bool,
    pub date_format: Option<String>,
    pub timestamp_format: Option<String>,
    pub decimal_separator: u8,
    pub thousands: Option<u8>,
    pub normalize_names: bool,
    pub auto_type_candidates: Option<Vec<LogicalType>>,
    pub force_not_null: Vec<String>,
    pub encoding: Option<String>,
    pub max_line_size: Option<usize>,
    pub buffer_size: Option<usize>,
    pub null_strs: Vec<String>,
    pub auto_detect: bool,
    pub all_varchar: bool,
    pub ignore_errors: bool,
    pub null_padding: bool,
    pub allow_quoted_nulls: bool,
    pub sample_size: usize,
    pub compression: Compression,
}

impl Default for CsvReadOptions {
    fn default() -> Self {
        Self {
            delimiter: None,
            quote: None,
            escape: None,
            comment: None,
            header: None,
            skip: None,
            new_line: None,
            strict_mode: true,
            date_format: None,
            timestamp_format: None,
            decimal_separator: b'.',
            thousands: None,
            normalize_names: false,
            auto_type_candidates: None,
            force_not_null: Vec::new(),
            encoding: None,
            max_line_size: None,
            buffer_size: None,
            null_strs: vec![String::new()],
            auto_detect: true,
            all_varchar: false,
            ignore_errors: false,
            null_padding: false,
            allow_quoted_nulls: true,
            sample_size: 20480,
            compression: Compression::Auto,
        }
    }
}

impl CsvReadOptions {
    /// `maximum_line_size`: 2,000,000 bytes, or what a buffer the user sized holds.
    pub fn maximum_line_size(&self) -> usize {
        self.max_line_size
            .unwrap_or_else(|| self.buffer_size.unwrap_or(2_000_000))
    }

    /// `sample_size_chunks`, of 2048 rows each.
    pub fn sample_chunks(&self) -> usize {
        self.sample_size.div_ceil(2048).max(1)
    }
}

/// `EncodingFunctionSet::Initialize`: the encodings the reader has itself, with the longest byte sequence each
/// decodes at once and the most UTF-8 bytes it gives for one (`pintaildb_encodings()` lists them).
pub const CORE_ENCODINGS: [(&str, u64, u64); 3] = [("utf-8", 1, 1), ("latin-1", 1, 2), ("utf-16", 4, 3)];

/// Encodings the CSV reader gets from outside (the `EncodingFunction`s an extension registers on `DBConfig`, as the
/// encodings extension does): they decode a whole file at once.
pub trait ExternalEncodings: Send + Sync {
    /// `data` in the encoding `name` (in any case), as UTF-8; `None` if there is no encoding of that name.
    fn decode(&self, name: &str, data: &[u8]) -> Option<Vec<u8>>;
}

static EXTERNAL_ENCODINGS: std::sync::OnceLock<Box<dyn ExternalEncodings>> = std::sync::OnceLock::new();

/// Gives the CSV reader the encodings of `encodings`, for every database of the process; only the first call does.
pub fn register_external_encodings(encodings: Box<dyn ExternalEncodings>) {
    let _ = EXTERNAL_ENCODINGS.set(encodings);
}

/// `CSVEncoder`: a file, in UTF-8. The reader's own encodings come first, then those registered from outside
/// ([`register_external_encodings`]), then the names it also takes for its own without the dash.
pub fn read_csv_file(path: &str, options: &CsvReadOptions) -> Result<Vec<u8>> {
    let data = super::file_system::read_file_cached(path, options.compression)?;
    let encoding = options.encoding.as_deref().unwrap_or("utf-8").to_lowercase();
    if !CORE_ENCODINGS.iter().any(|(name, ..)| *name == encoding)
        && let Some(decoded) = EXTERNAL_ENCODINGS
            .get()
            .and_then(|external| external.decode(&encoding, &data))
    {
        return Ok(decoded);
    }
    match encoding.as_str() {
        "utf-8" | "utf8" => Ok(data),
        "latin-1" | "latin1" => {
            // `DecodeLatin1ToUTF8`: the C1 controls are taken for a file in another encoding
            if data.iter().any(|&b| (0x80..=0x9f).contains(&b)) {
                return Err(Error::new(ErrorKind::InvalidInput, "File is not latin-1 encoded"));
            }
            let text: String = data.iter().map(|&b| char::from(b)).collect();
            Ok(text.into_bytes())
        }
        "utf-16" | "utf16" => {
            if data.len() % 2 != 0 {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!("File is not utf-16 encoded: {path}"),
                ));
            }
            let big_endian = data.starts_with(&[0xfe, 0xff]);
            let units = data
                .chunks_exact(2)
                .map(|c| {
                    if big_endian {
                        u16::from_be_bytes([c[0], c[1]])
                    } else {
                        u16::from_le_bytes([c[0], c[1]])
                    }
                })
                .skip(usize::from(big_endian || data.starts_with(&[0xff, 0xfe])));
            let text: std::result::Result<String, _> = char::decode_utf16(units).collect();
            let text =
                text.map_err(|_| Error::new(ErrorKind::InvalidInput, format!("File is not utf-16 encoded: {path}")))?;
            Ok(text.into_bytes())
        }
        other => Err(Error::new(
            ErrorKind::InvalidInput,
            format!("The CSV Reader does not support the encoding: \"{other}\"\n"),
        )),
    }
}

/// The `key=value` directories of a path (`HivePartitioning::Parse`).
pub fn hive_parts(path: &str) -> Vec<(String, Option<String>)> {
    let mut result = Vec::new();
    let mut parts: Vec<&str> = path.split(['/', '\\']).collect();
    parts.pop();
    for part in parts {
        if let Some((key, value)) = part.split_once('=')
            && !key.is_empty()
            && !value.contains('=')
            && !result.iter().any(|(k, _): &(String, _)| k == key)
        {
            let value = (value != "__HIVE_DEFAULT_PARTITION__").then_some(value.to_string());
            result.push((key.to_string(), value));
        }
    }
    result
}

/// `HivePartitioning::Unescape`: `%XX` escapes decoded.
fn hive_unescape(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut result = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("zz"), 16)
        {
            result.push(byte);
            i += 3;
            continue;
        }
        result.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&result).into_owned()
}

/// `HivePartitioning::GetValue`: the value of the hive partition `key` of the file at `path`, as `ty`.
pub fn hive_value(path: &str, key: &str, ty: &LogicalType) -> Result<Value> {
    let parts = hive_parts(path);
    let Some(raw) = parts
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .and_then(|(_, v)| v.clone())
    else {
        return Ok(Value::null(ty.clone()));
    };
    if ty.id() == LogicalTypeId::Varchar {
        return Ok(Value::varchar(hive_unescape(&raw)));
    }
    if raw.eq_ignore_ascii_case("NULL") || raw.is_empty() {
        return Ok(Value::null(ty.clone()));
    }
    let text = Value::varchar(hive_unescape(&raw));
    crate::execution::parquet::try_cast_value(&text, ty).ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidInput,
            format!(
                "Unable to cast '{}' (from hive partition column '{}') to: '{ty}'",
                hive_unescape(&raw),
                key.to_uppercase()
            ),
        )
    })
}

/// A file of a scan, with where its columns go.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CsvFile {
    pub path: String,
    pub dialect: Dialect,
    pub header: bool,
    /// the lines before its data, without a header (`skip_rows`)
    pub skip: usize,
    /// the lines before its header or first row
    pub rows_until_header: usize,
    /// how many columns its rows have
    pub columns: usize,
    /// for each column of the scan, the column of this file (`union_by_name` leaves gaps)
    pub mapping: Vec<Option<usize>>,
}

/// The files of a CSV scan (`MultiFileList`), found as the scan asks for them, and how each is laid out.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct CsvFiles {
    list: crate::execution::multi_file::FileList,
    layout: CsvLayout,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
enum CsvLayout {
    /// every file as the first, which the scan sniffs again as it opens it (`CSVFileScan`)
    Same(CsvFile),
    /// each file as sniffing it at bind found it (`union_by_name`, which sniffs them all)
    Each(Vec<CsvFile>),
}

impl std::fmt::Debug for CsvFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CsvFiles")
            .field("list", &self.list)
            .field("layout", &self.layout)
            .finish()
    }
}

impl CsvFiles {
    /// [`crate::execution::multi_file::FileList::paths`]
    pub fn paths(&self) -> Vec<String> {
        self.list.paths()
    }

    /// The files of `list`, laid out as `first`, its first file.
    pub fn same(list: crate::execution::multi_file::FileList, first: CsvFile) -> Self {
        Self {
            list,
            layout: CsvLayout::Same(first),
        }
    }

    /// The files given, each with a layout of its own.
    pub fn each(files: Vec<CsvFile>) -> Self {
        let paths = files.iter().map(|file| file.path.clone()).collect();
        Self {
            list: crate::execution::multi_file::FileList::new(paths),
            layout: CsvLayout::Each(files),
        }
    }

    /// File `i` with its own path, as `layout` lays it out.
    fn laid_out(&self, i: usize, path: String) -> Option<CsvFile> {
        match &self.layout {
            CsvLayout::Same(first) => Some(CsvFile { path, ..first.clone() }),
            CsvLayout::Each(files) => files.get(i).cloned(),
        }
    }

    /// File `i`, listing as far as it takes; none past the last.
    pub fn get(&self, i: usize) -> Result<Option<CsvFile>> {
        Ok(self.list.get(i)?.and_then(|path| self.laid_out(i, path)))
    }

    /// File `i`, which was found already.
    pub fn file(&self, i: usize) -> CsvFile {
        self.laid_out(i, self.list.path(i))
            .expect("a file of the list that was asked for")
    }

    /// The layout of the first file, which the files after it start from.
    pub fn first(&self) -> &CsvFile {
        match &self.layout {
            CsvLayout::Same(first) => first,
            CsvLayout::Each(files) => &files[0],
        }
    }

    /// The path of file `i`, which was found already.
    pub fn path(&self, i: usize) -> String {
        self.list.path(i)
    }

    /// The one file, if there is exactly one, listing no further than a second.
    pub fn single(&self) -> Option<CsvFile> {
        self.list.single().map(|_| self.file(0))
    }

    /// The files found so far, without listing more.
    pub fn known(&self) -> Vec<String> {
        self.list.known()
    }

    /// The files found so far, laid out.
    pub fn known_files(&self) -> Vec<CsvFile> {
        (0..self.list.known().len()).map(|i| self.file(i)).collect()
    }

    /// Every file, listing the rest.
    pub fn all(&self) -> Result<Vec<String>> {
        self.list.all()
    }

    /// The list of the paths.
    pub fn list(&self) -> &crate::execution::multi_file::FileList {
        &self.list
    }

    /// Whether there is no file, listing until one is found.
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// Keeps the files found that `keep` says.
    pub fn retain(&mut self, keep: &[bool]) {
        if let CsvLayout::Each(files) = &mut self.layout {
            let mut kept = keep.iter();
            files.retain(|_| kept.next().copied().unwrap_or(true));
        }
        self.list = self.list.keep(keep);
    }

    /// Lists no more of the directories `wanted` is false for ([`crate::execution::multi_file::FileList::pruned`]).
    pub fn prune_directories(&mut self, wanted: pintaildb_common::file_system::DirectoryFilter) {
        // files with a layout each were all found already
        if matches!(self.layout, CsvLayout::Same(_))
            && let Some(list) = self.list.pruned(wanted)
        {
            self.list = list;
        }
    }
}

/// What the binder found out, and what the scan needs.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct CsvScanData {
    /// the function called (`read_csv`, `read_csv_auto`), which EXPLAIN names
    pub function_name: String,
    /// the arguments of the call, positional ones with an empty name, as the binder evaluated them
    /// (`LogicalGet::parameters` and `named_parameters`), which EXPLAIN (SQL) calls the function with again;
    /// `None` of a scan no call made, as that of COPY FROM
    pub call: Option<Vec<(String, Value)>>,
    pub files: CsvFiles,
    pub options: CsvReadOptions,
    /// the columns that come from the files
    pub names: Vec<String>,
    pub types: Vec<LogicalType>,
    pub parsing: Parsing,
    /// the columns that come from the directories of the files, after the rest
    pub hive: Vec<(String, LogicalType)>,
    /// the columns where NULL is the empty string
    pub force_not_null: Vec<bool>,
    /// whether the user set a column's type (`was_type_manually_set`)
    pub manual_types: Vec<bool>,
    /// the columns were given, so files aren't sniffed for them
    pub columns_set: bool,
    /// what sniffing found against what the user said
    pub mismatch: String,
    pub union_by_name: bool,
    /// whether a last column says which file a row is from (the `filename` option)
    pub filename: bool,
    /// the virtual columns, after the rest
    pub virtual_columns: Vec<crate::execution::multi_file::VirtualColumn>,
    /// where rejected rows go (`store_rejects`): a fragment has none, as its scan would write to the catalog
    #[serde(with = "crate::planner::fragment::none")]
    pub rejects: Option<CsvRejects>,
    /// the bytes of the first file that sniffing read, for the first scan (the CSV reader keeps
    /// the handle it sniffed with)
    #[serde(skip)]
    pub first_data: std::sync::Mutex<Option<Arc<Vec<u8>>>>,
    /// the columns of `output_types` the scan outputs, in order (`column_ids`); `None` for all.
    /// The others are not converted, so their values cannot fail.
    pub projection: Option<Vec<usize>>,
    /// Nothing reads any column (`COLUMN_IDENTIFIER_EMPTY`, a `count(*)`): the one column of `projection` is there for
    /// the rows to have a count, and is not converted, so no row fails.
    pub empty_projection: bool,
    /// the order the binder read the columns in, which projection pushdown keeps
    pub column_order: crate::execution::multi_file::ColumnOrder,
    /// `ExtraOperatorInfo::file_filters`: the filters that left files out, as text
    pub file_filters: String,
    /// how many files there were before filters left some out
    pub total_files: Option<usize>,
    /// the filters worked out for every file, that left files out and are no longer in the plan
    /// (`file_filter_expressions`), over the scan's output columns; EXPLAIN (SQL) reads all the files again, so
    /// it needs them
    pub pruned_filters: Vec<crate::planner::expression::BoundExpr>,
}

/// The tables that `store_rejects` fills (`CSVRejectsTable`).
#[derive(Debug, Clone)]
pub struct CsvRejects {
    pub errors: Arc<TableCatalogEntry>,
    pub scans: Arc<TableCatalogEntry>,
    pub limit: usize,
    /// how much of a line to keep, 0 for all of it
    pub line_size_limit: usize,
    pub scan_id: u64,
    /// the id of its first file: the scans of one query number their files on from each other
    pub file_offset: usize,
    pub user_arguments: Option<String>,
}

/// `CSVError`, of a row that a scan skipped.
#[derive(Debug)]
struct Reject {
    file: usize,
    line: usize,
    row_position: usize,
    position: Option<usize>,
    column: Option<usize>,
    column_name: Option<String>,
    kind: &'static str,
    text: String,
    message: String,
}

/// The lines that end in `data[start..end]`: a `\r\n` is one, even when the range ends between its two bytes (the
/// `\r` counts, and the `\n` after it does not).
fn count_lines(data: &[u8], start: usize, end: usize) -> usize {
    if start >= end {
        return 0;
    }
    // every carriage return, and every line feed that does not follow one: each byte against the one before it,
    // in two passes with nothing carried from byte to byte (this runs over every row of a file)
    let bytes = &data[start..end];
    let returns = bytes.iter().filter(|&&c| c == b'\r').count();
    let first = usize::from(bytes[0] == b'\n' && (start == 0 || data[start - 1] != b'\r'));
    let feeds = bytes[1..]
        .iter()
        .zip(&bytes[..bytes.len() - 1])
        .filter(|&(&c, &before)| c == b'\n' && before != b'\r')
        .count();
    returns + first + feeds
}

impl CsvScanData {
    pub fn output_types(&self) -> Vec<LogicalType> {
        let mut types = self.types.clone();
        if self.filename {
            types.push(LogicalType::VARCHAR);
        }
        types.extend(self.hive.iter().map(|(_, ty)| ty.clone()));
        types.extend(crate::execution::multi_file::virtual_types(&self.virtual_columns));
        types
    }

    /// The types of the columns the scan outputs.
    pub fn projected_types(&self) -> Vec<LogicalType> {
        let types = self.output_types();
        match &self.projection {
            Some(columns) => columns.iter().map(|&c| types[c].clone()).collect(),
            None => types,
        }
    }

    /// The output columns the scan outputs, by their position among all of them.
    pub fn projected_columns(&self) -> Vec<usize> {
        match &self.projection {
            Some(columns) => columns.clone(),
            None => (0..self.output_types().len()).collect(),
        }
    }
}

/// `Is this one of the values that mean NULL`, for the field of a row.
#[inline]
pub fn is_null(field: &Field<'_>, options: &CsvReadOptions, dialect: &Dialect) -> bool {
    if field.quoted && !options.allow_quoted_nulls {
        return false;
    }
    // `\\N` with strict mode off: what is left of it is one byte
    let unquoted_escaped = !dialect.strict && field.escaped && !field.quoted && field.text.len() == 1;
    options.null_strs.iter().any(|null| {
        let null = null.as_bytes();
        if null.len() == 2 && dialect.escape == Some(null[0]) {
            unquoted_escaped && null[1] == field.text[0]
        } else {
            !unquoted_escaped && null == &*field.text
        }
    })
}

fn varchar_vector(fields: &[Option<&Field<'_>>], options: &CsvReadOptions, dialect: &Dialect) -> Vector {
    let mut result = Vector::new(LogicalType::VARCHAR, fields.len());
    let mut nulls = Vec::new();
    // (`read_rows` let through only values that are UTF-8)
    result.set_strs(fields.iter().enumerate().map(|(row, field)| match field {
        Some(field) if !is_null(field, options, dialect) => &*field.text,
        _ => {
            nulls.push(row);
            &[][..]
        }
    }));
    for row in nulls {
        result.set_null(row, true);
    }
    result
}

/// `NewLineIdentifierToString`, of what the file uses.
pub fn new_line_identifier(dialect: &Dialect) -> &'static str {
    dialect.new_line.shown()
}

/// How far a scan got (`CSVGlobalState`).
#[derive(Debug, Default)]
pub struct CsvScanState {
    file: usize,
    data: Option<Arc<Vec<u8>>>,
    /// what `data` holds of the memory limit (`CSVBuffer::AllocateBuffer`, tag `CSV_READER`)
    memory: Option<super::temporary::Held>,
    scanner: Option<ValueScanner>,
    /// the file being read, if sniffing it found other than the first
    current: Option<CsvFile>,
    line: usize,
    rejects: Vec<Reject>,
    flushed: bool,
    virtual_rows: crate::execution::multi_file::VirtualRows,
    /// of a file read a buffer at a time, where `data` is in it
    stream: Option<Stream>,
    /// every file is read whole, for the error the scan of it finds first
    whole: bool,
    /// the one file read, of a scan whose threads read a file each
    only: Option<usize>,
    /// the size of the file being read, and how much of it was counted as scanned
    file_bytes: u64,
    bytes_counted: u64,
    /// the bytes scanned not yet given to the profiler
    bytes_pending: u64,
    /// the buffer of the values of a chunk's rows, empty between chunks ([`emptied`])
    fields: Vec<Field<'static>>,
}

/// A file read a buffer at a time (`CSVBufferManager`): the scan has the bytes of it from `base` on.
#[derive(Debug)]
struct Stream {
    path: String,
    base: u64,
    size: u64,
    buffer: usize,
    /// a row is scanned with at least this many bytes after its start, or the end of the file ([`Stream::new`])
    margin: usize,
}

impl Stream {
    /// The stream of the file at `path` of `size` bytes, in buffers of `buffer` bytes, of lines of at most `line`.
    /// A row is scanned with twice the longest line after its start, so that a line longer than that is one, and an
    /// error; or, if that is more than half a buffer, with the longest line and its line end after it, so that the
    /// file is still read a buffer at a time (C++ has `buffer_size` at least `max_line_size`). A line longer than
    /// that is cut short, and an error too, which the scan of the whole file gives ([`first_error`]).
    fn new(path: String, size: u64, buffer: usize, line: usize) -> Self {
        let margin = line.saturating_mul(2).min((buffer / 2).max(line.saturating_add(3)));
        Self {
            path,
            base: 0,
            size,
            buffer,
            margin,
        }
    }

    fn at_end(&self, data: &[u8]) -> bool {
        self.base + data.len() as u64 >= self.size
    }

    /// What a buffer of the stream holds: a buffer, or the margin and a quarter of a buffer more, so that each
    /// buffer scans rows that the one before didn't.
    fn read_size(&self) -> usize {
        self.buffer.max(self.margin.saturating_add(self.buffer / 4))
    }

    /// The bytes after `at` that the file has left, up to `len`.
    fn left(&self, at: u64, len: usize) -> usize {
        len.min(usize::try_from(self.size.saturating_sub(at)).unwrap_or(usize::MAX))
    }
}

/// Of a stream, the bytes after where the scanner is topped up from the file, those before it dropped, once fewer
/// than its margin are left (or with `force`, if any are left to read). The bytes kept and those read go straight
/// into one new buffer of [`Stream::read_size`] bytes, which `memory` holds of the limit with the old one until that
/// goes (`CSVBuffer::Next`).
fn refill(
    stream: &mut Stream,
    data: &mut Arc<Vec<u8>>,
    scanner: &mut ValueScanner,
    force: bool,
    memory: &mut Option<super::temporary::Held>,
) -> Result<()> {
    if stream.at_end(data) || (!force && data.len() - scanner.machine.position >= stream.margin) {
        return Ok(());
    }
    let cut = scanner.earliest();
    let at = stream.base + data.len() as u64;
    let keep = data.len() - cut;
    let more = stream.left(at, stream.read_size().saturating_sub(keep).max(1));
    let size = keep + more;
    hold(memory, data.len() + size, stream.buffer)?;
    let mut next = Vec::with_capacity(size);
    next.extend_from_slice(&data[cut..]);
    super::file_system::read_range_cached_into(&stream.path, at, more, &mut next)?;
    scanner.rebase(cut);
    stream.base += cut as u64;
    *data = Arc::new(next);
    hold(memory, data.len(), stream.buffer)
}

/// `memory` holding `bytes` of the limit for a CSV reader's buffers (tag `CSV_READER`), or C++'s out-of-memory error
/// for a buffer of `block` bytes.
fn hold(memory: &mut Option<super::temporary::Held>, bytes: usize, block: usize) -> Result<()> {
    let held = memory.get_or_insert_with(|| super::temporary::current().held(MemoryTag::CsvReader));
    held.set(bytes, || super::temporary::block_error(block))
}

/// The error a scan of all the files, each read whole, finds first: that of a scan of parts or buffers of them,
/// whose lines and positions are those of the whole file. `error` if, after all, it finds none.
fn first_error(scan: &CsvScanData, error: Error) -> Error {
    let mut whole = CsvScanState {
        whole: true,
        ..CsvScanState::default()
    };
    loop {
        match scan_chunk(scan, &mut whole) {
            Ok(Some(_)) => {}
            Ok(None) => return error,
            Err(first) => return first,
        }
    }
}

/// Whether threads can read the files of the scan a file each (`CSVGlobalState`, which hands out the files' buffers
/// as threads ask): a scan of more than one file that keeps no rejects, whose files are found as they are asked for
/// (`Some(None)`, a remote glob still being listed) or are all found (`Some(Some(count))`).
pub fn parallel_files(scan: &CsvScanData) -> Option<Option<usize>> {
    if scan.rejects.is_some() {
        return None;
    }
    if scan.files.list().listing() {
        return Some(None);
    }
    let count = scan.files.all().ok()?.len();
    (count >= 2).then_some(Some(count))
}

/// The rows of file `index` of the scan, in order, and whether there is such a file. An error is the one the scan of
/// the files in order finds first ([`first_error`]), as another file before this one may have one too.
pub fn scan_file(
    scan: &CsvScanData,
    index: usize,
    emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    bytes: &mut dyn FnMut(u64),
) -> Result<bool> {
    let found = match scan.files.get(index) {
        Ok(found) => found,
        Err(error) => return Err(first_error(scan, error)),
    };
    if found.is_none() {
        return Ok(false);
    }
    let mut state = CsvScanState {
        file: index,
        only: Some(index),
        ..CsvScanState::default()
    };
    loop {
        let chunk = scan_chunk(scan, &mut state);
        bytes(take_bytes_scanned(&mut state));
        match chunk {
            Ok(Some(chunk)) => emit(chunk)?,
            Ok(None) => return Ok(true),
            Err(error) => return Err(first_error(scan, error)),
        }
    }
}

/// The bytes of its files the scan read since this was last asked (`CSVFileScan::CountBytesScanned`).
pub fn take_bytes_scanned(state: &mut CsvScanState) -> u64 {
    std::mem::take(&mut state.bytes_pending)
}

/// `CSVBufferManager`: what of the file the buffers read so far hold, the file being read in buffers of
/// `buffer_size` up to where the scanner is.
fn count_bytes(state: &mut CsvScanState, buffer_size: usize, done: bool) {
    let read = match (&state.scanner, &state.data) {
        _ if done => state.file_bytes,
        // of a file read a buffer at a time, the buffers read so far
        _ if state.stream.is_some() => {
            let stream = state.stream.as_ref().expect("just checked");
            let data = state.data.as_ref().map_or(0, |data| data.len() as u64);
            (stream.base + data).min(state.file_bytes)
        }
        (Some(scanner), Some(data)) if !data.is_empty() => {
            let at =
                (scanner.machine.position.min(data.len()) as f64 / data.len() as f64 * state.file_bytes as f64) as u64;
            let buffer = buffer_size.max(1) as u64;
            (at / buffer + 1).saturating_mul(buffer).min(state.file_bytes)
        }
        _ => state.bytes_counted,
    };
    if read > state.bytes_counted {
        state.bytes_pending += read - state.bytes_counted;
        state.bytes_counted = read;
    }
}

/// `CSVFileScan`: a file after the first, as sniffing it finds it, with its columns found by name.
fn sniff_next_file(scan: &CsvScanData, file: &CsvFile, data: &[u8]) -> Result<CsvFile> {
    let first = scan.files.first();
    let as_first = || CsvFile {
        path: file.path.clone(),
        dialect: first.dialect.clone(),
        header: first.header,
        skip: first.skip,
        rows_until_header: first.rows_until_header,
        columns: first.columns,
        mapping: first.mapping.clone(),
    };
    // an empty file is not sniffed: it has the schema of the scan, and no rows
    if data.is_empty() {
        return Ok(as_first());
    }
    let columns = scan
        .columns_set
        .then_some((scan.names.as_slice(), scan.types.as_slice()));
    let sniffed = match sniff(data, &file.path, &scan.options, columns) {
        Ok(sniffed) => sniffed,
        Err(_) if scan.options.ignore_errors => return Ok(as_first()),
        Err(error) => return Err(error),
    };
    let same_shape = sniffed.names.len() == scan.names.len();
    let by_name: Vec<Option<usize>> = scan
        .names
        .iter()
        .map(|name| sniffed.names.iter().position(|n| n.eq_ignore_ascii_case(name)))
        .collect();
    // `SchemasMatch` of the minimal sniffer: a file of one row whose types match takes the names of the scan,
    // and keeps the header option of the first file
    let single_row_match =
        !by_name.iter().all(Option::is_some) && sniffed.lines_sniffed <= 1 && same_shape && sniffed.types == scan.types;
    if single_row_match {
        return Ok(CsvFile {
            path: file.path.clone(),
            columns: sniffed.names.len(),
            header: first.header,
            skip: sniffed.skip,
            rows_until_header: sniffed.rows_until_header,
            dialect: sniffed.dialect,
            mapping: (0..scan.names.len()).map(Some).collect(),
        });
    }
    // `CSVSchema::SchemasMatch`: a column it has by name has to cast to the type of the schema
    let mistyped: Vec<String> = scan
        .names
        .iter()
        .zip(&by_name)
        .enumerate()
        .filter_map(|(column, (name, found))| {
            let found = (*found)?;
            let (has, expected) = (sniffed.types.get(found)?, scan.types.get(column)?);
            (!crate::planner::binder::can_we_cast_it(has.id(), expected.id())).then(|| {
                format!("Column with name: \"{name}\" is expected to have type: {expected} But has type: {has}\n")
            })
        })
        .collect();
    let mapping = if by_name.iter().all(Option::is_some)
        && !mistyped.is_empty()
        && !scan.columns_set
        && !scan.filename
        && scan.hive.is_empty()
        && !scan.options.ignore_errors
    {
        let mut error = format!(
            "Schema mismatch between globbed files.\nMain file schema: {}\nCurrent file: {}\n",
            first.path, file.path
        );
        error.extend(mistyped);
        error += "Potential Fixes \n* Consider setting union_by_name=true.\n* Consider setting files_to_sniff to a \
                  higher value (e.g., files_to_sniff = -1)\n";
        return Err(Error::new(ErrorKind::InvalidInput, error));
    } else if by_name.iter().all(Option::is_some) {
        by_name
    } else if same_shape && (!sniffed.header || !first.header) {
        (0..scan.names.len()).map(Some).collect()
    } else if (scan.filename || !scan.hive.is_empty())
        && !by_name
            .iter()
            .enumerate()
            .any(|(column, found)| found.is_none() && reads_column(scan, column))
    {
        // `MultiFileColumnMapper` maps the columns that are read: one that nothing reads is not missing
        by_name
    } else if scan.filename || !scan.hive.is_empty() {
        // `MultiFileOptions::AnySet`: the sniffer leaves the mismatch to `MultiFileColumnMapper`
        let missing = scan
            .names
            .iter()
            .zip(&by_name)
            .enumerate()
            .find(|(column, (_, found))| found.is_none() && reads_column(scan, *column))
            .map(|(_, pair)| pair);
        let missing = missing.map_or("", |(name, _)| name.as_str());
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!(
                "Failed to read file \"{path}\": schema mismatch in glob: column \"{missing}\" was read from the \
                 original file \"{original}\", but could not be found in file \"{path}\".\nCandidate names: \
                 {candidates}\nIf you are trying to read files with different schemas, try setting union_by_name=True",
                path = file.path,
                original = first.path,
                candidates = sniffed.names.join(", "),
            ),
        ));
    } else if scan.options.ignore_errors {
        // `AdaptiveSniff`: ignoring errors, the file goes on with its own schema, its columns found by name
        by_name
    } else {
        let mut error = format!(
            "Schema mismatch between globbed files.\nMain file schema: {}\nCurrent file: {}\n",
            first.path, file.path
        );
        for (name, found) in scan.names.iter().zip(&by_name) {
            if found.is_none() {
                error += &format!("Column with name: \"{name}\" is missing\n");
            }
        }
        error += "Potential Fixes \n* Consider setting union_by_name=true.\n* Consider setting files_to_sniff to a \
                  higher value (e.g., files_to_sniff = -1)\n";
        return Err(Error::new(ErrorKind::InvalidInput, error));
    };
    Ok(CsvFile {
        path: file.path.clone(),
        columns: sniffed.names.len(),
        header: sniffed.header,
        skip: sniffed.skip,
        rows_until_header: sniffed.rows_until_header,
        dialect: sniffed.dialect,
        mapping,
    })
}

/// `buffer_size_option` of the options (`CSVReaderOptions::Verify`): what a buffer of a file holds, `ROWS_PER_BUFFER`
/// lines of the default longest size, or of a longer one the user set.
pub fn buffer_size(options: &CsvReadOptions) -> usize {
    const MAX_LINE_SIZE_DEFAULT: usize = 2_000_000;
    options.buffer_size.unwrap_or_else(|| {
        let line = options.max_line_size.filter(|line| *line > MAX_LINE_SIZE_DEFAULT);
        super::file_system::BUFFER_ROWS.saturating_mul(line.unwrap_or(MAX_LINE_SIZE_DEFAULT))
    })
}

/// The size of the file at `path`, if it is larger than a buffer and is read as it is: one that is read a buffer at
/// a time.
pub fn streamed_size(path: &str, options: &CsvReadOptions) -> Option<u64> {
    try_streamed_size(path, options).ok().flatten()
}

/// [`streamed_size`], with the error a remote file fails to open with (see
/// [`super::file_system::try_plain_file_size`]): the binder's, which reads the file next and would fail with it.
pub fn try_streamed_size(path: &str, options: &CsvReadOptions) -> Result<Option<u64>> {
    let encoding = options.encoding.as_deref().unwrap_or("utf-8").to_lowercase();
    if !matches!(encoding.as_str(), "utf-8" | "utf8") {
        return Ok(None);
    }
    let Some(size) = super::file_system::try_plain_file_size(path, options.compression)? else {
        return Ok(None);
    };
    Ok((size > buffer_size(options) as u64).then_some(size))
}

/// `CSVIterator::ROWS_PER_THREAD`: a thread scans as many bytes of a file as this many lines of the longest size
/// (`BytesPerThread`).
const ROWS_PER_THREAD: usize = 4;

/// The parts of a file that threads scan at once (`CSVBoundary`). Part `i` is meant to start `i` times
/// `bytes_per_thread` after the first row, and starts after the first row end at or past that: each thread reads its
/// part, waits for where the part before says its own starts, finds where the next starts in what it read, says so,
/// and scans its rows. The threads read the file once, and at once; only finding the next start, from a row start,
/// goes one part after the other.
#[derive(Debug)]
pub struct CsvMorsels {
    data: MorselData,
    /// where the first row starts
    begin: usize,
    bytes_per_thread: usize,
    /// read past where the next part is meant to start, for the row that ends after it
    slack: usize,
    dialect: Dialect,
    transitions: Arc<super::csv_state_machine::Transitions>,
    /// the quote and escape of the file
    quotes: Vec<u8>,
    starts: std::sync::Mutex<PartStarts>,
    found: std::sync::Condvar,
    /// the first buffer of the file, which the first part scans if it holds it, and what it holds of the limit
    head: std::sync::Mutex<Option<(Arc<Vec<u8>>, Held)>>,
    /// as many parts as the file can have: those past its last are empty
    count: usize,
    end: usize,
    /// what `data` holds of the limit, when it is in memory
    _memory: Option<super::temporary::Held>,
}

/// What a buffer holds of the memory limit.
type Held = Option<super::temporary::Held>;

/// A part's bytes: a buffer, and where in it they start and end.
type PartBytes = (Arc<Vec<u8>>, usize, usize);

/// Where the parts start, as far as the threads found them.
#[derive(Debug)]
struct PartStarts {
    starts: Vec<Option<usize>>,
    /// a thread failed, and reports it: the others stop
    failed: bool,
}

/// Where the parts of a file are: in what sniffing read of it, or in the file, which each part reads of.
#[derive(Debug)]
enum MorselData {
    Memory(Arc<Vec<u8>>),
    File(String),
}

/// What a part's bytes tell of where the next starts.
enum NextStart {
    At(usize),
    /// the rest of the file is the part's
    End,
    /// the row that ends the part goes on past them
    More,
}

impl CsvMorsels {
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Where part `i` is meant to start.
    fn nominal(&self, i: usize) -> usize {
        if i == 0 {
            self.begin
        } else {
            self.begin
                .saturating_add(i.saturating_mul(self.bytes_per_thread))
                .min(self.end)
        }
    }

    /// The bytes of part `index`, in a buffer, and where in it they start and end; `None` for a part past the file's
    /// last, or once a thread failed (which reports it). `memory` holds the buffer of the limit.
    fn part(
        &self,
        scan: &CsvScanData,
        index: usize,
        memory: &mut Option<super::temporary::Held>,
    ) -> Result<Option<PartBytes>> {
        let found = self.find(scan, index, memory);
        if found.is_err() {
            self.starts.lock().expect("not poisoned").failed = true;
            self.found.notify_all();
        }
        found
    }

    fn find(
        &self,
        scan: &CsvScanData,
        index: usize,
        memory: &mut Option<super::temporary::Held>,
    ) -> Result<Option<PartBytes>> {
        let size = self.end;
        let target = self.nominal(index + 1);
        // the part's bytes are read before its start is known, while the parts before find theirs
        let to = (target + self.slack).min(size);
        let mut buffer = self.read(index, self.nominal(index), to, memory)?;
        let mut end = to.min(buffer.1 + buffer.0.len());
        // where the next part starts, found before the part before says where this one does, from where it most
        // likely does: after the first `\n` of what this part read. The parts after wait for the next start, and
        // finding it goes over all of the part; found while waiting, the parts wait one for the other only as long as
        // it takes to say so, and not for a thread that is not running. A guess that was right is the same search
        // from the same start in the same bytes, and gives what it would after the wait; one that was wrong, or that
        // gave no answer in these bytes, is not used.
        let guessed = if index == 0 {
            None
        } else {
            self.guess_next(&buffer, self.nominal(index), end, target)
        };
        let Some(start) = self.wait(index)? else {
            return Ok(None);
        };
        if start >= size {
            self.publish(index + 1, size);
            return Ok(None);
        }
        if let Some((guess, next)) = guessed
            && guess == start
        {
            self.publish(index + 1, next);
            let (data, offset) = (&buffer.0, buffer.1);
            return Ok(Some((Arc::clone(data), start - offset, next - offset)));
        }
        loop {
            if start < buffer.1 || start >= end {
                // (a row that started in a part before went on past what this one read)
                end = (start + self.bytes_per_thread + self.slack).min(size);
                buffer = self.read(usize::MAX, start, end, memory)?;
            }
            let (data, offset) = (&buffer.0, buffer.1);
            // only the bytes up to `end` are looked at: a buffer that has all of the file (one that was compressed)
            // goes on past them, and each part would go over the rest of the file
            let seen = &data[..(end - offset).min(data.len())];
            let next = match self.next_start(scan, seen, offset, start, target.max(start + 1))? {
                NextStart::At(next) => next,
                NextStart::End => size,
                NextStart::More => {
                    end = (end + (end - start).max(self.slack)).min(size);
                    buffer = self.read(usize::MAX, start, end, memory)?;
                    continue;
                }
            };
            self.publish(index + 1, next);
            let data = Arc::clone(data);
            return Ok(Some((data, start - offset, next - offset)));
        }
    }

    /// Where this part most likely starts, after the first `\n` in `buffer` from the byte before `nominal` (where it
    /// is meant to start) up to `end`, and where the next part starts if it does: the search [`Self::find`] makes
    /// once it knows, in the same bytes. `None` where the search needs more bytes than these or fails (which the
    /// search after the wait reports).
    fn guess_next(
        &self,
        buffer: &(Arc<Vec<u8>>, usize),
        nominal: usize,
        end: usize,
        target: usize,
    ) -> Option<(usize, usize)> {
        let (data, offset) = (&buffer.0, buffer.1);
        let seen = &data[..end.saturating_sub(offset).min(data.len())];
        // (a part starts at or after where it is meant to: after a `\n` at or after the byte before)
        let from = nominal.saturating_sub(1).max(offset) - offset;
        let guess = offset + from + memchr::memchr(b'\n', seen.get(from..)?)? + 1;
        if guess >= end {
            return None;
        }
        match self.search_next(seen, offset, guess, target.max(guess + 1))? {
            NextStart::At(next) => Some((guess, next)),
            NextStart::End => Some((guess, self.end)),
            NextStart::More => None,
        }
    }

    /// Bytes `from..to` of the file, in a buffer with where it starts, held of the limit: the head, for the first
    /// part if it holds them, or all of the file when sniffing read it whole.
    fn read(
        &self,
        index: usize,
        from: usize,
        to: usize,
        memory: &mut Option<super::temporary::Held>,
    ) -> Result<(Arc<Vec<u8>>, usize)> {
        let path = match &self.data {
            MorselData::Memory(data) => return Ok((Arc::clone(data), 0)),
            MorselData::File(path) => path,
        };
        if index == 0
            && let Some((head, held)) = self.head.lock().expect("not poisoned").take()
            && head.len() >= to
        {
            *memory = held;
            return Ok((head, 0));
        }
        let to = to.max(from);
        // (the buffer before is given back first)
        hold(memory, 0, 0)?;
        hold(memory, to - from, to - from)?;
        Ok((
            Arc::new(super::file_system::read_range_cached(path, from as u64, to - from)?),
            from,
        ))
    }

    /// Where part `index` starts, once the part before found it; `None` if a thread failed.
    fn wait(&self, index: usize) -> Result<Option<usize>> {
        let mut starts = self.starts.lock().expect("not poisoned");
        loop {
            if starts.failed {
                return Ok(None);
            }
            if let Some(start) = starts.starts[index] {
                return Ok(Some(start));
            }
            starts = self
                .found
                .wait_timeout(starts, std::time::Duration::from_millis(50))
                .expect("not poisoned")
                .0;
            pintaildb_common::interrupt::check()?;
        }
    }

    fn publish(&self, index: usize, start: usize) {
        if let Some(slot) = self.starts.lock().expect("not poisoned").starts.get_mut(index) {
            *slot = Some(start);
        }
        self.found.notify_all();
    }

    /// Where the first row start at or past `target` is, in `data` (at `offset` in the file) from `start`, where a row
    /// starts. In bytes with no quote or escape, after the next `\n`; in a file that quotes the plain way, where
    /// [`FastRowEnds`] finds it; else where the state machine does ([`RowEnds`]).
    fn next_start(
        &self,
        scan: &CsvScanData,
        data: &[u8],
        offset: usize,
        start: usize,
        target: usize,
    ) -> Result<NextStart> {
        self.search_next(data, offset, start, target).ok_or_else(|| {
            // the scan of the file finds the error, with its line
            first_error(
                scan,
                Error::new(
                    ErrorKind::InvalidInput,
                    "The CSV Parser state machine reached an invalid state.",
                ),
            )
        })
    }

    /// [`Self::next_start`], `None` where the state machine reached an invalid state.
    fn search_next(&self, data: &[u8], offset: usize, start: usize, target: usize) -> Option<NextStart> {
        let size = self.end;
        let from = start - offset;
        let to_end = offset + data.len() >= size;
        let none = || if to_end { NextStart::End } else { NextStart::More };
        if !self
            .quotes
            .iter()
            .any(|&byte| memchr::memchr(byte, &data[from..]).is_some())
        {
            let at = (target - 1).max(start) - offset;
            return Some(match data.get(at..).and_then(|rest| memchr::memchr(b'\n', rest)) {
                Some(newline) if offset + at + newline + 1 < size => NextStart::At(offset + at + newline + 1),
                Some(_) => NextStart::End,
                None => none(),
            });
        }
        let mut starts = Vec::new();
        if let Some(mut fast) = FastRowEnds::new(&self.dialect) {
            let mut next = target;
            if fast.scan(data, from, offset, size, self.bytes_per_thread, &mut next, &mut starts) {
                return Some(starts.first().map_or_else(none, |&at| NextStart::At(at)));
            }
            starts.clear();
        }
        let mut machine = Machine::with_transitions(self.dialect.clone(), Arc::clone(&self.transitions), from);
        let mut ends = RowEnds {
            offset,
            next: target,
            size,
            bytes_per_thread: self.bytes_per_thread,
            carry_on: self.dialect.new_line == NewLine::CarryOn,
            starts: &mut starts,
            invalid: false,
        };
        machine.process(data, &mut ends);
        if ends.invalid {
            return None;
        }
        Some(starts.first().map_or_else(none, |&at| NextStart::At(at)))
    }
}

/// The parts of the scan's file for threads, if it is one they can scan at once and gives each more than one.
///
/// C++ starts each part at what looks like the start of a line (`StringValueScanner::SetStart`), which a newline in
/// a quoted value can fool. Here a part starts after a `\n` that ends a row, found from the row start before it
/// ([`CsvMorsels`]). Each part then scans to the rows scanning the whole file does. A scan of more than one file, of
/// rejects, or of what one is ignoring, is a scan on one thread.
pub fn parallel_morsels(scan: &CsvScanData) -> Option<CsvMorsels> {
    let file = scan.files.single()?;
    let options = &scan.options;
    if scan.filename
        || !scan.hive.is_empty()
        // the virtual columns come after the file's, and number its rows from its start
        || !(scan.virtual_columns.is_empty()
            || scan.projection.as_ref().is_some_and(|columns| columns.iter().all(|&c| c < scan.types.len())))
        || scan.rejects.is_some()
        || options.ignore_errors
        || matches!(file.dialect.new_line, NewLine::SingleR)
    {
        return None;
    }
    let bytes_per_thread = options.maximum_line_size().saturating_mul(ROWS_PER_THREAD).max(1);
    let mut first = scan.first_data.lock().expect("not poisoned");
    let in_memory = first.as_ref().map(|data| data.len() as u64);
    let size = match in_memory {
        Some(size) => size,
        None => streamed_size(&file.path, options)?,
    } as usize;
    if size < 2 * bytes_per_thread {
        return None;
    }
    let machine = Machine::new(file.dialect.clone(), 0);
    let rows = usize::from(file.header) + file.skip;
    let slack = (bytes_per_thread / 64).max(4096);
    // the start of the file, held of the limit: the rows before the first, and the first part, which scans it. Without
    // the room for it, the scan is one on one thread, which reads a buffer at a time and fails as C++ does if it has to
    let buffer = buffer_size(options).max(1);
    let head_size = buffer.min(
        (rows + 1)
            .saturating_mul(options.maximum_line_size())
            .saturating_add(bytes_per_thread + slack),
    );
    let mut head_memory = None;
    let head = match first.as_ref() {
        Some(data) => Arc::clone(data),
        None => {
            hold(&mut head_memory, head_size, buffer).ok()?;
            Arc::new(super::file_system::read_range_cached(&file.path, 0, head_size).ok()?)
        }
    };
    let bom = if head.starts_with(&[0xef, 0xbb, 0xbf]) { 3 } else { 0 };
    let begin = skip_rows(&head, &machine.dialect, &machine.transitions(), bom, rows);
    if begin + bytes_per_thread > head.len() {
        return None;
    }
    // a file sniffing read whole is held of the limit while the parts are scanned
    let mut memory = None;
    let data = match first.take() {
        Some(data) => {
            hold(&mut memory, data.len(), buffer.max(data.len())).ok()?;
            MorselData::Memory(data)
        }
        None => MorselData::File(file.path.clone()),
    };
    // each part starts `bytes_per_thread` or more after the one before
    let count = (size - begin).div_ceil(bytes_per_thread);
    let mut starts = vec![None; count + 1];
    starts[0] = Some(begin);
    Some(CsvMorsels {
        head: std::sync::Mutex::new(matches!(data, MorselData::File(_)).then_some((head, head_memory))),
        data,
        begin,
        bytes_per_thread,
        slack,
        dialect: file.dialect.clone(),
        transitions: machine.transitions(),
        quotes: [file.dialect.quote, file.dialect.escape]
            .into_iter()
            .flatten()
            .collect(),
        starts: std::sync::Mutex::new(PartStarts { starts, failed: false }),
        found: std::sync::Condvar::new(),
        count,
        end: size,
        _memory: memory,
    })
}

/// Where parts start in a file that quotes its values the plain way, found from its quotes and line ends alone:
/// the bytes between them are passed over (`memchr`), where the state machine looks at every byte. A quote opens a
/// value at the start of a field; in the value, two quotes are a quote, and a quote before the delimiter or the end
/// of a line closes it; a line ends as the file's lines do, with a `\n` or with a `\r\n`. Anything else (a quote
/// in the middle of a value, something after the closing quote, a `\r` or a `\n` that is not the file's line end)
/// is not for this: [`FastRowEnds::scan`] says so, and the state machine, which knows all of it, takes over from the
/// last part found. So the parts are the state machine's, which a test checks on texts of every such kind. Short of
/// where the next part can start, lines that end with a `\n` need only their quotes looked at, as only quotes change
/// what a `\n` is; past it, every line end is.
#[derive(Debug)]
struct FastRowEnds {
    quote: u8,
    delimiter: u8,
    /// lines end with `\r\n` (`NewLine::CarryOn`), not with `\n`
    carry_on: bool,
    /// two quotes in a value are a quote: the quote is the escape too (with no escape, they are not plain)
    doubles: bool,
    /// in a quoted value
    quoted: bool,
    /// the last byte of the buffer before was a quote in a quoted value: what it is shows in this buffer
    pending_quote: bool,
    /// the last byte of the buffer before was a `\r` outside of a value: a `\n` has to follow
    expect_feed: bool,
    /// the byte before this buffer; a line feed before the first, which starts at a row
    before: u8,
    /// where in the file the line being read starts: an empty line ends no row, as the state machine has it
    line_start: Option<usize>,
}

impl FastRowEnds {
    /// The scanner for `dialect`, if it quotes the plain way: a quote that is its own escape (or none), a delimiter
    /// of one byte, no comments, lines that end with `\n` or `\r\n`.
    fn new(dialect: &super::csv_state_machine::Dialect) -> Option<Self> {
        let quote = dialect.quote?;
        let &[delimiter] = dialect.delimiter.as_slice() else {
            return None;
        };
        let carry_on = match dialect.new_line {
            NewLine::SingleN => false,
            NewLine::CarryOn => true,
            _ => return None,
        };
        let plain = dialect.escape.is_none_or(|escape| escape == quote)
            && dialect.comment.is_none()
            && !matches!(quote, b'\n' | b'\r')
            && !matches!(delimiter, b'\n' | b'\r')
            && quote != delimiter;
        plain.then_some(Self {
            quote,
            delimiter,
            carry_on,
            doubles: dialect.escape == Some(quote),
            quoted: false,
            pending_quote: false,
            expect_feed: false,
            before: b'\n',
            line_start: None,
        })
    }

    /// What follows a quote in a quoted value: `Some(true)` for the quote it escapes, `Some(false)` for the end of
    /// the value (what ends the line is looked at as the bytes outside of values are), `None` for what is not plain.
    fn after_quote(&self, data: &[u8], at: usize) -> Option<bool> {
        match data.get(at).copied() {
            // the end of the file closes it
            None => Some(false),
            Some(byte) if byte == self.quote => self.doubles.then_some(true),
            Some(byte) if byte == self.delimiter || byte == b'\n' || byte == b'\r' => Some(false),
            Some(_) => None,
        }
    }

    /// Goes over `data`, the buffer at `offset` of a file of `size` bytes, from `from`: the starts of the rows at or
    /// past `next` go onto `starts`, each `bytes_per_thread` or more after the one before. `false` if the buffer is
    /// not plain: what `starts` has by then are starts of rows all the same.
    #[allow(clippy::too_many_arguments)]
    fn scan(
        &mut self,
        data: &[u8],
        from: usize,
        offset: usize,
        size: usize,
        bytes_per_thread: usize,
        next: &mut usize,
        starts: &mut Vec<usize>,
    ) -> bool {
        let mut at = from.min(data.len());
        if at == data.len() {
            return true;
        }
        let line_start = *self.line_start.get_or_insert(offset + at);
        let mut line_start = line_start;
        if std::mem::take(&mut self.expect_feed) && data[at] != b'\n' {
            return false;
        }
        if std::mem::take(&mut self.pending_quote) {
            match self.after_quote(data, at) {
                Some(true) => at += 1,
                Some(false) => self.quoted = false,
                None => return false,
            }
        }
        while at < data.len() {
            if self.quoted {
                let Some(found) = memchr::memchr(self.quote, &data[at..]) else {
                    break;
                };
                let quote = at + found;
                if quote + 1 == data.len() && offset + data.len() < size {
                    // what follows is in the next buffer
                    self.pending_quote = true;
                    break;
                }
                match self.after_quote(data, quote + 1) {
                    Some(true) => at = quote + 2,
                    Some(false) => {
                        self.quoted = false;
                        at = quote + 1;
                    }
                    None => return false,
                }
                continue;
            }
            // outside of a value: a quote opens one, and a line end ends a row
            let far = (*next).saturating_sub(offset + 1).min(data.len());
            let found = if !self.carry_on && at < far {
                // short of where the next part can start, lines that end with a `\n` need only their quotes looked
                // at (and a `\r`, which isn't plain): the line the next quote is on starts after the last `\n`
                let found = memchr::memchr2(self.quote, b'\r', &data[at..far]).map(|found| at + found);
                if let Some(newline) = memchr::memrchr(b'\n', &data[at..found.unwrap_or(far)]) {
                    line_start = offset + at + newline + 1;
                }
                match found {
                    Some(found) => found,
                    None => {
                        at = far;
                        continue;
                    }
                }
            } else {
                let Some(found) = memchr::memchr3(self.quote, b'\n', b'\r', &data[at..]).map(|found| at + found) else {
                    break;
                };
                found
            };
            let before = if found == 0 { self.before } else { data[found - 1] };
            match data[found] {
                b'\r' => {
                    // only as the first byte of the file's line end
                    if !self.carry_on {
                        return false;
                    }
                    match data.get(found + 1) {
                        Some(b'\n') => {}
                        Some(_) => return false,
                        None if offset + data.len() < size => self.expect_feed = true,
                        None => return false,
                    }
                }
                b'\n' => {
                    if self.carry_on && before != b'\r' {
                        return false;
                    }
                    let end = offset + found - usize::from(self.carry_on);
                    let start = offset + found + 1;
                    // (a row, not an empty line)
                    if end > line_start && start >= *next && start < size {
                        starts.push(start);
                        *next = start + bytes_per_thread;
                    }
                    line_start = start;
                }
                // a quote opens a value only where a field starts
                _ => {
                    if before != self.delimiter && before != b'\n' {
                        return false;
                    }
                    self.quoted = true;
                }
            }
            at = found + 1;
        }
        self.before = data[data.len() - 1];
        self.line_start = Some(line_start);
        true
    }
}

/// Where parts start in a file the state machine runs over a buffer at a time: after the `\n` of the first row end
/// at or past where the next part can start. A row that ends with a `\r\n` across buffers is passed over.
struct RowEnds<'a> {
    /// where the buffer is in the file
    offset: usize,
    next: usize,
    size: usize,
    bytes_per_thread: usize,
    /// a `\r\n` ends a row, not a `\r` and an empty line
    carry_on: bool,
    starts: &'a mut Vec<usize>,
    invalid: bool,
}

impl RowEnds<'_> {
    /// A row ended at the byte at `position`.
    fn ended(&mut self, data: &[u8], position: usize) {
        let after = match data[position] {
            b'\n' => position + 1,
            b'\r' if self.carry_on && data.get(position + 1) == Some(&b'\n') => position + 2,
            _ => return,
        };
        let start = self.offset + after;
        if start >= self.next && start < self.size {
            self.starts.push(start);
            self.next = start + self.bytes_per_thread;
        }
    }
}

impl super::csv_state_machine::Sink for RowEnds<'_> {
    fn add_value(&mut self, _machine: &Machine, _data: &[u8], _position: usize) {}

    fn add_row(&mut self, _machine: &Machine, data: &[u8], position: usize) -> bool {
        self.ended(data, position);
        false
    }

    fn empty_line(&mut self, _machine: &Machine, _position: usize) -> bool {
        false
    }

    fn invalid_state(&mut self) {
        self.invalid = true;
    }

    fn is_comment_set(&self) -> bool {
        false
    }

    fn set_comment(&mut self, _machine: &Machine, _position: usize) {}

    fn unset_comment(&mut self, _machine: &Machine, _data: &[u8], _position: usize) -> bool {
        false
    }
}

/// The rows of part `index` of `morsels`, typed, in order. If they have an error, it is the one the scan of the
/// whole file on one thread finds first: the part has no line numbers of the file, and an earlier part may fail too.
pub fn scan_morsel(
    scan: &CsvScanData,
    morsels: &CsvMorsels,
    index: usize,
    emit: &mut dyn FnMut(DataChunk) -> Result<()>,
) -> Result<()> {
    let file = &scan.files.file(0);
    // the part's bytes, which a thread holds of the limit while it scans them
    let mut memory = None;
    let Some((buffer, start, end)) = morsels.part(scan, index, &mut memory)? else {
        return Ok(());
    };
    let data = &buffer[start..end];
    let mut state = CsvScanState {
        scanner: Some(ValueScanner::new(Machine::new(file.dialect.clone(), 0))),
        ..CsvScanState::default()
    };
    loop {
        match read_rows(data, scan, file, &mut state, None) {
            Ok(Some(chunk)) => emit(project(scan, chunk))?,
            Ok(None) => return Ok(()),
            // the whole file again, read from it, as the parts took what sniffing read
            Err(error) => return Err(first_error(scan, error)),
        }
    }
}

/// The bytes of the file a scan in parts reads: all of them, which the first part counts.
pub fn morsel_bytes(scan: &CsvScanData, morsels: &CsvMorsels, index: usize) -> u64 {
    if index != 0 {
        return 0;
    }
    super::file_system::file_size(&scan.files.path(0)).unwrap_or(morsels.end as u64)
}

/// The columns of `chunk` that the scan outputs: of a part of a file, none of them virtual.
fn project(scan: &CsvScanData, chunk: DataChunk) -> DataChunk {
    match &scan.projection {
        Some(columns) => {
            let count = chunk.len();
            DataChunk::from_columns(columns.iter().map(|&c| chunk.column(c).clone()).collect(), count)
        }
        None => chunk,
    }
}

/// The next rows of the scan, typed. `None` when all files are done.
pub fn scan_chunk(scan: &CsvScanData, state: &mut CsvScanState) -> Result<Option<DataChunk>> {
    let Some(chunk) = scan_file_chunk(scan, state)? else {
        return Ok(None);
    };
    let path = &scan.files.path(state.file);
    let chunk = crate::execution::multi_file::append_virtual_columns(
        chunk,
        &scan.virtual_columns,
        path,
        state.file,
        &mut state.virtual_rows,
        None,
    )?;
    Ok(Some(project(scan, chunk)))
}

fn scan_file_chunk(scan: &CsvScanData, state: &mut CsvScanState) -> Result<Option<DataChunk>> {
    loop {
        if state.only.is_some_and(|only| only != state.file) {
            return Ok(None);
        }
        let Some(file) = scan.files.get(state.file)? else {
            flush_rejects(scan, state)?;
            return Ok(None);
        };
        let file = &file;
        if state.data.is_none() {
            let cached = if state.file == 0 {
                scan.first_data.lock().expect("not poisoned").take()
            } else {
                None
            };
            // a file larger than a buffer is read a buffer at a time, unless what the scan reports of rows it
            // drops says where in the file they are
            let streamed = (!state.whole
                && cached.is_none()
                && scan.rejects.is_none()
                && !scan.options.ignore_errors
                && !(state.file > 0 && scan.options.auto_detect && !scan.union_by_name))
                .then(|| streamed_size(&file.path, &scan.options))
                .flatten();
            state.stream = None;
            let data = match (cached, streamed) {
                (Some(data), _) if !state.whole => data,
                (_, Some(size)) => {
                    let buffer = buffer_size(&scan.options);
                    let stream = Stream::new(file.path.clone(), size, buffer, scan.options.maximum_line_size());
                    let first = stream.left(0, stream.read_size());
                    hold(&mut state.memory, first, buffer)?;
                    state.stream = Some(stream);
                    Arc::new(super::file_system::read_range_cached(&file.path, 0, first)?)
                }
                _ => Arc::new(read_csv_file(&file.path, &scan.options)?),
            };
            hold(
                &mut state.memory,
                data.len(),
                buffer_size(&scan.options).max(data.len()),
            )?;
            let bom = if data.starts_with(&[0xef, 0xbb, 0xbf]) { 3 } else { 0 };
            state.current = if state.file > 0 && scan.options.auto_detect && !scan.union_by_name {
                Some(sniff_next_file(scan, file, &data)?)
            } else {
                None
            };
            state.file_bytes = super::file_system::file_size(&file.path).unwrap_or(data.len() as u64);
            state.bytes_counted = 0;
            let file = state.current.as_ref().unwrap_or(file);
            let machine = Machine::new(file.dialect.clone(), bom);
            let rows = usize::from(file.header) + file.skip;
            let begin = skip_rows(&data, &machine.dialect, &machine.transitions(), bom, rows);
            // `CSVError::LineSizeError`: the header is a line too
            if file.header {
                let header_start = skip_rows(&data, &machine.dialect, &machine.transitions(), bom, rows - 1);
                let header = &data[header_start..begin.max(header_start)];
                let end = header
                    .iter()
                    .rposition(|&c| c != b'\n' && c != b'\r')
                    .map_or(0, |at| at + 1);
                // (the comment lines skipped before it are not part of its line)
                let line_start = header[..end].iter().rposition(|&c| c == b'\n').map_or(0, |at| at + 1);
                let size = end - line_start;
                if size > scan.options.maximum_line_size() {
                    return Err(line_size_error(&scan.options, size));
                }
            }
            // rows to skip past the first buffer: the file is read whole
            if state
                .stream
                .as_ref()
                .is_some_and(|stream| !stream.at_end(&data) && begin >= data.len())
            {
                state.stream = None;
                state.whole = true;
                let result = scan_file_chunk(scan, state);
                state.whole = false;
                return result;
            }
            // a first row too close to the end of the first buffer: the first buffer goes on, by a buffer
            let mut data = data;
            if let Some(stream) = &state.stream
                && !stream.at_end(&data)
                && begin + stream.margin > data.len()
            {
                let more = stream.left(data.len() as u64, stream.read_size());
                hold(&mut state.memory, 2 * data.len() + more, stream.buffer)?;
                let mut longer = Vec::with_capacity(data.len() + more);
                longer.extend_from_slice(&data);
                super::file_system::read_range_cached_into(&stream.path, data.len() as u64, more, &mut longer)?;
                data = Arc::new(longer);
                hold(&mut state.memory, data.len(), stream.buffer)?;
            }
            state.line = count_lines(&data, 0, begin);
            let mut machine = machine;
            machine.position = begin;
            state.scanner = Some(ValueScanner::new(machine));
            state.data = Some(data);
        }
        let mut data = state.data.take().expect("just set");
        let current = state.current.take();
        let mut stream = state.stream.take();
        if let Some(stream) = &mut stream {
            refill(
                stream,
                &mut data,
                state.scanner.as_mut().expect("a scanner"),
                false,
                &mut state.memory,
            )?;
        }
        let margin = stream
            .as_ref()
            .filter(|stream| !stream.at_end(&data))
            .map(|stream| stream.margin);
        let result = match read_rows(&data, scan, current.as_ref().unwrap_or(file), state, margin) {
            Ok(result) => result,
            Err(error) if stream.is_some() => return Err(first_error(scan, error)),
            Err(error) => return Err(error),
        };
        match result {
            Some(chunk) => {
                state.data = Some(data);
                state.current = current;
                state.stream = stream;
                count_bytes(state, buffer_size(&scan.options), false);
                return Ok(Some(chunk));
            }
            // the rest of the file, past the buffer
            None if stream.as_ref().is_some_and(|stream| !stream.at_end(&data)) => {
                let mut stream = stream.expect("just checked");
                refill(
                    &mut stream,
                    &mut data,
                    state.scanner.as_mut().expect("a scanner"),
                    true,
                    &mut state.memory,
                )?;
                state.data = Some(data);
                state.current = current;
                state.stream = Some(stream);
            }
            None => {
                count_bytes(state, 0, true);
                state.file += 1;
                state.stream = None;
                state.memory = None;
            }
        }
    }
}

/// `CSVReaderOptions::ToString`
fn options_text(scan: &CsvScanData, file: &CsvFile) -> String {
    let options = &scan.options;
    let origin = |user: bool| if user { "(Set By User)" } else { "(Auto-Detected)" };
    let byte = |b: Option<u8>| b.map_or("(empty)".to_string(), |b| char::from(b).to_string());
    let dialect = &file.dialect;
    let format = |f: &Option<String>| f.clone().unwrap_or_default();
    format!(
        "  file = {}\n  delimiter = {} {}\n  quote = {} {}\n  escape = {} {}\n  new_line = {} {}\n  header = {} {}\n  \
         skip_rows = {} {}\n  comment = {} {}\n  strict_mode = {} {}\n  date_format = {} {}\n  timestamp_format = {} \
         {}\n  null_padding = {}\n  sample_size = {}\n  ignore_errors = {}\n  all_varchar = {}\n{}",
        file.path,
        String::from_utf8_lossy(&dialect.delimiter),
        origin(options.delimiter.is_some()),
        byte(dialect.quote),
        origin(options.quote.is_some()),
        byte(dialect.escape),
        origin(options.escape.is_some()),
        dialect.new_line.shown(),
        origin(options.new_line.is_some()),
        file.header,
        origin(options.header.is_some()),
        file.skip,
        origin(options.skip.is_some()),
        byte(dialect.comment),
        origin(options.comment.is_some()),
        dialect.strict,
        origin(!options.strict_mode),
        format(&scan.parsing.date_format),
        origin(options.date_format.is_some()),
        format(&scan.parsing.timestamp_format),
        origin(options.timestamp_format.is_some()),
        u8::from(options.null_padding),
        options.sample_chunks().saturating_mul(2048),
        options.ignore_errors,
        u8::from(options.all_varchar),
        scan.mismatch,
    )
}

/// `CSVErrorHandler::ThrowError`: what happened, where, and what the reader was doing.
fn csv_error(
    kind: ErrorKind,
    scan: &CsvScanData,
    file: &CsvFile,
    line: usize,
    row: &str,
    message: &str,
    fixes: &str,
) -> Error {
    let original = if row.is_empty() {
        String::new()
    } else {
        format!("Original Line: {row}\n")
    };
    Error::new(
        kind,
        format!(
            "CSV Error on Line: {line}\n{original}{message}\n{fixes}\n{}\n",
            options_text(scan, file)
        ),
    )
}

/// The fixes C++ suggests for rows it can't parse.
fn strict_fix(scan: &CsvScanData) -> &'static str {
    if scan.options.strict_mode {
        "* Disable the parser's strict mode (strict_mode=false) to allow reading rows that do not comply with the CSV \
         standard.\n"
    } else {
        ""
    }
}

/// Where a row came from.
struct RowSpan {
    line: usize,
    start: usize,
    end: usize,
}

impl RowSpan {
    /// `FullLinePosition::ReconstructCurrentLine`, made valid UTF-8 with `?`.
    fn text(&self, data: &[u8]) -> String {
        make_valid(&data[self.start..self.end], '?')
    }
}

fn reject(scan: &CsvScanData, state: &mut CsvScanState, reject: Reject) {
    if scan.rejects.is_some() {
        state.rejects.push(reject);
    }
}

/// The types the scanner parses from the bytes of a value (`StringValueResult::AddValueToVector`); the others are
/// read as text and cast from it.
fn parsed_directly(ty: &LogicalType) -> bool {
    use LogicalTypeId as T;
    matches!(
        ty.id(),
        T::Boolean
            | T::TinyInt
            | T::SmallInt
            | T::Integer
            | T::BigInt
            | T::HugeInt
            | T::UTinyInt
            | T::USmallInt
            | T::UInteger
            | T::UBigInt
            | T::UHugeInt
            | T::Bignum
            | T::Double
            | T::Float
            | T::Date
            | T::Time
            | T::Timestamp
            | T::TimestampTz
            | T::Decimal
    )
}

/// The scan of one row that didn't parse: a line of its own in the rejects, or the error.
/// The row at `before` that has a value with text after its closing quote, as a scanner that is not strict reads it,
/// where it ends on its own line (a quote that is not closed takes no more of the file).
fn unquoted_row<'a>(data: &'a [u8], file: &CsvFile, before: usize) -> Option<super::csv_state_machine::Row<'a>> {
    let mut dialect = file.dialect.clone();
    dialect.strict = false;
    let line_end = data[before..]
        .iter()
        .position(|&b| b == b'\n' || b == b'\r')
        .map_or(data.len(), |at| before + at);
    let mut scanner = ValueScanner::new(Machine::new(dialect, before));
    match scanner.next(data) {
        Some(Scanned::Row(row)) if row.start == before && row.end <= line_end => Some(row),
        _ => None,
    }
}

/// Whether the scan outputs column `column` of the file's schema (`column_ids`).
fn reads_column(scan: &CsvScanData, column: usize) -> bool {
    !scan.empty_projection && scan.projection.as_ref().is_none_or(|columns| columns.contains(&column))
}

#[allow(clippy::too_many_arguments)] // each says something else of the row
fn bad_line(
    data: &[u8],
    scan: &CsvScanData,
    file: &CsvFile,
    state: &mut CsvScanState,
    before: usize,
    kind: &'static str,
    message: String,
    fixes: String,
) -> Result<()> {
    let line = state.line + 1;
    let mut end = before;
    while end < data.len() && data[end] != b'\n' && data[end] != b'\r' {
        end += 1;
    }
    if !scan.options.ignore_errors {
        let row = String::from_utf8_lossy(&data[before..end]).into_owned();
        return Err(csv_error(
            ErrorKind::InvalidInput,
            scan,
            file,
            line,
            &row,
            &message,
            &fixes,
        ));
    }
    let span = RowSpan {
        line,
        start: before,
        end,
    };
    let text = span.text(data);
    // `UNQUOTED VALUE`: at the value with the quote
    let (column, field_start) = match kind {
        "UNQUOTED VALUE" => unterminated_field(&data[before..end], &file.dialect)
            .map_or((0, before), |(column, start)| (column, before + start)),
        _ => (0, before),
    };
    let scanner = state.scanner.as_mut().expect("a scan has a scanner");
    scanner.skip_line(data);
    let position = scanner.machine.position;
    state.line += count_lines(data, before, position);
    reject(
        scan,
        state,
        Reject {
            file: state.file,
            line,
            row_position: before + 1,
            position: Some(field_start + 1),
            column: Some(column + 1),
            column_name: scan.names.get(column).cloned(),
            kind,
            text,
            message,
        },
    );
    Ok(())
}

/// The value of a line that has a quote it does not end on (`"a"b`): its column, and where it starts.
fn unterminated_field(line: &[u8], dialect: &Dialect) -> Option<(usize, usize)> {
    let quote = dialect.quote?;
    let delimiter = dialect.delimiter.as_slice();
    if delimiter.is_empty() {
        return None;
    }
    let (mut column, mut start, mut at) = (0, 0, 0);
    while at <= line.len() {
        if line.get(at) == Some(&quote) && at == start {
            // a quoted value: to its closing quote, which must be followed by a delimiter or the end
            let mut end = at + 1;
            while end < line.len() {
                if line[end] == quote {
                    if line.get(end + 1) == Some(&quote) {
                        end += 2;
                        continue;
                    }
                    break;
                }
                end += 1;
            }
            let after = end + 1;
            if end >= line.len() || (after < line.len() && !line[after..].starts_with(delimiter)) {
                return Some((column, start));
            }
            at = after;
            continue;
        }
        if at == line.len() {
            break;
        }
        if line[at..].starts_with(delimiter) {
            column += 1;
            at += delimiter.len();
            start = at;
            continue;
        }
        at += 1;
    }
    None
}

/// The rows of a chunk being read: their values one row after the other, and where each row ends.
struct FlatRows<'r, 'a> {
    fields: &'r [Field<'a>],
    ends: &'r [usize],
}

impl<'r, 'a> FlatRows<'r, 'a> {
    fn len(&self) -> usize {
        self.ends.len()
    }

    fn row(&self, row: usize) -> &'r [Field<'a>] {
        let from = if row == 0 { 0 } else { self.ends[row - 1] };
        &self.fields[from..self.ends[row]]
    }
}

/// `fields` with no values and the memory it has, for values of other data. A chunk of a file of many columns has
/// more than a megabyte of them, which the threads of a scan would otherwise allocate and free for every chunk, each
/// waiting for the others to. (Collecting a vector's own iterator to values of the same layout keeps its memory.)
fn emptied<'b>(mut fields: Vec<Field<'_>>) -> Vec<Field<'b>> {
    fields.clear();
    fields
        .into_iter()
        .map(|_| -> Field<'b> { unreachable!("no values are left") })
        .collect()
}

/// The next rows of `data`, typed; `None` past its last. With a `margin`, a row starts only with that many bytes of
/// `data` after it, as `data` is a buffer of a file that goes on.
fn read_rows(
    data: &[u8],
    scan: &CsvScanData,
    file: &CsvFile,
    state: &mut CsvScanState,
    margin: Option<usize>,
) -> Result<Option<DataChunk>> {
    let ignore = scan.options.ignore_errors;
    let padding = scan.options.null_padding;
    let strict = file.dialect.strict;
    let empty_is_null = scan.options.null_strs.iter().any(String::is_empty);
    // the values of the rows, one row after the other
    let mut fields: Vec<Field<'_>> = emptied(std::mem::take(&mut state.fields));
    loop {
        fields.clear();
        fields.reserve(CHUNK_ROWS * file.columns.max(1));
        // where each row ends
        let mut ends: Vec<usize> = Vec::with_capacity(CHUNK_ROWS);
        let mut spans = Vec::with_capacity(CHUNK_ROWS);
        let mut doomed = Vec::with_capacity(CHUNK_ROWS);
        // the errors of these rows go in by line, those of a line together, as the scanner meets them
        let rejects_start = state.rejects.len();
        while ends.len() < CHUNK_ROWS {
            // the values of a row start where those of the row before end; a row that was not kept leaves none
            let base = ends.last().copied().unwrap_or(0);
            fields.truncate(base);
            let scanner = state.scanner.as_mut().expect("a scan has a scanner");
            let before = scanner.machine.position;
            let lines_before = scanner.machine.lines;
            if margin.is_some_and(|margin| data.len() - before < margin) {
                break;
            }
            // `prior`: the line of a row whose unquoted value was already reported, rescanned to check the rest
            let ((row_start, row_end), prior) = match scanner.next_into(data, &mut fields) {
                None => break,
                Some(ScannedInto::Row { start, end }) => ((start, end), None),
                Some(ScannedInto::EmptyLine) => {
                    state.line += scanner.machine.lines - lines_before;
                    if file.columns == 1 && empty_is_null {
                        let field = Field {
                            text: std::borrow::Cow::Borrowed(&[]),
                            quoted: false,
                            escaped: false,
                            offset: before,
                            end: before,
                        };
                        spans.push(RowSpan {
                            line: state.line,
                            start: before,
                            end: before,
                        });
                        fields.push(field);
                        ends.push(fields.len());
                        doomed.push(false);
                    }
                    continue;
                }
                Some(ScannedInto::Unterminated) => {
                    let fixes = format!(
                        "Possible fixes:\n{}* Enable ignore errors (ignore_errors=true) to skip this row\n* Set quote \
                         to empty or to a different value (e.g., quote='')\n",
                        strict_fix(scan)
                    );
                    let line = state.line + 1;
                    bad_line(
                        data,
                        scan,
                        file,
                        state,
                        before,
                        "UNQUOTED VALUE",
                        "Value with unterminated quote found.".to_string(),
                        fixes,
                    )?;
                    // `StringValueScanner`: the scanner goes on past the quote to the end of the line, whose other
                    // values are checked too, so their errors are reported with it; the row does not stay
                    match unquoted_row(data, file, before) {
                        Some(row) => {
                            let at = (row.start, row.end);
                            fields.extend(row.fields);
                            (at, Some(line))
                        }
                        None => continue,
                    }
                }
                Some(ScannedInto::Invalid) => {
                    let fixes = if scan.options.strict_mode {
                        format!("Possible fixes:\n{}", strict_fix(scan))
                    } else {
                        String::new()
                    };
                    bad_line(
                        data,
                        scan,
                        file,
                        state,
                        before,
                        "INVALID STATE",
                        "The CSV Parser state machine reached an invalid state.\nThis can happen when is not possible \
                         to parse your CSV File with the given options, or the CSV File is not RFC 4180 compliant "
                            .to_string(),
                        fixes,
                    )?;
                    continue;
                }
            };
            let (position, span) = match prior {
                // (`bad_line` took the scanner past it and counted its lines)
                Some(line) => (
                    row_end,
                    RowSpan {
                        line,
                        start: row_start,
                        end: row_end,
                    },
                ),
                None => {
                    let machine = &state.scanner.as_ref().expect("a scan has a scanner").machine;
                    let position = machine.position;
                    let span = RowSpan {
                        line: state.line + count_lines(data, before, row_start.max(before)) + 1,
                        start: row_start,
                        end: row_end,
                    };
                    state.line += machine.lines - lines_before;
                    (position, span)
                }
            };
            // (the comment lines skipped before the row are not part of its line)
            let first_value = fields[base..]
                .first()
                .map_or(span.start, |f| f.offset)
                .clamp(span.start, data.len());
            let line_start = data[span.start..first_value]
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(span.start, |at| span.start + at + 1);
            let line_size = position.saturating_sub(line_start);
            let mut doomed_row = prior.is_some();
            if line_size > scan.options.maximum_line_size() {
                // `CSVError::LineSizeError` of the scanner: the size of the line without its new line
                let text = span.text(data);
                if !ignore {
                    return Err(line_size_error(&scan.options, text.len()));
                }
                let message = format!(
                    "Maximum line size of {} bytes exceeded. Actual Size:{} bytes.",
                    scan.options.maximum_line_size(),
                    text.len()
                );
                reject(
                    scan,
                    state,
                    Reject {
                        file: state.file,
                        line: span.line,
                        row_position: span.start + 1,
                        position: Some(span.start + 1),
                        column: None,
                        column_name: None,
                        kind: "LINE SIZE OVER MAXIMUM",
                        text,
                        message,
                    },
                );
                // what the line has is still checked: its other errors are reported too
                doomed_row = true;
            }
            // (most lines are ASCII, which needs no decoding to know it is UTF-8; what removing escapes leaves of
            // an ASCII line is ASCII too)
            let ascii = data[span.start.min(position)..position.min(data.len())].is_ascii();
            let invalid: Vec<usize> = if ascii {
                Vec::new()
            } else {
                (0..fields[base..].len())
                    .filter(|&f| {
                        let text = &fields[base..][f].text;
                        !text.is_ascii() && std::str::from_utf8(text).is_err()
                    })
                    .collect()
            };
            if !invalid.is_empty() {
                // (`CSVError::InvalidUTF8`: the encoding as the options give it)
                let message = format!(
                    "Invalid unicode (byte sequence mismatch) detected. This file is not {} encoded.",
                    scan.options.encoding.as_deref().unwrap_or("utf-8")
                );
                let message = message.as_str();
                if !ignore {
                    return Err(csv_error(
                        ErrorKind::InvalidInput,
                        scan,
                        file,
                        span.line,
                        &span.text(data),
                        message,
                        "Possible Solution: Set the correct encoding, if available, to read this CSV File (e.g., \
                         encoding='UTF-16')\nPossible Solution: Enable ignore errors (ignore_errors=true) to skip \
                         this row\n",
                    ));
                }
                // a report per value of a column read as text (`ParseTypeInfo`: VARCHAR, and what is cast from it, such
                // as the nested types); one of a type the scanner parses fails that parse, which is reported then
                let text = span.text(data);
                for field in invalid {
                    let column = file.mapping.iter().position(|m| *m == Some(field));
                    let varchar = column.is_none_or(|c| scan.types.get(c).is_none_or(|ty| !parsed_directly(ty)));
                    if varchar {
                        // (reported once: what is left of the value reads as NULL, and is not cast again)
                        if let Some(null) = scan.options.null_strs.first().filter(|n| !n.starts_with('\\')) {
                            fields[base..][field].text = std::borrow::Cow::Owned(null.as_bytes().to_vec());
                            fields[base..][field].quoted = false;
                            fields[base..][field].escaped = false;
                        }
                        reject(
                            scan,
                            state,
                            Reject {
                                file: state.file,
                                line: span.line,
                                row_position: span.start + 1,
                                position: Some(fields[base..][field].offset + 1),
                                column: Some(field + 1),
                                column_name: column.and_then(|c| scan.names.get(c)).cloned(),
                                kind: "INVALID ENCODING",
                                text: text.clone(),
                                message: message.to_string(),
                            },
                        );
                    }
                    if std::str::from_utf8(&fields[base..][field].text).is_err() {
                        let valid = make_valid(&fields[base..][field].text, '?');
                        fields[base..][field].text = std::borrow::Cow::Owned(valid.into_bytes());
                    }
                }
                doomed_row = true;
            }
            // a NULL as the first value too many is no value (`HandleTooManyColumnsError`)
            let trailing = fields[base..].len() == file.columns + 1
                && fields[base..]
                    .last()
                    .is_some_and(|f| is_null(f, &scan.options, &file.dialect));
            if trailing || (!strict && fields[base..].len() > file.columns) {
                fields.truncate(base + file.columns);
            }
            let found = fields[base..].len();
            if found != file.columns && !(padding && found < file.columns) {
                let message = format!("Expected Number of Columns: {} Found: {found}", file.columns);
                if !ignore {
                    let padding_fix = if padding {
                        ""
                    } else {
                        "* Enable null padding (null_padding=true) to replace missing values with NULL\n"
                    };
                    let fixes = format!(
                        "Possible fixes:\n{}{padding_fix}* Enable ignore errors (ignore_errors=true) to skip this \
                         row\n",
                        strict_fix(scan)
                    );
                    return Err(csv_error(
                        ErrorKind::InvalidInput,
                        scan,
                        file,
                        span.line,
                        &span.text(data),
                        &message,
                        &fixes,
                    ));
                }
                // a report per column, and what the row has is still checked below
                let text = span.text(data);
                #[allow(clippy::needless_range_loop)] // the row is indexed only past the columns
                for column in found.min(file.columns)..found.max(file.columns) {
                    let missing = found < file.columns;
                    let (kind, column_name, position) = if missing {
                        ("MISSING COLUMNS", scan.names.get(column).cloned(), span.end)
                    } else {
                        (
                            "TOO MANY COLUMNS",
                            None,
                            fields[base..][column].offset.saturating_sub(1),
                        )
                    };
                    let shown = if missing { column } else { column + 1 };
                    reject(
                        scan,
                        state,
                        Reject {
                            file: state.file,
                            line: span.line,
                            row_position: span.start + 1,
                            position: Some(position + 1),
                            column: Some(shown),
                            column_name,
                            kind,
                            text: text.clone(),
                            message: format!("Expected Number of Columns: {} Found: {shown}", file.columns),
                        },
                    );
                }
                ends.push(fields.len());
                spans.push(span);
                doomed.push(true);
                continue;
            }
            ends.push(fields.len());
            spans.push(span);
            doomed.push(doomed_row);
        }
        if ends.is_empty() {
            return Ok(None);
        }
        loop {
            match typed_chunk(
                data,
                &FlatRows {
                    fields: &fields,
                    ends: &ends,
                },
                scan,
                file,
                &spans,
                &doomed,
                state,
            )? {
                Typed::Chunk(chunk) => {
                    state.rejects[rejects_start..].sort_by_key(|reject| (reject.file, reject.line));
                    state.fields = emptied(fields);
                    return Ok(Some(chunk));
                }
                Typed::Reject(bad) => {
                    for &row in bad.iter().rev() {
                        // the values of the row go, and the rows after it end that many values sooner
                        let from = if row == 0 { 0 } else { ends[row - 1] };
                        let gone = ends[row] - from;
                        fields.drain(from..ends[row]);
                        ends.remove(row);
                        for end in &mut ends[row..] {
                            *end -= gone;
                        }
                        spans.remove(row);
                        doomed.remove(row);
                    }
                    if ends.is_empty() {
                        state.rejects[rejects_start..].sort_by_key(|reject| (reject.file, reject.line));
                        break;
                    }
                }
            }
        }
    }
}

/// What a value's text is once a file's way of writing numbers and dates is taken out. A DATE or
/// TIMESTAMP with a format of its own is the time the format parses.
fn convert_column(strings: &Vector, count: usize, ty: &LogicalType, parsing: &Parsing) -> Result<Option<Vector>> {
    let format = match ty.id() {
        LogicalTypeId::Date => parsing.date_format.as_deref(),
        LogicalTypeId::Timestamp | LogicalTypeId::TimestampTz => parsing.timestamp_format.as_deref(),
        _ => None,
    };
    if let Some(format) = format {
        // `CSVCast::TryCastDateOperator` / `TryCastTimestampOperator`: the time the format parses, as UTC
        let mut result = Vector::new(ty.clone(), count);
        for row in 0..count {
            let Some(bytes) = strings.str_at(row) else {
                result.set_null(row, true);
                continue;
            };
            let text = std::str::from_utf8(bytes).map_err(|e| Error::new(ErrorKind::Conversion, e.to_string()))?;
            let micros = strptime_micros(text, format).map_err(|e| Error::new(ErrorKind::Conversion, e))?;
            if ty.id() == LogicalTypeId::Date {
                result.data_mut::<i32>()[row] = Timestamp(micros).date().0;
            } else {
                result.data_mut::<i64>()[row] = micros;
            }
        }
        return Ok(Some(result));
    }
    let numeric = ty.id() == LogicalTypeId::Bignum
        || (ty.is_numeric() && (parsing.thousands.is_some() || parsing.decimal_separator != b'.'));
    if !numeric {
        return Ok(None);
    }
    let mut result = Vector::new(ty.clone(), count);
    for row in 0..count {
        let value = strings.get_value(row);
        if value.is_null() {
            result.set_value(row, &Value::null(ty.clone()))?;
            continue;
        }
        let text = value.try_to_string()?;
        let converted = {
            let Some(clean) = numeric_text(&text, ty, parsing) else {
                return Err(Error::new(ErrorKind::Conversion, "not a number"));
            };
            let mut single = Vector::new(LogicalType::VARCHAR, 1);
            single.set_value(0, &Value::varchar(clean))?;
            let mut typed = Vector::new(ty.clone(), 1);
            cast_vector(&single, &mut typed, 1, CastMode::Strict)?;
            typed.get_value(0)
        };
        result.set_value(row, &converted)?;
    }
    Ok(Some(result))
}

/// Whether [`convert_column`] leaves a value of `ty` as the cast from its text makes it.
fn plain(ty: &LogicalType, parsing: &Parsing) -> bool {
    match ty.id() {
        LogicalTypeId::Date => parsing.date_format.is_none(),
        LogicalTypeId::Timestamp | LogicalTypeId::TimestampTz => parsing.timestamp_format.is_none(),
        LogicalTypeId::Bignum => false,
        _ => !ty.is_numeric() || (parsing.thousands.is_none() && parsing.decimal_separator == b'.'),
    }
}

/// Whether a row's value is one a column of `ty` can hold.
fn value_fits(strings: &Vector, row: usize, ty: &LogicalType, parsing: &Parsing) -> bool {
    let value = strings.get_value(row);
    if value.is_null() {
        return true;
    }
    if parsing.date_format.is_some() || parsing.timestamp_format.is_some() || ty.is_numeric() {
        let special = matches!(ty.id(), LogicalTypeId::Date | LogicalTypeId::Timestamp);
        if (special && (parsing.date_format.is_some() || parsing.timestamp_format.is_some()))
            || parsing.thousands.is_some()
            || parsing.decimal_separator != b'.'
        {
            return value.try_to_string().is_ok_and(|text| {
                if special {
                    return can_cast(&text, ty, parsing);
                }
                let Some(clean) = numeric_text(&text, ty, parsing) else {
                    return false;
                };
                let mut single = Vector::new(LogicalType::VARCHAR, 1);
                single.set_value(0, &Value::varchar(clean)).is_ok()
                    && cast_vector(&single, &mut Vector::new(ty.clone(), 1), 1, CastMode::Strict).is_ok()
            });
        }
    }
    converts(strings, row, ty)
}

/// Whether the value of a row can be cast to `ty`.
fn converts(strings: &Vector, row: usize, ty: &LogicalType) -> bool {
    let mut single = Vector::new(LogicalType::VARCHAR, 1);
    if single.set_value(0, &strings.get_value(row)).is_err() {
        return false;
    }
    cast_vector(&single, &mut Vector::new(ty.clone(), 1), 1, CastMode::Strict).is_ok()
}

enum Typed {
    Chunk(DataChunk),
    /// the rows to drop, ascending
    Reject(Vec<usize>),
}

fn typed_chunk(
    data: &[u8],
    rows: &FlatRows<'_, '_>,
    scan: &CsvScanData,
    file: &CsvFile,
    spans: &[RowSpan],
    doomed: &[bool],
    state: &mut CsvScanState,
) -> Result<Typed> {
    let count = rows.len();
    let mut result = Vec::with_capacity(scan.types.len() + 1);
    let mut bad: std::collections::BTreeSet<usize> = (0..count).filter(|&row| doomed[row]).collect();
    for (index, (ty, column)) in scan.types.iter().zip(&file.mapping).enumerate() {
        // a column nothing reads is not converted (`column_ids` of the scan)
        if scan.empty_projection
            || scan
                .projection
                .as_ref()
                .is_some_and(|columns| !columns.contains(&index))
        {
            result.push(Vector::constant_null(ty.clone()));
            continue;
        }
        let not_null = scan.force_not_null.get(index).copied().unwrap_or(false);
        // a type parsed as a cast from VARCHAR parses the values where they are; where one doesn't parse, the
        // cast from the strings below says which
        if !not_null && plain(ty, &scan.parsing) {
            let text = |row: usize| {
                column
                    .and_then(|c| rows.row(row).get(c))
                    .filter(|field| !is_null(field, &scan.options, &file.dialect))
                    .map(|field| &*field.text)
            };
            if let Some(typed) = parse_strings(ty, count, text) {
                result.push(typed);
                continue;
            }
        }
        let fields: Vec<_> = (0..count)
            .map(|row| column.and_then(|c| rows.row(row).get(c)))
            .collect();
        let mut strings = varchar_vector(&fields, &scan.options, &file.dialect);
        if not_null {
            for row in 0..count {
                if column.is_some() && strings.get_value(row).is_null() {
                    strings.set_value(row, &Value::varchar(""))?;
                }
            }
        }
        if *ty == LogicalType::VARCHAR {
            result.push(strings);
            continue;
        }
        let mut typed = Vector::new(ty.clone(), count);
        // a failed cast says nothing of which rows failed, so only then each is tried alone
        let converted = match convert_column(&strings, count, ty, &scan.parsing) {
            Ok(Some(column)) => {
                typed = column;
                true
            }
            Ok(None) => cast_vector(&strings, &mut typed, count, CastMode::Strict).is_ok(),
            Err(_) => false,
        };
        let failed: Vec<usize> = if converted {
            Vec::new()
        } else {
            (0..count)
                .filter(|&row| !value_fits(&strings, row, ty, &scan.parsing))
                .collect()
        };
        for row in failed {
            let message = format!(
                "Error when converting column \"{}\". Could not convert string \"{}\" to '{ty}'",
                scan.names[index],
                strings.get_value(row).try_to_string()?
            );
            if !scan.options.ignore_errors {
                let name = &scan.names[index];
                let mut fixes = format!(
                    "Column {name} is being converted as type {}\n",
                    ty.to_string().split('(').next().unwrap_or_default()
                );
                if scan.manual_types.get(index).copied().unwrap_or(false) {
                    fixes += "This type was either manually set or derived from an existing table. Select a \
                              different type to correctly parse this column.\n";
                } else {
                    fixes += &format!(
                        "This type was auto-detected from the CSV file.\nPossible solutions:\n* Override the type \
                         for this column manually by setting the type explicitly, e.g., types={{'{name}': \
                         'VARCHAR'}}\n* Set the sample size to a larger value to enable the auto-detection to scan \
                         more values, e.g., sample_size=-1\n* Use a COPY statement to automatically derive types \
                         from an existing table.\n"
                    );
                }
                fixes += "* Check whether the null string value is set correctly (e.g., nullstr = 'N/A')\n";
                return Err(csv_error(
                    ErrorKind::Conversion,
                    scan,
                    file,
                    spans[row].line,
                    &spans[row].text(data),
                    &message,
                    &fixes,
                ));
            }
            bad.insert(row);
            reject(
                scan,
                state,
                Reject {
                    file: state.file,
                    line: spans[row].line,
                    row_position: spans[row].start + 1,
                    // (a value read as text and cast after has no position of its own)
                    position: fields[row]
                        .filter(|_| parsed_directly(ty))
                        .map(|field| field.offset + 1),
                    column: Some(index + 1),
                    column_name: Some(scan.names[index].clone()),
                    kind: "CAST",
                    text: spans[row].text(data),
                    // the rows the scan goes on after name the type by its id (`LogicalTypeIdToString`)
                    message: format!(
                        "Error when converting column \"{}\". Could not convert string \"{}\" to '{}'",
                        scan.names[index],
                        strings.get_value(row).try_to_string()?,
                        ty.to_string().split('(').next().unwrap_or_default()
                    ),
                },
            );
        }
        result.push(typed);
    }
    if !bad.is_empty() {
        return Ok(Typed::Reject(bad.into_iter().collect()));
    }
    if scan.filename {
        let mut names = Vector::new(LogicalType::VARCHAR, count);
        let name = Value::varchar(file.path.as_str());
        for i in 0..count {
            names.set_value(i, &name)?;
        }
        result.push(names);
    }
    if !scan.hive.is_empty() {
        for (key, ty) in &scan.hive {
            let value = hive_value(&file.path, key, ty)?;
            let mut typed = Vector::new(ty.clone(), count);
            for i in 0..count {
                typed.set_value(i, &value)?;
            }
            result.push(typed);
        }
    }
    Ok(Typed::Chunk(DataChunk::from_columns(result, count)))
}

/// Appends rows of text to a table, cast to its columns.
fn append_text(table: &TableCatalogEntry, rows: &[Vec<Option<String>>]) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut columns = Vec::new();
    for (column, ty) in table.types().iter().enumerate() {
        let mut strings = Vector::new(LogicalType::VARCHAR, rows.len());
        for (i, row) in rows.iter().enumerate() {
            let value = row[column].as_ref().map_or_else(
                || Value::null(LogicalType::VARCHAR),
                |text| Value::varchar(text.as_str()),
            );
            strings.set_value(i, &value)?;
        }
        let mut typed = Vector::new(ty.clone(), rows.len());
        cast_vector(&strings, &mut typed, rows.len(), CastMode::Strict)?;
        columns.push(typed);
    }
    table
        .append_storage()?
        .append(&DataChunk::from_columns(columns, rows.len()));
    table.write_ahead_when_full()
}

/// The start of `text`, at most `limit` bytes that stay valid UTF-8.
/// `rejects_line_size_limit`: the first `limit` bytes, the bytes of a character it cuts made `.`
/// (`Utf8Proc::MakeValid` with `'.'`).
fn cut(text: &str, limit: usize) -> String {
    if limit == 0 || text.len() <= limit {
        return text.to_string();
    }
    let end = (0..=limit).rev().find(|&i| text.is_char_boundary(i)).unwrap_or(0);
    let mut result = text[..end].to_string();
    result.extend(std::iter::repeat_n('.', limit - end));
    result
}

/// `Utf8Proc::MakeValid`: the bytes of each invalid sequence replaced with `flag`.
pub(crate) fn make_valid(bytes: &[u8], flag: char) -> String {
    let mut result = String::with_capacity(bytes.len());
    let mut rest = bytes;
    loop {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                result.push_str(valid);
                return result;
            }
            Err(error) => {
                let (valid, after) = rest.split_at(error.valid_up_to());
                result.push_str(std::str::from_utf8(valid).expect("checked"));
                let invalid = error.error_len().unwrap_or(after.len());
                result.extend(std::iter::repeat_n(flag, invalid));
                rest = &after[invalid..];
            }
        }
    }
}

/// `Utf8Proc::RemoveInvalid`: the bytes of each invalid sequence left out.
pub(crate) fn remove_invalid(bytes: &[u8]) -> String {
    let mut result = String::with_capacity(bytes.len());
    let mut rest = bytes;
    loop {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                result.push_str(valid);
                return result;
            }
            Err(error) => {
                let (valid, after) = rest.split_at(error.valid_up_to());
                result.push_str(std::str::from_utf8(valid).expect("checked"));
                rest = &after[error.error_len().unwrap_or(after.len())..];
            }
        }
    }
}

/// `CSVGlobalState::FillRejectsTable`.
fn flush_rejects(scan: &CsvScanData, state: &mut CsvScanState) -> Result<()> {
    let Some(rejects) = &scan.rejects else {
        return Ok(());
    };
    if state.flushed {
        return Ok(());
    }
    state.flushed = true;
    let mut found = std::mem::take(&mut state.rejects);
    if rejects.limit != 0 {
        found.truncate(rejects.limit);
    }
    let text = |n: usize| Some(n.to_string());
    let errors: Vec<Vec<Option<String>>> = found
        .iter()
        .map(|r| {
            vec![
                Some(rejects.scan_id.to_string()),
                text(r.file + rejects.file_offset),
                text(r.line),
                text(r.row_position),
                r.position.map(|p| p.to_string()),
                r.column.map(|c| c.to_string()),
                r.column_name.clone(),
                Some(r.kind.to_string()),
                Some(cut(&r.text, rejects.line_size_limit)),
                Some(r.message.clone()),
            ]
        })
        .collect();
    let shown = |byte: Option<u8>| Some(byte.map_or("(empty)".to_string(), |b| char::from(b).to_string()));
    let mut scans = Vec::new();
    for (index, file) in scan.files.known_files().iter().enumerate() {
        if !found.iter().any(|r| r.file == index) {
            continue;
        }
        let columns: Vec<String> = scan
            .names
            .iter()
            .zip(&scan.types)
            .map(|(name, ty)| {
                format!(
                    "'{}': '{}'",
                    name.replace('\'', "''"),
                    ty.to_string().replace('\'', "''")
                )
            })
            .collect();
        let new_line = new_line_identifier(&file.dialect);
        scans.push(vec![
            Some(rejects.scan_id.to_string()),
            text(index + rejects.file_offset),
            Some(file.path.clone()),
            Some(String::from_utf8_lossy(&file.dialect.delimiter).into_owned()),
            shown(file.dialect.quote),
            shown(file.dialect.escape),
            Some(new_line.to_string()),
            text(file.skip),
            Some(file.header.to_string()),
            Some(format!("{{{}}}", columns.join(","))),
            None,
            None,
            rejects.user_arguments.clone(),
        ]);
    }
    append_text(&rejects.errors, &errors)?;
    append_text(&rejects.scans, &scans)
}

/// What `COPY ... TO` was told (`CSVWriterOptions`).
#[derive(Debug, Clone)]
pub struct CsvWriteOptions {
    pub delimiter: Vec<u8>,
    pub quote: Option<u8>,
    pub escape: Option<u8>,
    pub comment: Option<u8>,
    pub header: bool,
    pub date_format: Option<String>,
    pub timestamp_format: Option<String>,
    /// rows go out as JSON objects of these columns, a `new_line` between them
    pub json_names: Option<Vec<String>>,
    pub null_str: String,
    pub new_line: String,
    pub prefix: String,
    pub suffix: String,
    /// the columns that are always quoted, by position
    pub force_quote: Vec<bool>,
    /// `PARTITION_BY`: a directory of files, one per partition
    pub partitioning: Option<super::parquet::Partitioning>,
    /// `FILE_SIZE_BYTES` and `PER_THREAD_OUTPUT`: a directory of files
    pub rotation: Option<super::parquet::Rotation>,
    pub output: super::parquet::CopyOutputOptions,
    /// `FORMAT BLOB`: the bytes of the values, nothing else
    pub raw_blob: bool,
    /// `FORMAT GEOJSON`: each row is a Feature of the written columns, laid out by this
    pub geojson: Option<crate::function::geojson_copy::FeatureLayout>,
}

impl Default for CsvWriteOptions {
    fn default() -> Self {
        Self {
            delimiter: b",".to_vec(),
            quote: Some(b'"'),
            escape: Some(b'"'),
            comment: Some(b'#'),
            date_format: None,
            timestamp_format: None,
            json_names: None,
            header: true,
            null_str: String::new(),
            new_line: "\n".to_string(),
            prefix: String::new(),
            suffix: String::new(),
            force_quote: Vec::new(),
            raw_blob: false,
            geojson: None,
            partitioning: None,
            rotation: None,
            output: super::parquet::CopyOutputOptions::default(),
        }
    }
}

impl CsvWriteOptions {
    /// `CSVWriter::RequiresQuotes`.
    fn requires_quotes(&self, text: &[u8]) -> bool {
        text == self.null_str.as_bytes()
            || text.iter().any(|&c| {
                c == b'\n'
                    || c == b'\r'
                    || Some(&c) == self.delimiter.first()
                    || Some(c) == self.quote
                    || Some(c) == self.comment
            })
    }

    /// `CSVWriter::WriteQuotedString`.
    pub fn write_value(&self, out: &mut Vec<u8>, text: &[u8], force: bool) {
        let Some(quote) = self.quote.filter(|_| force || self.requires_quotes(text)) else {
            out.extend_from_slice(text);
            return;
        };
        let escape = self.escape.unwrap_or(quote);
        out.push(quote);
        for &c in text {
            if c == quote || (c == escape && escape != quote) {
                out.push(escape);
            }
            out.push(c);
        }
        out.push(quote);
    }

    pub fn write_header(&self, out: &mut Vec<u8>, names: &[String]) {
        let columns: Vec<usize> = (0..names.len()).collect();
        self.write_header_of(out, names, &columns);
    }

    /// The header of a file that holds `columns` of the rows.
    pub fn write_header_of(&self, out: &mut Vec<u8>, names: &[String], columns: &[usize]) {
        if !self.prefix.is_empty() {
            out.extend_from_slice(self.prefix.as_bytes());
        }
        if !self.header {
            return;
        }
        for (i, &column) in columns.iter().enumerate() {
            if i > 0 {
                out.extend_from_slice(&self.delimiter);
            }
            let force = self.force_quote.get(column).copied().unwrap_or(false);
            self.write_value(out, names[column].as_bytes(), force);
        }
        out.extend_from_slice(self.new_line.as_bytes());
    }

    /// A value as text: with the format of its type, if there is one.
    pub(super) fn formatted(&self, value: &Value) -> Result<String> {
        match self.formatted_temporal(value)? {
            Some(text) => Ok(text),
            None => value.try_to_string(),
        }
    }

    /// A date or timestamp in the format the COPY gave for its type, if it gave one.
    fn formatted_temporal(&self, value: &Value) -> Result<Option<String>> {
        const MICROS_PER_DAY: i64 = 86_400_000_000;
        match (value.logical_type().id(), value.data()) {
            (LogicalTypeId::Date, ValueData::Int32(days)) if self.date_format.is_some() => {
                strftime_text(self.date_format.as_deref().unwrap_or_default(), *days, 0, false).map(Some)
            }
            // ICU's `ICUStrftime`: a TIMESTAMPTZ in the session's zone, with its offset and name
            (LogicalTypeId::TimestampTz, ValueData::Int64(micros))
                if self.timestamp_format.is_some()
                    && *micros != i64::MAX
                    && *micros != -i64::MAX
                    && let Some(zone) = crate::function::icu::current() =>
            {
                let offset = zone.offset_at(*micros);
                let local = micros.saturating_add(i64::from(offset) * 1_000_000);
                crate::function::dates::strftime_in_zone(
                    self.timestamp_format.as_deref().unwrap_or_default(),
                    local.div_euclid(MICROS_PER_DAY) as i32,
                    local.rem_euclid(MICROS_PER_DAY),
                    0,
                    Some((offset, &zone.name)),
                )
                .map(Some)
            }
            (LogicalTypeId::Timestamp | LogicalTypeId::TimestampTz, ValueData::Int64(micros))
                if self.timestamp_format.is_some() =>
            {
                strftime_text(
                    self.timestamp_format.as_deref().unwrap_or_default(),
                    micros.div_euclid(MICROS_PER_DAY) as i32,
                    micros.rem_euclid(MICROS_PER_DAY),
                    value.logical_type().id() == LogicalTypeId::TimestampTz,
                )
                .map(Some)
            }
            // `TIMESTAMPTZ_NS`: in the session's zone, as a TIMESTAMPTZ, with the nanoseconds past the microsecond
            (LogicalTypeId::TimestampTzNs, ValueData::Int64(nanos))
                if self.timestamp_format.is_some() && *nanos != i64::MAX && *nanos != -i64::MAX =>
            {
                const NANOS_PER_DAY: i64 = MICROS_PER_DAY * 1000;
                let zone = crate::function::icu::current();
                let offset = zone.as_ref().map_or(0, |zone| zone.offset_at(nanos.div_euclid(1000)));
                let local = nanos.saturating_add(i64::from(offset) * 1_000_000_000);
                let time = local.rem_euclid(NANOS_PER_DAY);
                crate::function::dates::strftime_in_zone(
                    self.timestamp_format.as_deref().unwrap_or_default(),
                    local.div_euclid(NANOS_PER_DAY) as i32,
                    time / 1000,
                    time % 1000,
                    Some((offset, zone.as_ref().map_or("UTC", |zone| zone.name.as_str()))),
                )
                .map(Some)
            }
            // `TIMESTAMP_NS`: the nanoseconds past the microsecond go to `%n`
            (LogicalTypeId::TimestampNs, ValueData::Int64(nanos)) if self.timestamp_format.is_some() => {
                const NANOS_PER_DAY: i64 = MICROS_PER_DAY * 1000;
                let time = nanos.rem_euclid(NANOS_PER_DAY);
                strftime_text_nanos(
                    self.timestamp_format.as_deref().unwrap_or_default(),
                    nanos.div_euclid(NANOS_PER_DAY) as i32,
                    time / 1000,
                    time % 1000,
                    false,
                )
                .map(Some)
            }
            _ => Ok(None),
        }
    }

    /// The JSON of a value, with the dates and timestamps in it, also inside structs and lists, in the formats of
    /// the COPY (`JSONCopyToJSONFunctionData`).
    pub(super) fn formatted_json(&self, value: &Value) -> Result<Json> {
        if let Some(text) = self.formatted_temporal(value)? {
            return Ok(Json::Str(text));
        }
        if self.date_format.is_none() && self.timestamp_format.is_none() {
            return value_to_json(value);
        }
        let ty = value.logical_type();
        Ok(match (ty.id(), value.data()) {
            (LogicalTypeId::Struct, ValueData::Struct(fields)) => Json::Object(
                ty.struct_children()
                    .iter()
                    .zip(fields)
                    .map(|((name, _), field)| Ok((name.clone(), self.formatted_json(field)?)))
                    .collect::<Result<_>>()?,
            ),
            (LogicalTypeId::List | LogicalTypeId::Array, ValueData::List(items)) => Json::Array(
                items
                    .iter()
                    .map(|item| self.formatted_json(item))
                    .collect::<Result<_>>()?,
            ),
            // a MAP's keys are text, formatted as its values are
            (LogicalTypeId::Map, ValueData::List(entries)) => {
                let mut items = Vec::with_capacity(entries.len());
                for entry in entries {
                    let ValueData::Struct(parts) = entry.data() else {
                        return value_to_json(value);
                    };
                    let key = match self.formatted_temporal(&parts[0])? {
                        Some(text) => text,
                        None => parts[0].try_to_string()?,
                    };
                    items.push((key, self.formatted_json(&parts[1])?));
                }
                Json::Object(items)
            }
            _ => value_to_json(value)?,
        })
    }

    /// What goes in front of each row but the first of a file: JSON has something between its objects only.
    pub(super) fn separator(&self) -> &[u8] {
        if self.json_names.is_some() {
            self.new_line.as_bytes()
        } else {
            b""
        }
    }

    /// Appends `columns` of `rows` of `chunk`, each with the [`Self::separator`] in front of it.
    pub(super) fn write_rows(
        &self,
        out: &mut Vec<u8>,
        chunk: &DataChunk,
        rows: &[usize],
        columns: &[usize],
    ) -> Result<()> {
        if self.raw_blob {
            let blobs = chunk.column(columns[0]).to_unified(chunk.len());
            for &row in rows {
                if blobs.is_valid(row) {
                    out.extend_from_slice(blobs.str_at(row));
                }
            }
            return Ok(());
        }
        let Some(names) = &self.json_names else {
            return self.write_csv_rows(out, chunk, rows, columns);
        };
        if let Some(layout) = &self.geojson {
            let written: Vec<String> = columns.iter().map(|&column| names[column].clone()).collect();
            for &row in rows {
                let values: Vec<Value> = columns.iter().map(|&column| chunk.get_value(column, row)).collect();
                let feature = crate::function::geojson_copy::feature(&values, &written, layout)?;
                out.extend_from_slice(self.separator());
                out.extend_from_slice(feature.text().as_bytes());
            }
            return Ok(());
        }
        self.write_json_rows(out, chunk, rows, columns, names)
    }
}

#[cfg(test)]
mod tests {
    use super::super::csv_sniffer::sniff;
    use super::*;

    /// The starts of rows the state machine finds in `data`, every one of them.
    fn machine_row_starts(data: &[u8], dialect: &Dialect, bytes_per_thread: usize) -> Option<Vec<usize>> {
        let mut starts = Vec::new();
        let mut ends = RowEnds {
            offset: 0,
            next: 0,
            size: data.len(),
            bytes_per_thread,
            carry_on: dialect.new_line == NewLine::CarryOn,
            starts: &mut starts,
            invalid: false,
        };
        Machine::new(dialect.clone(), 0).process(data, &mut ends);
        (!ends.invalid).then_some(starts)
    }

    /// The starts of rows [`FastRowEnds`] finds in `data`, read in buffers of `buffer` bytes, and whether it went
    /// through all of it.
    fn fast_row_starts(data: &[u8], dialect: &Dialect, buffer: usize, bytes_per_thread: usize) -> (Vec<usize>, bool) {
        let mut fast = FastRowEnds::new(dialect).expect("a plain dialect");
        let (mut starts, mut next) = (Vec::new(), 0);
        for (index, part) in data.chunks(buffer).enumerate() {
            if !fast.scan(
                part,
                0,
                index * buffer,
                data.len(),
                bytes_per_thread,
                &mut next,
                &mut starts,
            ) {
                return (starts, false);
            }
        }
        (starts, true)
    }

    /// What `FastRowEnds` goes through, it cuts into rows where the state machine does, whatever the buffers; where
    /// it stops, what it found by then are the state machine's first starts.
    #[test]
    fn fast_row_starts_are_the_state_machines() {
        let alphabet = b"ab,,\"\"\"\n\n\r 1";
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut random = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let (mut whole, mut stopped) = (0, 0);
        for case in 0..200_000 {
            let length = 1 + (random() % 28) as usize;
            let data: Vec<u8> = (0..length)
                .map(|_| alphabet[(random() % alphabet.len() as u64) as usize])
                .collect();
            let dialect = Dialect {
                delimiter: b",".to_vec(),
                quote: Some(b'"'),
                escape: if case % 3 == 0 { None } else { Some(b'"') },
                comment: None,
                new_line: if case % 2 == 0 {
                    NewLine::SingleN
                } else {
                    NewLine::CarryOn
                },
                strict: case % 4 < 2,
            };
            let buffer = 1 + (random() % 9) as usize;
            // parts of a row or of more than one: short of where the next can start, only quotes are looked at
            let bytes_per_thread = 1 + (random() % 6) as usize;
            let (fast, all) = fast_row_starts(&data, &dialect, buffer, bytes_per_thread);
            let text = String::from_utf8_lossy(&data);
            // what the state machine refuses is not plain
            let Some(machine) = machine_row_starts(&data, &dialect, bytes_per_thread) else {
                assert!(
                    !all,
                    "{text:?} in buffers of {buffer}, parts of {bytes_per_thread}, {dialect:?}: the state machine \
                     refuses it"
                );
                continue;
            };
            if all {
                whole += 1;
                assert_eq!(fast, machine, "{text:?} in buffers of {buffer}, {dialect:?}");
            } else {
                stopped += 1;
                assert!(
                    machine.starts_with(&fast),
                    "{text:?} in buffers of {buffer}, {dialect:?}: {fast:?} before it stopped, {machine:?}"
                );
            }
        }
        // both ways are taken often, or this checks little
        assert!(whole > 20_000 && stopped > 20_000, "{whole} whole, {stopped} stopped");
    }

    /// A file as it is written with quotes: values with delimiters, quotes and line ends in them.
    #[test]
    fn fast_row_starts_of_quoted_values() {
        let files: [(&[u8], NewLine); 2] = [
            (b"a,\"b\nc\",\"d\"\"e\"\n1,\"\",3\n\"x,y\"\n\n4,5,6\n", NewLine::SingleN),
            (
                b"a,\"b\r\nc\",\"d\"\"e\"\r\n1,\"\",3\r\n\"x,y\"\r\n\r\n4,5,6\r\n",
                NewLine::CarryOn,
            ),
        ];
        for (data, new_line) in files {
            let dialect = Dialect {
                new_line,
                ..dialect(b",")
            };
            let machine = machine_row_starts(data, &dialect, 1).expect("a valid file");
            for buffer in 1..data.len() + 1 {
                assert_eq!(
                    fast_row_starts(data, &dialect, buffer, 1),
                    (machine.clone(), true),
                    "buffers of {buffer}"
                );
            }
            assert_eq!(machine.len(), 3, "{machine:?}");
        }
    }

    /// `count_lines` counts as a walk over the bytes does: every `\r`, and every `\n` that does not follow one.
    #[test]
    fn emptied_fields_keep_their_memory() {
        let data = b"a value".to_vec();
        let mut fields = Vec::with_capacity(1000);
        fields.push(Field {
            text: std::borrow::Cow::Borrowed(&data[..]),
            quoted: false,
            escaped: false,
            offset: 0,
            end: data.len(),
        });
        let (memory, capacity) = (fields.as_ptr() as usize, fields.capacity());
        let fields: Vec<Field<'static>> = emptied(fields);
        assert!(fields.is_empty());
        assert_eq!((fields.as_ptr() as usize, fields.capacity()), (memory, capacity));
    }

    #[test]
    fn count_lines_is_the_walk_over_the_bytes() {
        let walk = |data: &[u8], start: usize, end: usize| {
            (start..end)
                .filter(|&i| data[i] == b'\r' || (data[i] == b'\n' && (i == 0 || data[i - 1] != b'\r')))
                .count()
        };
        let data = b"\na\r\nb\r\r\n\n\rc\n\n\r\nd,e\r";
        for start in 0..=data.len() {
            for end in start..=data.len() {
                assert_eq!(count_lines(data, start, end), walk(data, start, end), "{start}..{end}");
            }
        }
    }

    fn rows(data: &[u8], dialect: Dialect) -> Vec<Vec<String>> {
        let mut scanner = ValueScanner::new(Machine::new(dialect, 0));
        let mut result = Vec::new();
        while let Some(Scanned::Row(row)) = scanner.next(data) {
            result.push(
                row.fields
                    .iter()
                    .map(|f| String::from_utf8_lossy(&f.text).into_owned())
                    .collect(),
            );
        }
        result
    }

    fn dialect(delimiter: &[u8]) -> Dialect {
        Dialect {
            delimiter: delimiter.to_vec(),
            quote: Some(b'"'),
            escape: Some(b'"'),
            comment: None,
            new_line: NewLine::SingleN,
            strict: true,
        }
    }

    #[test]
    fn rows_with_quotes_and_newlines() {
        let data = b"a,\"b\nc\",\"d\"\"e\"\n1,2,3\n";
        assert_eq!(
            rows(data, dialect(b",")),
            vec![vec!["a", "b\nc", "d\"e"], vec!["1", "2", "3"]]
        );
    }

    #[test]
    fn multi_byte_delimiter() {
        assert_eq!(
            rows(b"a||b\nc||\n", dialect(b"||")),
            vec![vec!["a", "b"], vec!["c", ""]]
        );
    }

    #[test]
    fn unterminated_quote() {
        let mut scanner = ValueScanner::new(Machine::new(dialect(b","), 0));
        assert!(matches!(scanner.next(b"\"abc"), Some(Scanned::Unterminated)));
    }

    #[test]
    fn sniffs_dialect_header_and_types() {
        let data = b"name;age\nx;1\ny;2\n";
        let sniffed = sniff(data, "x.csv", &CsvReadOptions::default(), None).unwrap();
        assert_eq!(sniffed.dialect.delimiter, b";");
        assert!(sniffed.header);
        assert_eq!(sniffed.names, vec!["name", "age"]);
        assert_eq!(sniffed.types, vec![LogicalType::VARCHAR, LogicalType::BIGINT]);
    }

    #[test]
    fn timestamp_sniffing_takes_only_utc_by_name() {
        let parsing = Parsing::default();
        let timestamp = LogicalType::new(LogicalTypeId::Timestamp);
        assert!(can_cast("2021-05-25 04:55:03.382494", &timestamp, &parsing));
        assert!(can_cast("2021-05-25 04:55:03.382494 UTC", &timestamp, &parsing));
        assert!(!can_cast("2021-05-25 04:55:03.382494 EST", &timestamp, &parsing));
        assert!(!can_cast("2021-05-25 04:55:03 America/New_York", &timestamp, &parsing));
        assert!(!can_cast("2021-05-25 04:55:03+01", &timestamp, &parsing));
    }

    #[test]
    fn no_header_generates_names() {
        let sniffed = sniff(b"1,2\n3,4\n", "x.csv", &CsvReadOptions::default(), None).unwrap();
        assert!(!sniffed.header);
        assert_eq!(sniffed.names, vec!["column0", "column1"]);
    }

    #[test]
    fn detects_date_formats() {
        let sniffed = sniff(
            b"d\n31/12/2020\n01/02/2021\n",
            "x.csv",
            &CsvReadOptions::default(),
            None,
        )
        .unwrap();
        assert_eq!(sniffed.types, vec![LogicalType::DATE]);
        assert_eq!(sniffed.date_format.as_deref(), Some("%d/%m/%Y"));
    }

    #[test]
    fn writes_quotes_where_needed() {
        let options = CsvWriteOptions::default();
        let mut out = Vec::new();
        options.write_value(&mut out, b"a,b", false);
        options.write_value(&mut out, b"plain", false);
        assert_eq!(out, b"\"a,b\"plain");
    }
}
