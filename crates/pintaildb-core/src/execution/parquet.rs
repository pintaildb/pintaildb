// Ported from cpp-baseline/extension/parquet @ rust-port-baseline
//
//! Reading and writing Parquet: the plan's v1, through the `parquet` crate's Arrow reader and writer.
//! Rows pass as `Value`s between Arrow and vectors, so this is complete rather than fast, and
//! neither filters nor projections are pushed into the file.

use super::physical::{PhysicalOperator, SourceState};
use crate::execution::file_system::FileReader as File;
use crate::execution::file_versions::{self, SeenVersion};
use crate::execution::parquet_writer::Codec;
use crate::function::cast::{CastMode, cast_vector};
use arrow::array::{Array, ArrayRef, AsArray, RecordBatch};
use arrow::datatypes::{self as adt, DataType, Field, TimeUnit};
use parking_lot::Mutex;
use parquet::arrow::arrow_reader::{ParquetRecordBatchReader, ParquetRecordBatchReaderBuilder};
use parquet::file::metadata::{ParquetMetaData, ParquetMetaDataReader};
use parquet::file::statistics::Statistics;
use parquet::schema::types::Type;
use pintaildb_common::types::{
    Date, Interval, LogicalType, LogicalTypeId, PhysicalType, StringT, Time, TimeTz, Timestamp,
};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::{DataChunk, SelectionVector, Vector};
use pintaildb_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
use std::collections::HashMap;
use std::sync::Arc;

#[path = "parquet_int96.rs"]
mod int96;
#[path = "parquet_native.rs"]
mod native;
#[path = "parquet_page_index.rs"]
mod page_index;
#[path = "parquet_prefetch.rs"]
pub mod prefetch;
use prefetch::PrefetchFile;

const UUID_EXTENSION: &str = "arrow.uuid";
const EXTENSION_KEY: &str = "ARROW:extension:name";

fn invalid(message: impl std::fmt::Display) -> Error {
    Error::new(ErrorKind::InvalidInput, message.to_string())
}

fn unsupported(what: impl std::fmt::Display) -> Error {
    crate::unported(format!("{what} in a Parquet file"))
}

/// The zones of the columns of files, by path and by the position of the column.
pub type FileZones = Arc<std::collections::HashMap<String, Vec<(usize, crate::catalog::ColumnZone)>>>;

/// What `read_parquet` found and was told.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ParquetScanData {
    /// the files, found as they are asked for: see [`crate::execution::multi_file::FileList`]
    pub files: crate::execution::multi_file::FileList,
    /// the footers of the files, each parsed once for the query: see [`Footers`]
    #[serde(skip)]
    pub footers: Footers,
    /// the statistics of the columns from those footers, each worked out once for the query: see
    /// [`StatisticsMemo`]
    #[serde(skip)]
    pub statistics: StatisticsMemo,
    /// the columns that come from the files
    pub names: Vec<String>,
    pub types: Vec<LogicalType>,
    pub binary_as_string: bool,
    /// `int96_as`
    pub int96_as: Int96As,
    /// `enable_geoparquet_conversion`: the columns of the GeoParquet metadata are GEOMETRY
    pub geoparquet_conversion: bool,
    /// `utf8_validation`
    pub utf8_validation: Utf8Validation,
    /// with COPY ... FROM, the columns of the table the columns of the files are loaded into
    pub table_columns: Vec<String>,
    pub union_by_name: bool,
    pub file_row_number: bool,
    pub filename: bool,
    pub hive: Vec<(String, LogicalType)>,
    /// the virtual columns, after the rest
    pub virtual_columns: Vec<crate::execution::multi_file::VirtualColumn>,
    /// `schema`: the columns by field id or name, in place of those of the first file
    pub schema: Option<Arc<Vec<crate::execution::parquet_schema::SchemaColumn>>>,
    /// `bound_schema`: the columns are declared, and read from each file by name
    pub bound: bool,
    /// `column_statistics`: what the caller says of columns, by position, in place of what the files say
    pub explicit_statistics: Vec<(usize, crate::catalog::ColumnStatistics)>,
    /// what the caller says of the columns of each file (its `column_statistics`), by path and by the position of
    /// the column: a file a filter can't be true for is left out when the filters are pushed into the scan
    pub file_zones: FileZones,
    /// by the columns from the files, those the query reads (`column_ids`); the others are NULL
    pub read: Option<Vec<bool>>,
    /// the hive partitions that are also columns of the files, by the position of the column
    pub hive_overrides: Vec<(usize, String)>,
    /// the name the function was called by, which EXPLAIN shows (`read_parquet`, `parquet_scan`)
    pub function_name: String,
    /// the arguments of the call, which tell two calls apart (`LogicalGet::parameters`)
    pub arguments: String,
    /// `table_filters`: conditions on one column each, over the columns of [`Self::output_types`]
    pub filters: Vec<crate::planner::expression::BoundExpr>,
    /// `OptionalFilter`s: implied by a filter above the scan, they only let it skip what none of their rows pass
    pub optional_filters: Vec<crate::planner::expression::BoundExpr>,
    /// by output column, those the operators above read (`projection_ids`), once unused columns are known
    pub projected: Option<Vec<bool>>,
    /// `ExtraOperatorInfo::file_filters`: the filters that left files out, as text
    pub file_filters: String,
    /// the order the binder read the columns in (`column_ids`), which EXPLAIN lists them in
    pub column_order: crate::execution::multi_file::ColumnOrder,
    /// `ExtraOperatorInfo::total_files`: how many files there were before that
    pub total_files: Option<usize>,
    /// the fields of columns pushed into the scan (`IsPushdownExtract`): the output column they are of, and
    /// what gives them; they are output columns after all others
    pub extracts: Vec<(usize, Arc<crate::planner::logical::PushedExtract>)>,
    /// `ParquetReaderProjectionExpressionType::BYTE_LENGTH`: the columns from the files read as the byte length of
    /// their values (`strlen`, `octet_length` pushed into the scan), which are BIGINT in [`Self::types`]
    pub byte_lengths: Vec<usize>,
    /// `projection_ids`: once a projection of just these is omitted, the columns of
    /// [`Self::output_types`] the scan emits, in order
    pub output: Option<Vec<usize>>,
    /// `maximum_files_for_stats`: a scan of at most this many files opens them all at bind, for their statistics
    /// and row counts (0: never)
    pub files_for_stats: usize,
    /// the filters left out the first file, whose reader the binder opened (`MultiFileReader::PruneReaders`), so
    /// no reader is left to give statistics
    pub initial_reader_pruned: bool,
    /// what the scan trusts the page index and the bounds of floats for
    pub page_pruning: PagePruning,
    /// `explicit_cardinality`: the rows the scan is estimated at
    pub explicit_cardinality: Option<u64>,
    /// `parquet_metadata_cache`: the footers the scan reads are kept, and the row groups of those kept are its
    /// partitions (`GetPartitionStats`); they don't give the scan column statistics
    pub metadata_cache: bool,
    /// how the row groups are prefetched (`disable_parquet_prefetching`, `prefetch_strategy`,
    /// `parquet_prefetch_column_gap`)
    pub prefetch: prefetch::PrefetchOptions,
    /// `parquet_native_decoder`: files whose columns read it can decode are read by PintailDB's own decoder
    /// (`docs/PARQUET_DECODER.md`), not the crate's Arrow reader
    pub native_decoder: bool,
    /// `parquet_aggregate_in_scan`: whether the planner may have the scan work out the aggregate above it by group
    /// ([`Self::aggregate`])
    pub aggregate_in_scan: bool,
    /// the aggregate above the scan, which the scan works out by group for the row groups it can: it gives the totals
    /// of each group of a row group as a row, with [`crate::function::aggregates::GroupTotals`] attached, rather than
    /// the rows (`docs/PARQUET_DECODER.md`)
    pub aggregate: Option<Arc<ScanAggregate>>,
}

/// What a Parquet scan works out by group for the aggregate above it ([`ParquetScanData::aggregate`]): the scan's
/// own columns (of [`ParquetScanData::types`]) that it groups by, those whose values it adds up, and by aggregate,
/// the one of those it reads (none for `count(*)`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScanAggregate {
    pub groups: Vec<usize>,
    pub values: Vec<usize>,
    pub of_aggregate: Vec<Option<usize>>,
    /// see [`crate::function::aggregates::GroupTotals::rows_only`]
    pub rows_only: RowsOnly,
}

/// Whether a scan that works out the aggregate above it by group is to give rows instead, from the next row group on:
/// the same switch for every reader of the scan and the totals they give. Not part of what the plan is.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct RowsOnly(pub Arc<std::sync::atomic::AtomicBool>);

impl PartialEq for RowsOnly {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for RowsOnly {}

/// `parquet_use_page_index`, and `can_have_nan` (or `parquet_can_have_nan`): how the statistics of a file may prune.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PagePruning {
    pub use_page_index: bool,
    /// FLOAT and DOUBLE columns without a `nan_count` may hold NaN beyond their max
    pub can_have_nan: bool,
}

impl Default for PagePruning {
    fn default() -> Self {
        Self {
            use_page_index: true,
            can_have_nan: false,
        }
    }
}

impl ParquetScanData {
    /// The output column at `at` as `HivePartitioning::GetKnownColumnValues` knows it: a hive partition or the
    /// file name, which have one value for each file.
    /// The name and type of output column `at`, if it is a hive partition column after those of the files.
    pub fn hive_column(&self, at: usize) -> Option<(&str, &LogicalType)> {
        let first = self.names.len() + usize::from(self.file_row_number) + usize::from(self.filename);
        let (key, ty) = self.hive.get(at.checked_sub(first)?)?;
        Some((key.as_str(), ty))
    }

    fn known_column(&self, at: usize) -> Option<KnownColumn<'_>> {
        if let Some((_, key)) = self.hive_overrides.iter().find(|(column, _)| *column == at) {
            return Some(KnownColumn::Hive(key, &self.types[at]));
        }
        let mut next = self.names.len() + usize::from(self.file_row_number);
        if self.filename {
            if at == next {
                return Some(KnownColumn::Filename);
            }
            next += 1;
        }
        if let Some((key, ty)) = at.checked_sub(next).and_then(|i| self.hive.get(i)) {
            return Some(KnownColumn::Hive(key, ty));
        }
        next += self.hive.len();
        match at.checked_sub(next).and_then(|i| self.virtual_columns.get(i)) {
            Some(crate::execution::multi_file::VirtualColumn::Filename) => Some(KnownColumn::Filename),
            _ => None,
        }
    }

    /// The hive partition that gives the output column at `at`, and its type, also where the files have the column too.
    pub fn hive_partition(&self, at: usize) -> Option<(&str, &LogicalType)> {
        match self.known_column(at)? {
            KnownColumn::Hive(key, ty) => Some((key, ty)),
            KnownColumn::Filename => None,
        }
    }

    /// The virtual column that is the output column at `at`, if it is one.
    pub fn virtual_column_at(&self, at: usize) -> Option<crate::execution::multi_file::VirtualColumn> {
        let first = self.output_types().len() - self.extracts.len() - self.virtual_columns.len();
        at.checked_sub(first).and_then(|i| self.virtual_columns.get(i)).copied()
    }

    /// Whether the output column at `at` is the row number of the rows in their file: `file_row_number` as an
    /// option of `read_parquet`, or the virtual column.
    pub fn is_file_row_number(&self, at: usize) -> bool {
        (self.file_row_number && at == self.names.len())
            || self.virtual_column_at(at) == Some(crate::execution::multi_file::VirtualColumn::FileRowNumber)
    }

    /// Whether the output column at `at` has one value for each file, which [`Self::known_value`] gives.
    pub fn is_known_per_file(&self, at: usize) -> bool {
        self.known_column(at).is_some()
    }

    /// The value of the output column at `at` in the file at `path`, if it has one for the whole file.
    pub fn known_value(&self, at: usize, path: &str) -> Option<Value> {
        match self.known_column(at)? {
            KnownColumn::Filename => Some(Value::varchar(path)),
            KnownColumn::Hive(key, ty) => super::csv::hive_value(path, key, ty).ok(),
        }
    }

    pub fn output_types(&self) -> Vec<LogicalType> {
        let mut types = self.types.clone();
        if self.file_row_number {
            types.push(LogicalType::BIGINT);
        }
        if self.filename {
            types.push(LogicalType::VARCHAR);
        }
        types.extend(self.hive.iter().map(|(_, ty)| ty.clone()));
        types.extend(crate::execution::multi_file::virtual_types(&self.virtual_columns));
        types.extend(self.extracts.iter().map(|(_, e)| e.expression.return_type.clone()));
        types
    }

    /// The types of the columns the scan emits: [`Self::output_types`], or those of [`Self::output`].
    pub fn emitted_types(&self) -> Vec<LogicalType> {
        let types = self.output_types();
        match &self.output {
            Some(output) => output.iter().map(|&at| types[at].clone()).collect(),
            None => types,
        }
    }
}

/// A column with one value for each file.
enum KnownColumn<'a> {
    Filename,
    /// the key of the partition, and the type of the column
    Hive(&'a str, &'a LogicalType),
}

/// The numbers in `text`, in order.
fn numbers_in(text: &str) -> Vec<u64> {
    text.split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse().ok())
        .collect()
}

/// The codecs of the column chunks of the file at `path`.
fn file_codecs(path: &str) -> Vec<parquet::basic::Compression> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let Ok(metadata) = ParquetMetaDataReader::new().parse_and_finish(&file) else {
        return Vec::new();
    };
    metadata
        .row_groups()
        .iter()
        .flat_map(|group| group.columns().iter().map(|column| column.compression()))
        .collect()
}

/// The error C++ gives for the corruption the crate reports as `message`, in the file at `path` (the checks of
/// `ParquetReader`, `ColumnReader` and their decoders); `None` where there is no such error to give.
fn corrupt_file_error(path: &str, message: &str) -> Option<Error> {
    use parquet::basic::Compression as Codec;
    let numbers = numbers_in(message);
    let error = |kind: ErrorKind, text: String| Some(Error::new(kind, text));
    if message.contains("Parquet file too small. Size is") {
        return error(
            ErrorKind::DataCorruption,
            format!("Footer length error in file '{path}'"),
        );
    }
    if message.contains("Actual decompressed size doesn't match the expected one") && numbers.len() >= 2 {
        let codecs = file_codecs(path);
        let name = if codecs.iter().any(|c| matches!(c, Codec::GZIP(_))) {
            "GZIP"
        } else if codecs.iter().any(|c| matches!(c, Codec::BROTLI(_))) {
            "Brotli"
        } else {
            return None;
        };
        return error(
            ErrorKind::DataCorruption,
            format!(
                "Failed to read file \"{path}\": {name} uncompressed data size mismatch (expected {}, actual: {})",
                numbers[1], numbers[0]
            ),
        );
    }
    if message.contains("unexpected end of file") && file_codecs(path).iter().any(|c| matches!(c, Codec::GZIP(_))) {
        return error(
            ErrorKind::Invalid,
            "Failed to decompress GZIP block: incomplete GZIP member footer".to_string(),
        );
    }
    // `ByteBuffer`'s bounds checks
    if message.contains("not enough data to read levels") || message.contains("insufficient values read from column") {
        return error(ErrorKind::Invalid, "Out of buffer".to_string());
    }
    if message.contains("out of sync in read_records") && numbers.len() >= 2 {
        return error(
            ErrorKind::InvalidInput,
            format!(
                "Mismatch in parquet read, expected {} rows, got {}",
                numbers[numbers.len() - 2],
                numbers[numbers.len() - 1]
            ),
        );
    }
    if (message.contains("Invalid DECIMAL precision:") || message.contains("Invalid DECIMAL scale:"))
        && let Some((precision, scale)) = invalid_decimal(path)
    {
        return error(
            ErrorKind::Io,
            format!("Invalid DECIMAL precision {precision} and scale {scale}"),
        );
    }
    if message.contains("Invalid DECIMAL: scale") && numbers.len() >= 2 {
        return error(
            ErrorKind::Io,
            format!("Invalid DECIMAL precision {} and scale {}", numbers[1], numbers[0]),
        );
    }
    if message.contains("Invalid or corrupted RLE bit width") && numbers.len() >= 2 {
        return error(
            ErrorKind::Io,
            format!(
                "The width ({}) of the bitpacked data exceeds the maximum width ({}) for the target type, the file \
                 might be corrupted.",
                numbers[0], numbers[1]
            ),
        );
    }
    if message.contains("cannot have zero miniblocks per block") {
        return error(
            ErrorKind::InvalidInput,
            "Parquet file has invalid number of miniblocks per block for DELTA_BINARY_PACKED".to_string(),
        );
    }
    if message.contains("encountered non UTF-8 data") {
        return error(
            ErrorKind::InvalidInput,
            format!("Invalid string encoding found in Parquet file \"{path}\": value is not valid UTF8!"),
        );
    }
    if let Some(at) = message.find(" cannot annotate field ") {
        // e.g. `INT_64 cannot annotate field 'val' because it is not a INT64 field`
        let converted = message[..at].rsplit(' ').next().unwrap_or_default().replace('_', "");
        let physical = message
            .rsplit("not a ")
            .next()
            .and_then(|rest| rest.split(' ').next())
            .unwrap_or_default();
        if converted == "INTERVAL" {
            return error(
                ErrorKind::DataCorruption,
                "INTERVAL converted type can only be set for value of Type::FIXED_LEN_BYTE_ARRAY of length 12"
                    .to_string(),
            );
        }
        return error(
            ErrorKind::Io,
            format!("{converted} converted type can only be set for value of Type::{physical}"),
        );
    }
    if message.contains("Required field encodings is missing") {
        return error(
            ErrorKind::InvalidInput,
            format!("Failed to read file \"{path}\": column chunk is missing its metadata"),
        );
    }
    if let Some(rest) = message.split("Invalid FIXED_LEN_BYTE_ARRAY length: ").nth(1) {
        // e.g. `-1 for field 'u'`
        let length = rest.split(' ').next().unwrap_or_default();
        let field = rest.split('\'').nth(1).unwrap_or_default();
        return error(
            ErrorKind::Io,
            format!("Invalid negative type_length {length} for column \"{field}\""),
        );
    }
    if message.contains("column start and length should not be negative") {
        return error(
            ErrorKind::DataCorruption,
            format!("Failed to read file \"{path}\": metadata is corrupt. Column chunk has a negative offset or size"),
        );
    }
    None
}

/// An error of the crate reading the file at `path`: what C++ says of the same corruption, if it is one.
fn read_error(path: &str, prefix: &str, error: impl std::fmt::Display) -> Error {
    let message = error.to_string();
    known_error(path, &message).unwrap_or_else(|| match message.split_once("corrupt page: ") {
        // a page PintailDB's own decoder could not make sense of
        Some((_, reason)) => invalid(format!(
            "Invalid Parquet file \"{path}\": {reason}. Parquet file is likely corrupted"
        )),
        None => invalid(format!("{prefix} \"{path}\": {message}")),
    })
}

/// What C++ says of the corruption behind an error of the crate: as the crate says it, then by looking at the pages
/// (which only a read that failed does).
fn known_error(path: &str, message: &str) -> Option<Error> {
    page_index::offset_index_error(message)
        .or_else(|| corrupt_file_error(path, message))
        .or_else(|| super::parquet_pages::page_error(path))
        .or_else(|| super::parquet_pages::dictionary_error(message))
}

/// Runs the crate on a file that may be corrupt: it panics on some, which must stay one query's error.
fn guarded<T>(path: &str, read: impl FnOnce() -> Result<T>) -> Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(read)).unwrap_or_else(|panic| {
        let reason = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap_or("the file is corrupt");
        Err(known_error(path, reason).unwrap_or_else(|| {
            invalid(format!(
                "Invalid Parquet file \"{path}\": {reason}. Parquet file is likely corrupted"
            ))
        }))
    })
}

fn open_builder(path: &str) -> Result<ParquetRecordBatchReaderBuilder<PrefetchFile>> {
    open_builder_on(&PrefetchFile::open(path)?, path)
}

/// [`open_builder`] reading through `input`, whose read heads the scan registers.
fn open_builder_on(input: &PrefetchFile, path: &str) -> Result<ParquetRecordBatchReaderBuilder<PrefetchFile>> {
    let file = input.clone();
    let builder = guarded(path, || {
        // the page counts of the column chunks, which say what reading one holds ([`read_charge`])
        let options = parquet::arrow::arrow_reader::ArrowReaderOptions::new().with_encoding_stats_as_mask(false);
        ParquetRecordBatchReaderBuilder::try_new_with_options(file, options)
            .map_err(|e| read_error(path, "Invalid Parquet file", e))
    });
    // a footer the crate can't parse, but C++ can: see `lenient_metadata`
    let builder = builder.or_else(|error| {
        use parquet::arrow::arrow_reader::{ArrowReaderMetadata, ArrowReaderOptions};
        let Some(metadata) = lenient_metadata(input, None) else {
            return Err(error);
        };
        let metadata =
            ArrowReaderMetadata::try_new(Arc::new(metadata), ArrowReaderOptions::new()).map_err(|_| error)?;
        Ok(ParquetRecordBatchReaderBuilder::new_with_metadata(
            input.clone(),
            metadata,
        ))
    });
    // C++ checks what the footer says before anything reads it, and the crate stops at other things first
    if !footer_checked(path) {
        if let Some(error) = footer_error(input, path) {
            return Err(error);
        }
        mark_footer_checked(path);
    }
    let builder = without_small_dictionary_offsets(input, path, builder?)?;
    let builder = with_rows_of_groups(input, path, builder)?;
    check_schema_depth(builder.parquet_schema().root_schema(), path)?;
    check_variant_groups(builder.parquet_schema().root_schema(), path)?;
    Ok(builder)
}

/// `ColumnReader::PrepareRead` starts a chunk at its dictionary page only for a `dictionary_page_offset` of 4 or
/// more (past the magic bytes), and otherwise at its first data page, where the crate would read from the offset.
fn without_small_dictionary_offsets(
    input: &PrefetchFile,
    path: &str,
    builder: ParquetRecordBatchReaderBuilder<PrefetchFile>,
) -> Result<ParquetRecordBatchReaderBuilder<PrefetchFile>> {
    use parquet::arrow::arrow_reader::{ArrowReaderMetadata, ArrowReaderOptions};
    use parquet::file::metadata::ParquetMetaDataBuilder;
    let small = |chunk: &parquet::file::metadata::ColumnChunkMetaData| {
        chunk
            .dictionary_page_offset()
            .is_some_and(|offset| (0..4).contains(&offset))
    };
    let metadata = builder.metadata();
    if !metadata
        .row_groups()
        .iter()
        .any(|group| group.columns().iter().any(small))
    {
        return Ok(builder);
    }
    let mut fixed = ParquetMetaDataBuilder::new_from_metadata(metadata.as_ref().clone());
    let groups = fixed
        .take_row_groups()
        .into_iter()
        .map(|group| {
            let columns = group
                .columns()
                .iter()
                .map(|chunk| {
                    if small(chunk) {
                        chunk.clone().into_builder().set_dictionary_page_offset(None).build()
                    } else {
                        Ok(chunk.clone())
                    }
                })
                .collect::<parquet::errors::Result<Vec<_>>>()?;
            group.into_builder().set_column_metadata(columns).build()
        })
        .collect::<parquet::errors::Result<Vec<_>>>()
        .map_err(|e| read_error(path, "Invalid Parquet file", e))?;
    let options = ArrowReaderOptions::new().with_schema(Arc::clone(builder.schema()));
    let metadata = ArrowReaderMetadata::try_new(Arc::new(fixed.set_row_groups(groups).build()), options)
        .map_err(|e| read_error(path, "Invalid Parquet file", e))?;
    Ok(ParquetRecordBatchReaderBuilder::new_with_metadata(
        input.clone(),
        metadata,
    ))
}

/// The crate makes batches of no more rows than the footer says the file has. Where that is less than its row groups have
/// ([`footer_rows`]), it is told theirs.
fn with_rows_of_groups(
    input: &PrefetchFile,
    path: &str,
    builder: ParquetRecordBatchReaderBuilder<PrefetchFile>,
) -> Result<ParquetRecordBatchReaderBuilder<PrefetchFile>> {
    use parquet::arrow::arrow_reader::{ArrowReaderMetadata, ArrowReaderOptions};
    use parquet::file::metadata::FileMetaData;
    let metadata = builder.metadata();
    let file = metadata.file_metadata();
    let rows = footer_rows(metadata) as i64;
    if file.num_rows() >= rows {
        return Ok(builder);
    }
    let file = FileMetaData::new(
        file.version(),
        rows,
        file.created_by().map(str::to_string),
        file.key_value_metadata().cloned(),
        file.schema_descr_ptr(),
        file.column_orders().cloned(),
    );
    let fixed = ParquetMetaData::new(file, metadata.row_groups().to_vec());
    let options = ArrowReaderOptions::new().with_schema(Arc::clone(builder.schema()));
    let metadata = ArrowReaderMetadata::try_new(Arc::new(fixed), options)
        .map_err(|e| read_error(path, "Invalid Parquet file", e))?;
    Ok(ParquetRecordBatchReaderBuilder::new_with_metadata(
        input.clone(),
        metadata,
    ))
}

/// `MAX_PARQUET_SCHEMA_DEPTH`: deeper schemas would overflow the stack while being read.
const MAX_PARQUET_SCHEMA_DEPTH: usize = 500;

/// The depth check of `ParquetReader::ParseSchemaRecursive`, the root at depth 0, walked without
/// recursion so that the check itself can't overflow the stack.
fn check_schema_depth(root: &parquet::schema::types::Type, path: &str) -> Result<()> {
    let mut pending = vec![(root, 0usize)];
    while let Some((ty, depth)) = pending.pop() {
        if depth > MAX_PARQUET_SCHEMA_DEPTH {
            return Err(invalid(format!(
                "Malformed Parquet schema in file \"{path}\": the schema is nested more than \
                 {MAX_PARQUET_SCHEMA_DEPTH} levels deep"
            )));
        }
        if ty.is_group() {
            pending.extend(ty.get_fields().iter().map(|field| (field.as_ref(), depth + 1)));
        }
    }
    Ok(())
}

/// A FIXED_LEN_BYTE_ARRAY(12) annotated INTERVAL.
fn is_interval(ty: &parquet::schema::types::Type) -> bool {
    ty.is_primitive()
        && ty.get_physical_type() == parquet::basic::Type::FIXED_LEN_BYTE_ARRAY
        && ty.get_basic_info().converted_type() == parquet::basic::ConvertedType::INTERVAL
}

fn has_interval(ty: &parquet::schema::types::Type) -> bool {
    if ty.is_group() {
        ty.get_fields().iter().any(|field| has_interval(field))
    } else {
        is_interval(ty)
    }
}

/// [`open_builder`] with some annotations taken out of the schema the crate converts, so that it reads the bytes:
/// - with `strings`, those of STRING columns, which it would check are UTF-8, for a repairing `utf8_validation`
/// - those of INTERVALs, whose months its intervals (DayTime) leave out
fn open_builder_as_bytes(
    input: &PrefetchFile,
    path: &str,
    strings: bool,
) -> Result<ParquetRecordBatchReaderBuilder<PrefetchFile>> {
    use parquet::arrow::arrow_reader::{ArrowReaderMetadata, ArrowReaderOptions};
    use parquet::basic::{ConvertedType, LogicalType as Logical};
    use parquet::file::metadata::{FileMetaData, ParquetMetaData};
    use parquet::schema::types::{SchemaDescriptor, Type as SchemaType, TypePtr};
    fn strip(ty: &TypePtr, strings: bool) -> parquet::errors::Result<TypePtr> {
        let info = ty.get_basic_info();
        if ty.is_group() {
            let fields = ty
                .get_fields()
                .iter()
                .map(|field| strip(field, strings))
                .collect::<parquet::errors::Result<Vec<_>>>()?;
            let mut builder = SchemaType::group_type_builder(info.name())
                .with_fields(fields)
                .with_logical_type(info.logical_type_ref().cloned())
                .with_converted_type(info.converted_type());
            if info.has_repetition() {
                builder = builder.with_repetition(info.repetition());
            }
            if info.has_id() {
                builder = builder.with_id(Some(info.id()));
            }
            return Ok(Arc::new(builder.build()?));
        }
        let is_string = strings
            && ty.get_physical_type() == parquet::basic::Type::BYTE_ARRAY
            && (matches!(info.logical_type_ref(), Some(Logical::String))
                || info.converted_type() == ConvertedType::UTF8);
        if !is_string && !is_interval(ty) {
            return Ok(Arc::clone(ty));
        }
        let mut builder =
            SchemaType::primitive_type_builder(info.name(), ty.get_physical_type()).with_repetition(info.repetition());
        if let SchemaType::PrimitiveType { type_length, .. } = ty.as_ref() {
            builder = builder.with_length(*type_length);
        }
        if info.has_id() {
            builder = builder.with_id(Some(info.id()));
        }
        Ok(Arc::new(builder.build()?))
    }
    let builder = open_builder_on(input, path)?;
    let metadata = builder.metadata();
    let file = metadata.file_metadata();
    let root = guarded(path, || {
        strip(&file.schema_descr().root_schema_ptr(), strings).map_err(|e| read_error(path, "Invalid Parquet file", e))
    })?;
    let file_metadata = FileMetaData::new(
        file.version(),
        file.num_rows(),
        file.created_by().map(str::to_string),
        file.key_value_metadata().cloned(),
        Arc::new(SchemaDescriptor::new(root)),
        file.column_orders().cloned(),
    );
    let stripped = ParquetMetaData::new(file_metadata, metadata.row_groups().to_vec());
    let options = ArrowReaderOptions::new().with_skip_arrow_metadata(true);
    let reader_metadata = ArrowReaderMetadata::try_new(Arc::new(stripped), options)
        .map_err(|e| read_error(path, "Invalid Parquet file", e))?;
    Ok(ParquetRecordBatchReaderBuilder::new_with_metadata(
        input.clone(),
        reader_metadata,
    ))
}

/// The types the crate is told to read some columns as (its schema hints):
/// - INT96 timestamps as microseconds where `int96_as` makes TIMESTAMPs of them, as
///   `ImpalaTimestampToMicroseconds` does: the crate's nanoseconds overflow before 1677 and after 2262
/// - INTERVALs with their months, which the crate's default (DayTime) leaves out
/// - DECIMALs stored as INT32 or INT64 at that width (Decimal32, Decimal64): the crate's default widens each value to
///   128 bits, which the scan narrows again to the width the column's type keeps
fn with_schema_hints(
    input: &PrefetchFile,
    path: &str,
    builder: ParquetRecordBatchReaderBuilder<PrefetchFile>,
    special: &[Special],
    int96_as: Int96As,
) -> Result<ParquetRecordBatchReaderBuilder<PrefetchFile>> {
    use parquet::arrow::arrow_reader::{ArrowReaderMetadata, ArrowReaderOptions};
    fn hint(ty: &DataType) -> Option<DataType> {
        match ty {
            DataType::Interval(adt::IntervalUnit::DayTime) => Some(DataType::Interval(adt::IntervalUnit::MonthDayNano)),
            DataType::List(child) => Some(DataType::List(Arc::new(hint_field(child)?))),
            DataType::LargeList(child) => Some(DataType::LargeList(Arc::new(hint_field(child)?))),
            DataType::Struct(fields) => {
                let mut changed = false;
                let fields: Vec<Field> = fields
                    .iter()
                    .map(|f| match hint_field(f) {
                        Some(f) => {
                            changed = true;
                            f
                        }
                        None => f.as_ref().clone(),
                    })
                    .collect();
                changed.then(|| DataType::Struct(fields.into()))
            }
            DataType::Map(entries, sorted) => Some(DataType::Map(Arc::new(hint_field(entries)?), *sorted)),
            _ => None,
        }
    }
    fn hint_field(field: &Field) -> Option<Field> {
        hint(field.data_type()).map(|ty| field.clone().with_data_type(ty))
    }
    let dictionary_roots = dictionary_roots(builder.metadata());
    let stored_decimals = stored_decimal_widths(builder.metadata());
    let schema = builder.schema();
    let mut changed = false;
    let fields: Vec<Field> = schema
        .fields()
        .iter()
        .enumerate()
        .map(|(index, field)| {
            if special.get(index) == Some(&Special::Int96) && int96_as == Int96As::Timestamp {
                changed = true;
                return field
                    .as_ref()
                    .clone()
                    .with_data_type(DataType::Timestamp(TimeUnit::Microsecond, None));
            }
            if special.get(index) == Some(&Special::Variant) {
                return field.as_ref().clone();
            }
            if let DataType::Decimal128(width, scale) = field.data_type()
                && let Some(physical) = stored_decimals.get(index).copied().flatten()
            {
                changed = true;
                let narrow = match physical {
                    parquet::basic::Type::INT32 => DataType::Decimal32(*width, *scale),
                    _ => DataType::Decimal64(*width, *scale),
                };
                return field.as_ref().clone().with_data_type(narrow);
            }
            if matches!(field.data_type(), DataType::Utf8 | DataType::LargeUtf8)
                && dictionary_roots.get(index).copied().unwrap_or(false)
            {
                changed = true;
                let value = field.data_type().clone();
                return field
                    .as_ref()
                    .clone()
                    .with_data_type(DataType::Dictionary(Box::new(DataType::Int32), Box::new(value)));
            }
            match hint_field(field) {
                Some(hinted) => {
                    changed = true;
                    hinted
                }
                None => field.as_ref().clone(),
            }
        })
        .collect();
    if !changed {
        return Ok(builder);
    }
    let hinted = Arc::new(adt::Schema::new_with_metadata(fields, schema.metadata().clone()));
    let options = ArrowReaderOptions::new().with_schema(hinted);
    let metadata = ArrowReaderMetadata::try_new(Arc::clone(builder.metadata()), options)
        .map_err(|e| read_error(path, "Invalid Parquet file", e))?;
    Ok(ParquetRecordBatchReaderBuilder::new_with_metadata(
        input.clone(),
        metadata,
    ))
}

/// By column of the file, the physical type of a column of its own (not a part of a group) that is a DECIMAL stored as
/// INT32 or INT64.
fn stored_decimal_widths(metadata: &ParquetMetaData) -> Vec<Option<parquet::basic::Type>> {
    let descr = metadata.file_metadata().schema_descr();
    let roots = descr.root_schema().get_fields().len();
    let mut widths = vec![None; roots];
    for leaf in 0..descr.num_columns() {
        let column = descr.column(leaf);
        let decimal = matches!(
            column.logical_type_ref(),
            Some(parquet::basic::LogicalType::Decimal { .. })
        ) || column.converted_type() == parquet::basic::ConvertedType::DECIMAL;
        let physical = column.physical_type();
        if column.path().parts().len() == 1
            && decimal
            && matches!(physical, parquet::basic::Type::INT32 | parquet::basic::Type::INT64)
        {
            widths[descr.get_column_root_idx(leaf)] = Some(physical);
        }
    }
    widths
}

/// By column of the file, whether it is a column of its own (not a part of a group) whose data pages are all
/// dictionary-encoded, in every row group: the strings of such a column are read as a dictionary, which the scan
/// keeps as a dictionary vector. A column with a page that is not falls back to plain values for the rest of its
/// chunk, which the reader would hash back into a dictionary, so it is read as plain strings.
// BIT_PACKED, deprecated, is what older writers list for the levels of a chunk that is dictionary-encoded
#[allow(deprecated)]
fn dictionary_roots(metadata: &ParquetMetaData) -> Vec<bool> {
    use parquet::basic::{Encoding, PageType};
    let descriptor = metadata.file_metadata().schema_descr();
    let mut roots = vec![false; descriptor.root_schema().get_fields().len()];
    if metadata.num_row_groups() == 0 {
        return roots;
    }
    let dictionary = |encoding: Encoding| matches!(encoding, Encoding::PLAIN_DICTIONARY | Encoding::RLE_DICTIONARY);
    for leaf in 0..descriptor.num_columns() {
        let root = descriptor.get_column_root_idx(leaf);
        if descriptor.column(leaf).path().parts().len() != 1 {
            continue;
        }
        roots[root] = metadata.row_groups().iter().all(|group| {
            let chunk = group.column(leaf);
            chunk.dictionary_page_offset().is_some()
                && match chunk.page_encoding_stats() {
                    Some(stats) => stats
                        .iter()
                        .filter(|stat| stat.page_type != PageType::DICTIONARY_PAGE)
                        .all(|stat| dictionary(stat.encoding)),
                    // without page statistics, a chunk that lists PLAIN may have plain data pages
                    None => chunk.encodings().all(|encoding| {
                        dictionary(encoding) || matches!(encoding, Encoding::RLE | Encoding::BIT_PACKED)
                    }),
                }
        });
    }
    roots
}

/// `VariantColumnReader`: a VARIANT group starts with its `metadata` and `value`.
fn check_variant_groups(ty: &parquet::schema::types::Type, path: &str) -> Result<()> {
    if ty.is_primitive() {
        return Ok(());
    }
    let fields = ty.get_fields();
    if matches!(
        ty.get_basic_info().logical_type_ref(),
        Some(parquet::basic::LogicalType::Variant(_))
    ) {
        let name = |i: usize| fields.get(i).map(|f| f.name());
        let ok = matches!(
            (name(0), name(1)),
            (Some("metadata"), Some("value")) | (Some("value"), Some("metadata"))
        );
        if !ok {
            return Err(Error::new(
                ErrorKind::DataCorruption,
                format!(
                    "Failed to read file \"{path}\": the Variant column must have 'metadata' and 'value' as the first two columns"
                ),
            ));
        }
    }
    fields.iter().try_for_each(|field| check_variant_groups(field, path))
}

/// `ParquetReader::DeriveLogicalType`, from what the crate makes of the file.
fn logical_type(field: &Field, binary_as_string: bool) -> Result<LogicalType> {
    let text_or_blob = if binary_as_string {
        LogicalType::VARCHAR
    } else {
        LogicalType::BLOB
    };
    Ok(match field.data_type() {
        DataType::Null => LogicalType::INTEGER,
        DataType::Boolean => LogicalType::BOOLEAN,
        DataType::Int8 => LogicalType::TINYINT,
        DataType::Int16 => LogicalType::SMALLINT,
        DataType::Int32 => LogicalType::INTEGER,
        DataType::Int64 => LogicalType::BIGINT,
        DataType::UInt8 => LogicalType::UTINYINT,
        DataType::UInt16 => LogicalType::USMALLINT,
        DataType::UInt32 => LogicalType::UINTEGER,
        DataType::UInt64 => LogicalType::UBIGINT,
        DataType::Float16 | DataType::Float32 => LogicalType::FLOAT,
        DataType::Float64 => LogicalType::DOUBLE,
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => LogicalType::VARCHAR,
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView => text_or_blob,
        DataType::FixedSizeBinary(16)
            if field
                .metadata()
                .get(EXTENSION_KEY)
                .is_some_and(|name| name == UUID_EXTENSION) =>
        {
            LogicalType::UUID
        }
        DataType::FixedSizeBinary(_) => text_or_blob,
        DataType::Date32 | DataType::Date64 => LogicalType::DATE,
        DataType::Time64(TimeUnit::Nanosecond) => LogicalType::new(LogicalTypeId::TimeNs),
        DataType::Time32(_) | DataType::Time64(_) => LogicalType::TIME,
        DataType::Timestamp(TimeUnit::Nanosecond, None) => LogicalType::new(LogicalTypeId::TimestampNs),
        DataType::Timestamp(_, None) => LogicalType::TIMESTAMP,
        // `ParquetTimestampTzLogicalType`
        DataType::Timestamp(TimeUnit::Nanosecond, Some(_)) => LogicalType::new(LogicalTypeId::TimestampTzNs),
        DataType::Timestamp(_, Some(_)) => LogicalType::new(LogicalTypeId::TimestampTz),
        DataType::Interval(_) => LogicalType::INTERVAL,
        DataType::Decimal32(width, scale) | DataType::Decimal64(width, scale) | DataType::Decimal128(width, scale) => {
            LogicalType::decimal(*width, (*scale).max(0) as u8)
        }
        DataType::Decimal256(..) => LogicalType::DOUBLE,
        DataType::List(child) | DataType::LargeList(child) | DataType::FixedSizeList(child, _) => {
            LogicalType::list(logical_type(child, binary_as_string)?)
        }
        DataType::Struct(fields) => LogicalType::struct_type(
            deduplicate_names(fields.iter().map(|f| f.name()))
                .into_iter()
                .zip(fields.iter())
                .map(|(name, f)| Ok((name, logical_type(f, binary_as_string)?)))
                .collect::<Result<_>>()?,
        ),
        DataType::Map(entries, _) => {
            let DataType::Struct(fields) = entries.data_type() else {
                return Err(invalid("A MAP in a Parquet file has no key and value"));
            };
            LogicalType::map(
                logical_type(&fields[0], binary_as_string)?,
                logical_type(&fields[1], binary_as_string)?,
            )
        }
        DataType::Dictionary(_, value) => {
            logical_type(&Field::new(field.name(), (**value).clone(), true), binary_as_string)?
        }
        other => return Err(unsupported(format!("the type {other}"))),
    })
}

/// `CheckParquetTime`: a TIME (not one in UTC, which wraps) is within a day, 24:00:00 included.
fn check_time(raw: i64, day: i64, ty: &LogicalType) -> Result<()> {
    if ty.id() == LogicalTypeId::TimeTz || (0..=day).contains(&raw) {
        return Ok(());
    }
    Err(invalid(format!(
        "Invalid TIME value {raw} in Parquet file - TIME values must be within a day"
    )))
}

/// `ParquetWrapTime`: a TIMETZ of any number of microseconds, as the time of day it falls on.
fn time_tz_value(micros: i64) -> Value {
    Value::time_tz(TimeTz::new(Time(micros.rem_euclid(86_400_000_000)), 0))
}

/// `StringColumnReader::Utf8ValidationOption`: what reading invalid UTF-8 into a VARCHAR does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Utf8Validation {
    /// an error
    #[default]
    Strict,
    /// each invalid byte becomes `?` (`Utf8Proc::MakeValid`)
    Replace,
    /// invalid bytes are left out (`Utf8Proc::RemoveInvalid`)
    Ignore,
}

impl Utf8Validation {
    /// `GetUtf8ValidationOption`
    pub fn parse(text: &str) -> Result<Self> {
        match text.to_lowercase().as_str() {
            "strict" => Ok(Self::Strict),
            "replace" => Ok(Self::Replace),
            "ignore" => Ok(Self::Ignore),
            _ => Err(Error::new(
                ErrorKind::Binder,
                format!(
                    "utf8_validation option \"{text}\" not recognized, must be one of 'strict', 'replace', 'ignore'"
                ),
            )),
        }
    }

    /// `RepairsInvalidUTF8`: the values no longer lie within the statistics of the stored bytes.
    pub fn repairs(self) -> bool {
        self != Self::Strict
    }
}

thread_local! {
    /// The `utf8_validation` of the scan converting values on this thread.
    static UTF8_VALIDATION: std::cell::Cell<Utf8Validation> = const { std::cell::Cell::new(Utf8Validation::Strict) };
}

/// Runs `f` with the values it converts repaired as `mode` says.
fn with_utf8_validation<T>(mode: Utf8Validation, f: impl FnOnce() -> T) -> T {
    let previous = UTF8_VALIDATION.with(|cell| cell.replace(mode));
    let result = f();
    UTF8_VALIDATION.with(|cell| cell.set(previous));
    result
}

/// What `read_parquet` makes of INT96 columns (`int96_as`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Int96As {
    /// microseconds, the nanoseconds cut off
    #[default]
    Timestamp,
    TimestampNs,
    /// `STRUCT(date DATE, time TIME_NS)`, all of the value
    Struct,
}

/// A TIME, or with `ty` TIMETZ, a TIME in UTC wrapped into the day (`ParquetIntToTimeTZ`).
fn time_value(micros: i64, ty: &LogicalType) -> Value {
    if ty.id() == LogicalTypeId::TimeTz {
        time_tz_value(micros)
    } else {
        Value::time(Time(micros))
    }
}

/// What the crate leaves out of a top-level column's type.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Special {
    None,
    /// INT96 (Impala timestamps), which the crate reads as nanoseconds
    Int96,
    /// a TIME adjusted to UTC, which the C++ baseline reads as TIMETZ
    TimeUtc,
    /// a group annotated as VARIANT
    Variant,
    /// annotated UNKNOWN: a column of NULLs, whatever its physical type
    Null,
    /// WKB, annotated GEOMETRY or GEOGRAPHY or named in the GeoParquet metadata, with its CRS (empty for none)
    Geometry(String),
    /// strings annotated JSON (`ConvertedType::JSON`): a leaf, or a list of them (`true`)
    Json(bool),
    /// a column with HUGEINTs in it, which the schema has as DECIMALs or bytes: for each of its leaves in order, whether
    /// it is a HUGEINT or a UHUGEINT
    Wide(Vec<Option<LogicalTypeId>>),
}

/// The HUGEINTs and UHUGEINTs of a file by their path, as its metadata names them
/// ([`crate::execution::parquet_writer::WIDE_KEY`]).
fn named_wide_integers(metadata: &ParquetMetaData) -> HashMap<Vec<String>, LogicalTypeId> {
    use pintaildb_common::json::{Json, parse};
    let entry = metadata
        .file_metadata()
        .key_value_metadata()
        .and_then(|kvs| {
            kvs.iter()
                .find(|kv| kv.key == crate::execution::parquet_writer::WIDE_KEY)
        })
        .and_then(|kv| parse(kv.value.as_deref()?).ok());
    let Some(Json::Array(columns)) = &entry else {
        return HashMap::new();
    };
    let named = |column: &Json| {
        let Json::Array(parts) = column else { return None };
        let parts = parts.iter().map(|part| match part {
            Json::Str(part) => Some(part.clone()),
            _ => None,
        });
        let mut parts = parts.collect::<Option<Vec<_>>>()?.into_iter();
        let id = match parts.next()?.as_str() {
            "HUGEINT" => LogicalTypeId::HugeInt,
            "UHUGEINT" => LogicalTypeId::UHugeInt,
            _ => return None,
        };
        Some((parts.collect(), id))
    };
    columns.iter().filter_map(named).collect()
}

/// Whether the leaf `field` is stored as the writer stores a HUGEINT: another program may have kept the metadata and
/// changed the column.
fn stored_as_wide_integer(field: &parquet::schema::types::Type) -> bool {
    use crate::execution::parquet_writer::{WIDE_BYTES, WIDE_DIGITS};
    use parquet::basic::{ConvertedType, LogicalType as L};
    let parquet::schema::types::Type::PrimitiveType {
        basic_info,
        physical_type: parquet::basic::Type::FIXED_LEN_BYTE_ARRAY,
        type_length,
        scale,
        precision,
    } = field
    else {
        return false;
    };
    usize::try_from(*type_length) == Ok(WIDE_BYTES)
        && match (basic_info.logical_type_ref(), basic_info.converted_type()) {
            (None, ConvertedType::NONE) => true,
            (None | Some(L::Decimal(_)), ConvertedType::DECIMAL) => *scale == 0 && *precision == WIDE_DIGITS,
            _ => false,
        }
}

/// [`Special::Wide`] of a column with one of `named` in it, otherwise [`Special::None`].
fn wide_or_none(field: &parquet::schema::types::Type, named: &HashMap<Vec<String>, LogicalTypeId>) -> Special {
    fn leaves(
        field: &parquet::schema::types::Type,
        path: &mut Vec<String>,
        named: &HashMap<Vec<String>, LogicalTypeId>,
        out: &mut Vec<Option<LogicalTypeId>>,
    ) {
        path.push(field.name().to_string());
        if field.is_primitive() {
            out.push(
                named
                    .get(path.as_slice())
                    .copied()
                    .filter(|_| stored_as_wide_integer(field)),
            );
        } else {
            for child in field.get_fields() {
                leaves(child, path, named, out);
            }
        }
        path.pop();
    }
    if named.is_empty() {
        return Special::None;
    }
    let mut wide = Vec::new();
    leaves(field, &mut Vec::new(), named, &mut wide);
    if wide.iter().any(Option::is_some) {
        Special::Wide(wide)
    } else {
        Special::None
    }
}

/// `ty` with the leaves that `wide` names as the type it names. The leaves of both are in the same order.
fn with_wide_integers(ty: LogicalType, wide: &mut impl Iterator<Item = Option<LogicalTypeId>>) -> LogicalType {
    let children = |ty: &LogicalType, wide: &mut _| -> Vec<(String, LogicalType)> {
        ty.struct_children()
            .iter()
            .map(|(name, child)| (name.clone(), with_wide_integers(child.clone(), &mut *wide)))
            .collect()
    };
    match ty.id() {
        LogicalTypeId::List => match ty.child_type() {
            Some(child) => LogicalType::list(with_wide_integers(child.clone(), &mut *wide)),
            None => ty,
        },
        LogicalTypeId::Map => match ty.child_type().map(|entry| children(entry, wide)).as_deref() {
            Some([(_, key), (_, value)]) => LogicalType::map(key.clone(), value.clone()),
            _ => ty,
        },
        LogicalTypeId::Struct => LogicalType::struct_type(children(&ty, wide)),
        _ => match wide.next().flatten() {
            Some(id) => LogicalType::new(id),
            None => ty,
        },
    }
}

/// Whether the leaf `field` holds strings annotated JSON.
fn is_json_leaf(field: &parquet::schema::types::Type) -> bool {
    field.is_primitive()
        && (field.get_basic_info().converted_type() == parquet::basic::ConvertedType::JSON
            || matches!(
                field.get_basic_info().logical_type_ref(),
                Some(parquet::basic::LogicalType::Json)
            ))
}

/// Whether `field` is a list of strings annotated JSON: a repeated JSON leaf, or a LIST of those (in two or three
/// levels).
fn is_json_list(field: &parquet::schema::types::Type) -> bool {
    use parquet::basic::Repetition;
    if field.is_primitive() {
        return field.get_basic_info().repetition() == Repetition::REPEATED && is_json_leaf(field);
    }
    let info = field.get_basic_info();
    let list = info.converted_type() == parquet::basic::ConvertedType::LIST
        || matches!(info.logical_type_ref(), Some(parquet::basic::LogicalType::List));
    let [repeated] = field.get_fields() else {
        return false;
    };
    if !list || repeated.get_basic_info().repetition() != Repetition::REPEATED {
        return false;
    }
    if repeated.is_primitive() {
        return is_json_leaf(repeated);
    }
    matches!(repeated.get_fields(), [element] if is_json_leaf(element))
}

// Ported from cpp-baseline/extension/parquet/parquet_reader.cpp (IsGeometryType) @ rust-port-baseline
fn special_columns(builder: &ParquetRecordBatchReaderBuilder<PrefetchFile>, geoparquet: bool) -> Result<Vec<Special>> {
    use parquet::basic::LogicalType as L;
    // `GeoParquetFileMetadata::TryRead`
    let geo_columns = match builder
        .metadata()
        .file_metadata()
        .key_value_metadata()
        .and_then(|kvs| kvs.iter().find(|kv| kv.key == "geo"))
        .and_then(|kv| kv.value.as_deref())
        .filter(|_| geoparquet)
    {
        Some(geo) => crate::execution::parquet_writer::geoparquet::try_read(geo)?,
        None => None,
    };
    let wide = named_wide_integers(builder.metadata());
    Ok(builder
        .parquet_schema()
        .root_schema()
        .get_fields()
        .iter()
        .map(|field| {
            if is_json_list(field) {
                return Special::Json(true);
            }
            if !field.is_primitive() {
                return match field.get_basic_info().logical_type_ref() {
                    Some(L::Variant(_)) => Special::Variant,
                    _ => wide_or_none(field, &wide),
                };
            }
            if is_json_leaf(field) {
                return Special::Json(false);
            }
            if field.get_physical_type() == parquet::basic::Type::BYTE_ARRAY {
                match field.get_basic_info().logical_type_ref() {
                    Some(L::Geometry(geometry)) => {
                        return Special::Geometry(geometry.crs.clone().unwrap_or_default());
                    }
                    Some(L::Geography(geography)) => {
                        return Special::Geometry(geography.crs.clone().unwrap_or_default());
                    }
                    _ => {}
                }
                // a GeoParquet column is a leaf at the root, named in the metadata
                if let Some((_, projjson)) = geo_columns
                    .as_ref()
                    .and_then(|columns| columns.iter().find(|(name, _)| name == field.name()))
                {
                    return Special::Geometry(projjson.clone());
                }
            }
            if field.get_physical_type() == parquet::basic::Type::INT96 {
                return Special::Int96;
            }
            match field.get_basic_info().logical_type_ref() {
                Some(L::Time(time)) if time.is_adjusted_to_u_t_c => Special::TimeUtc,
                Some(L::Unknown) => Special::Null,
                _ => wide_or_none(field, &wide),
            }
        })
        .collect())
}

/// The C++ baseline type of top-level column `index` of a file: INT96 by `int96_as`, the rest by [`logical_type`].
fn column_type(
    field: &Field,
    special: &[Special],
    index: usize,
    binary_as_string: bool,
    int96_as: Int96As,
) -> Result<LogicalType> {
    if special.get(index) == Some(&Special::TimeUtc) {
        return Ok(LogicalType::new(LogicalTypeId::TimeTz));
    }
    if special.get(index) == Some(&Special::Variant) {
        return Ok(LogicalType::new(LogicalTypeId::Variant));
    }
    if special.get(index) == Some(&Special::Null) {
        return Ok(LogicalType::SQLNULL);
    }
    // `ParquetReader::DeriveLogicalType`: `ConvertedType::JSON` is JSON
    if let Some(Special::Json(list)) = special.get(index) {
        let json = crate::function::json::json_type();
        return Ok(if *list { LogicalType::list(json) } else { json });
    }
    if let Some(Special::Geometry(crs)) = special.get(index) {
        // `CoordinateReferenceSystem::TryIdentify`: a CRS nothing can tell is none
        let crs = pintaildb_common::geometry_crs::try_identify(crs).ok().flatten();
        return Ok(LogicalType::geometry(crs));
    }
    if special.get(index) == Some(&Special::Int96) {
        return Ok(match int96_as {
            Int96As::Timestamp => LogicalType::TIMESTAMP,
            Int96As::TimestampNs => LogicalType::new(LogicalTypeId::TimestampNs),
            Int96As::Struct => LogicalType::struct_type(vec![
                ("date".to_string(), LogicalType::DATE),
                ("time".to_string(), LogicalType::new(LogicalTypeId::TimeNs)),
            ]),
        });
    }
    let ty = logical_type(field, binary_as_string)?;
    Ok(match special.get(index) {
        Some(Special::Wide(wide)) => with_wide_integers(ty, &mut wide.iter().copied()),
        _ => ty,
    })
}

/// The type the values of top-level column `index` are decoded as: its [`column_type`], with the strings of a JSON
/// column decoded as VARCHAR and then cast to JSON.
fn read_type(
    field: &Field,
    special: &[Special],
    index: usize,
    binary_as_string: bool,
    int96_as: Int96As,
) -> Result<LogicalType> {
    if special
        .get(index)
        .is_some_and(|special| matches!(special, Special::Json(_)))
    {
        return logical_type(field, binary_as_string);
    }
    column_type(field, special, index, binary_as_string, int96_as)
}

/// `ParseSchemaRecursive`: names that are the same but for case get `_1`, `_2`, ... appended.
pub fn deduplicate_names<'a>(names: impl IntoIterator<Item = &'a String>) -> Vec<String> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    names
        .into_iter()
        .map(|name| {
            let mut name = name.clone();
            while let Some(count) = counts.get_mut(&name.to_lowercase()) {
                *count += 1;
                name = format!("{name}_{count}");
            }
            counts.insert(name.to_lowercase(), 0);
            name
        })
        .collect()
}

/// The names and types of a file's columns.
pub fn file_schema(
    path: &str,
    binary_as_string: bool,
    int96_as: Int96As,
    geoparquet: bool,
) -> Result<(Vec<String>, Vec<LogicalType>)> {
    file_schema_of(&Footers::default(), path, binary_as_string, int96_as, geoparquet)
}

/// [`file_schema`] of a file whose footer `footers` keeps for the scan.
pub fn file_schema_of(
    footers: &Footers,
    path: &str,
    binary_as_string: bool,
    int96_as: Int96As,
    geoparquet: bool,
) -> Result<(Vec<String>, Vec<LogicalType>)> {
    let builder = footers.builder_on(&PrefetchFile::open(path)?, path)?;
    let int96 = special_columns(&builder, geoparquet)?;
    let schema = builder.schema();
    let names = deduplicate_names(schema.fields().iter().map(|f| f.name()));
    let types = schema
        .fields()
        .iter()
        .enumerate()
        .map(|(i, f)| column_type(f, &int96, i, binary_as_string, int96_as))
        .collect::<Result<_>>()?;
    Ok((names, types))
}

/// That the columns of `schema` map onto those of the file at `path` (`MultiFileColumnMapper`).
pub fn check_schema(
    path: &str,
    binary_as_string: bool,
    int96_as: Int96As,
    geoparquet: bool,
    columns: &[crate::execution::parquet_schema::SchemaColumn],
) -> Result<()> {
    let builder = open_builder(path)?;
    let int96 = special_columns(&builder, geoparquet)?;
    let schema = builder.schema();
    let fields: Vec<&Field> = schema.fields().iter().map(|f| f.as_ref()).collect();
    for column in columns {
        if let Some(index) = crate::execution::parquet_schema::find_column(&fields, column) {
            let file_type = column_type(schema.field(index), &int96, index, binary_as_string, int96_as)?;
            crate::execution::parquet_schema::build_transform(column, schema.field(index), &file_type)?;
        }
    }
    Ok(())
}

fn utf8(bytes: &[u8]) -> Result<Value> {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Ok(Value::varchar(text));
    }
    match UTF8_VALIDATION.with(std::cell::Cell::get) {
        Utf8Validation::Strict => Err(invalid(
            "Invalid string encoding found in Parquet file: value is not valid UTF8!",
        )),
        Utf8Validation::Replace => Ok(Value::varchar(super::csv::make_valid(bytes, '?'))),
        Utf8Validation::Ignore => Ok(Value::varchar(super::csv::remove_invalid(bytes))),
    }
}

/// The HUGEINT or UHUGEINT of these 128 bits.
fn wide_value(bits: i128, ty: &LogicalType) -> Result<Value> {
    let data = match ty.id() {
        LogicalTypeId::UHugeInt => ValueData::UInt128(bits as u128),
        _ => ValueData::Int128(bits),
    };
    Value::new(ty.clone(), data)
}

fn binary_value(bytes: &[u8], ty: &LogicalType) -> Result<Value> {
    match ty.id() {
        LogicalTypeId::Varchar => utf8(bytes),
        // months, days and milliseconds (`ParquetIntervalUtils`)
        LogicalTypeId::Interval if bytes.len() == 12 => {
            let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"));
            Ok(Value::interval(Interval {
                months: word(0) as i32,
                days: word(4) as i32,
                micros: i64::from(word(8)) * 1000,
            }))
        }
        LogicalTypeId::Uuid => {
            let raw = <[u8; 16]>::try_from(bytes).map_err(|_| invalid("A UUID in a Parquet file is not 16 bytes"))?;
            Ok(Value::uuid((u128::from_be_bytes(raw) ^ (1 << 127)) as i128))
        }
        // `ST_GeomFromWKB`: little endian ISO WKB, or the error that says why it isn't WKB
        LogicalTypeId::Geometry => Ok(Value::new(
            ty.clone(),
            ValueData::Bytes(pintaildb_common::geometry::from_wkb(bytes)?),
        )?),
        _ => Ok(Value::blob(bytes)),
    }
}

fn timestamp_value(value: i64, unit: &TimeUnit, ty: &LogicalType) -> Result<Value> {
    if ty.id() == LogicalTypeId::Struct && *unit == TimeUnit::Nanosecond {
        // `int96_as = 'struct'`: the day, and the nanoseconds into it
        const NANOS_PER_DAY: i64 = 86_400_000_000_000;
        let date = Value::date(Date(value.div_euclid(NANOS_PER_DAY) as i32));
        let time = Value::new(
            LogicalType::new(LogicalTypeId::TimeNs),
            ValueData::Int64(value.rem_euclid(NANOS_PER_DAY)),
        )?;
        return Ok(Value::struct_value(vec![
            ("date".to_string(), date),
            ("time".to_string(), time),
        ]));
    }
    if ty.id() == LogicalTypeId::TimestampNs
        || (ty.id() == LogicalTypeId::TimestampTzNs && *unit == TimeUnit::Nanosecond)
    {
        return Value::new(ty.clone(), ValueData::Int64(value));
    }
    // `ParquetTimestampMsToTimestamp` and the like: infinities are kept whatever the unit
    let infinite = value == i64::MAX || value == -i64::MAX;
    let micros = match unit {
        _ if infinite => Some(value),
        TimeUnit::Second => value.checked_mul(1_000_000),
        TimeUnit::Millisecond => value.checked_mul(1_000),
        TimeUnit::Microsecond => Some(value),
        TimeUnit::Nanosecond => Some(value.div_euclid(1_000)),
    }
    .ok_or_else(|| invalid("A timestamp in a Parquet file is out of range"))?;
    Ok(if ty.id() == LogicalTypeId::TimestampTz {
        Value::timestamp_tz(Timestamp(micros))
    } else {
        Value::timestamp(Timestamp(micros))
    })
}

/// A DECIMAL as the file stores it: like `ParquetDecimalUtils::ReadDecimalValue`, a value with more digits than the
/// column's precision is kept as it is, in the column's physical type.
fn decimal_value(unscaled: i128, ty: &LogicalType) -> Result<Value> {
    let (width, scale) = ty.decimal_properties().unwrap_or((38, 0));
    let ty = LogicalType::decimal(width, scale);
    let data = match ty.physical_type() {
        pintaildb_common::types::PhysicalType::Int16 => ValueData::Int16(unscaled as i16),
        pintaildb_common::types::PhysicalType::Int32 => ValueData::Int32(unscaled as i32),
        pintaildb_common::types::PhysicalType::Int64 => ValueData::Int64(unscaled as i64),
        _ => ValueData::Int128(unscaled),
    };
    Value::new(ty, data)
}

/// The value of `row` of `array`, as a `ty`.
/// The C++ baseline type of a field of a file, read as is.
pub(super) fn field_type(field: &Field) -> Result<LogicalType> {
    logical_type(field, false)
}

/// The value of `row` of `array`, as a `ty`.
pub(super) fn field_value(array: &dyn Array, row: usize, ty: &LogicalType) -> Result<Value> {
    array_value(array, row, ty)
}

fn array_value(array: &dyn Array, row: usize, ty: &LogicalType) -> Result<Value> {
    if array.is_null(row) || ty.id() == LogicalTypeId::SqlNull {
        return Ok(Value::null(ty.clone()));
    }
    if ty.id() == LogicalTypeId::Variant
        && let Some(group) = array.as_struct_opt()
    {
        return super::parquet_variant::read_row(group, row);
    }
    let list_items = |values: ArrayRef, child: &LogicalType| -> Result<Vec<Value>> {
        (0..values.len()).map(|i| array_value(&values, i, child)).collect()
    };
    Ok(match array.data_type() {
        DataType::Null => Value::null(ty.clone()),
        DataType::Boolean => Value::boolean(array.as_boolean().value(row)),
        DataType::Int8 => Value::tinyint(array.as_primitive::<adt::Int8Type>().value(row)),
        DataType::Int16 => Value::smallint(array.as_primitive::<adt::Int16Type>().value(row)),
        DataType::Int32 => Value::integer(array.as_primitive::<adt::Int32Type>().value(row)),
        DataType::Int64 => Value::bigint(array.as_primitive::<adt::Int64Type>().value(row)),
        DataType::UInt8 => Value::utinyint(array.as_primitive::<adt::UInt8Type>().value(row)),
        DataType::UInt16 => Value::usmallint(array.as_primitive::<adt::UInt16Type>().value(row)),
        DataType::UInt32 => Value::uinteger(array.as_primitive::<adt::UInt32Type>().value(row)),
        DataType::UInt64 => Value::ubigint(array.as_primitive::<adt::UInt64Type>().value(row)),
        DataType::Float16 => Value::float(array.as_primitive::<adt::Float16Type>().value(row).to_f32()),
        DataType::Float32 => Value::float(array.as_primitive::<adt::Float32Type>().value(row)),
        DataType::Float64 => Value::double(array.as_primitive::<adt::Float64Type>().value(row)),
        DataType::Utf8 => utf8(array.as_string::<i32>().value(row).as_bytes())?,
        DataType::LargeUtf8 => utf8(array.as_string::<i64>().value(row).as_bytes())?,
        DataType::Utf8View => utf8(array.as_string_view().value(row).as_bytes())?,
        DataType::Binary => binary_value(array.as_binary::<i32>().value(row), ty)?,
        DataType::LargeBinary => binary_value(array.as_binary::<i64>().value(row), ty)?,
        DataType::BinaryView => binary_value(array.as_binary_view().value(row), ty)?,
        DataType::FixedSizeBinary(16) if matches!(ty.id(), LogicalTypeId::HugeInt | LogicalTypeId::UHugeInt) => {
            let bytes = array.as_fixed_size_binary().value(row).try_into().unwrap_or_default();
            wide_value(i128::from_be_bytes(bytes), ty)?
        }
        DataType::FixedSizeBinary(_) => binary_value(array.as_fixed_size_binary().value(row), ty)?,
        DataType::Date32 => Value::date(Date(array.as_primitive::<adt::Date32Type>().value(row))),
        DataType::Date64 => {
            let millis = array.as_primitive::<adt::Date64Type>().value(row);
            Value::date(Date(millis.div_euclid(86_400_000) as i32))
        }
        DataType::Time32(TimeUnit::Second) => {
            let seconds = array.as_primitive::<adt::Time32SecondType>().value(row);
            check_time(i64::from(seconds), 86_400, ty)?;
            time_value(i64::from(seconds) * 1_000_000, ty)
        }
        DataType::Time32(_) => {
            let millis = array.as_primitive::<adt::Time32MillisecondType>().value(row);
            check_time(i64::from(millis), 86_400_000, ty)?;
            time_value(i64::from(millis) * 1_000, ty)
        }
        DataType::Time64(TimeUnit::Nanosecond) => {
            let nanos = array.as_primitive::<adt::Time64NanosecondType>().value(row);
            if ty.id() == LogicalTypeId::TimeNs {
                check_time(nanos, 86_400_000_000_000, ty)?;
                return Value::new(ty.clone(), ValueData::Int64(nanos));
            }
            check_time(nanos, 86_400_000_000_000, ty)?;
            time_value(nanos.div_euclid(1_000), ty)
        }
        DataType::Time64(_) => {
            let micros = array.as_primitive::<adt::Time64MicrosecondType>().value(row);
            check_time(micros, 86_400_000_000, ty)?;
            time_value(micros, ty)
        }
        DataType::Timestamp(unit, _) => {
            let raw = match unit {
                TimeUnit::Second => array.as_primitive::<adt::TimestampSecondType>().value(row),
                TimeUnit::Millisecond => array.as_primitive::<adt::TimestampMillisecondType>().value(row),
                TimeUnit::Microsecond => array.as_primitive::<adt::TimestampMicrosecondType>().value(row),
                TimeUnit::Nanosecond => array.as_primitive::<adt::TimestampNanosecondType>().value(row),
            };
            timestamp_value(raw, unit, ty)?
        }
        DataType::Interval(adt::IntervalUnit::YearMonth) => Value::interval(Interval {
            months: array.as_primitive::<adt::IntervalYearMonthType>().value(row),
            days: 0,
            micros: 0,
        }),
        DataType::Interval(adt::IntervalUnit::DayTime) => {
            let value = array.as_primitive::<adt::IntervalDayTimeType>().value(row);
            Value::interval(Interval {
                months: 0,
                days: value.days,
                micros: i64::from(value.milliseconds) * 1_000,
            })
        }
        DataType::Interval(adt::IntervalUnit::MonthDayNano) => {
            let value = array.as_primitive::<adt::IntervalMonthDayNanoType>().value(row);
            Value::interval(Interval {
                months: value.months,
                days: value.days,
                micros: value.nanoseconds / 1_000,
            })
        }
        DataType::Decimal32(..) => {
            decimal_value(i128::from(array.as_primitive::<adt::Decimal32Type>().value(row)), ty)?
        }
        DataType::Decimal64(..) => {
            decimal_value(i128::from(array.as_primitive::<adt::Decimal64Type>().value(row)), ty)?
        }
        DataType::Decimal128(..) if matches!(ty.id(), LogicalTypeId::HugeInt | LogicalTypeId::UHugeInt) => {
            let value = array.as_primitive::<adt::Decimal128Type>().value(row);
            // another program may have changed the column and kept the metadata
            if value < 0 && ty.id() == LogicalTypeId::UHugeInt {
                return Err(invalid(format!(
                    "The value {value} in a Parquet file is negative, but the file names its column as UHUGEINT"
                )));
            }
            wide_value(value, ty)?
        }
        DataType::Decimal128(..) => decimal_value(array.as_primitive::<adt::Decimal128Type>().value(row), ty)?,
        DataType::Decimal256(_, scale) => {
            let unscaled = array.as_primitive::<adt::Decimal256Type>().value(row).to_string();
            let number: f64 = unscaled
                .parse()
                .map_err(|_| invalid("A decimal in a Parquet file is not a number"))?;
            Value::double(number / 10f64.powi(i32::from(*scale)))
        }
        DataType::List(_) => {
            let child = ty.child_type().cloned().unwrap_or(LogicalType::SQLNULL);
            let items = list_items(array.as_list::<i32>().value(row), &child)?;
            Value::list(child, items)?
        }
        DataType::LargeList(_) => {
            let child = ty.child_type().cloned().unwrap_or(LogicalType::SQLNULL);
            let items = list_items(array.as_list::<i64>().value(row), &child)?;
            Value::list(child, items)?
        }
        DataType::FixedSizeList(..) => {
            let child = ty.child_type().cloned().unwrap_or(LogicalType::SQLNULL);
            let items = list_items(array.as_fixed_size_list().value(row), &child)?;
            Value::list(child, items)?
        }
        DataType::Struct(_) => {
            let parts = array.as_struct();
            let mut fields = Vec::with_capacity(parts.num_columns());
            for (column, (_, child)) in parts.columns().iter().zip(ty.struct_children()) {
                fields.push(array_value(column, row, child)?);
            }
            Value::new(ty.clone(), ValueData::Struct(fields))?
        }
        DataType::Map(..) => {
            let map = array.as_map();
            let entries = map.value(row);
            let entry = ty.child_type().cloned().unwrap_or(LogicalType::SQLNULL);
            let mut items = Vec::with_capacity(entries.len());
            for i in 0..entries.len() {
                let mut fields = Vec::with_capacity(2);
                for (column, (_, child)) in entries.columns().iter().zip(entry.struct_children()) {
                    fields.push(array_value(column, i, child)?);
                }
                items.push(Value::new(entry.clone(), ValueData::Struct(fields))?);
            }
            Value::new(ty.clone(), ValueData::List(items))?
        }
        DataType::Dictionary(..) => {
            let plain = arrow::compute::cast(array, ty_arrow_value(array.data_type()))
                .map_err(|e| invalid(format!("Could not read a dictionary in a Parquet file: {e}")))?;
            array_value(&plain, row, ty)?
        }
        other => return Err(unsupported(format!("the type {other}"))),
    })
}

fn ty_arrow_value(ty: &DataType) -> &DataType {
    match ty {
        DataType::Dictionary(_, value) => value,
        other => other,
    }
}

/// How far a scan got.
#[derive(Default)]
pub struct ParquetScanState {
    file: usize,
    reader: Option<ScanReader>,
    /// what `reader` holds of the memory limit as it reads a row group ([`read_charge`])
    memory: Option<crate::execution::temporary::Held>,
    /// for each column of the scan, the column of this file
    mapping: Vec<Option<usize>>,
    file_types: Vec<LogicalType>,
    /// with `schema`: how the values of each mapped column become those of the result
    transforms: Vec<Option<crate::execution::parquet_schema::Transform>>,
    row: i64,
    virtual_rows: crate::execution::multi_file::VirtualRows,
    /// where row groups or pages are skipped: the rows of the file the reader gives, in order
    row_map: Option<RowMap>,
    /// with `row_map`: the file row numbers of the batch being turned into a chunk
    batch_numbers: Option<Vector>,
    /// with a Top-N filter, which may rule out row groups as the scan goes: the row groups of the file not read yet
    pending_groups: Option<std::collections::VecDeque<usize>>,
    /// the file read a row group at a time, as it was opened
    opened: Option<OpenedFile>,
    /// the filters of the scan by the column they are on (`scan_filters`), once the first chunk is filtered
    filters: Option<Arc<ScanFilters>>,
    /// what prefetching has learned of the scan's row groups
    prefetch: ScanPrefetch,
    /// the row group being read, while prefetching
    row_group: Option<RowGroupRead>,
    /// what [`open_file`] found of the row group it made a reader of
    group_info: Option<GroupInfo>,
    /// the read-ahead of the scan, once it was asked for (`MultiFileGlobalState::read_ahead`)
    read_ahead: Option<Option<Arc<ReadAheadScan>>>,
    /// with read-ahead: the job being decoded
    job: Option<Box<ScanJob>>,
    /// with read-ahead: the batch index of the next job
    batch: usize,
    /// the columns of the file read as INT96, which are read from their raw values
    int96: Option<int96::Int96Columns>,
    /// by virtual column of the scan, whether something reads it ([`PhysicalParquetScan::virtual_needed`])
    virtual_needed: Option<Vec<bool>>,
    /// which of the scan's own columns the filter, the pushed fields or the output read ([`PhysicalParquetScan::own_needed`])
    own_needed: Option<Vec<bool>>,
    /// the scan's filter as it reads a chunk [`batch_chunk`] made compact, where it is
    chunk_filter: Option<crate::planner::expression::BoundExpr>,
    /// by column of the scan, the dictionary its last batch was read with
    dictionaries: Vec<Option<super::parquet_typed::ScannedDictionary>>,
    /// by column of the scan, the constant it is in every chunk of the file, once made: a column of the file
    /// nothing reads, the default of one it lacks. Copying one shares its buffers, where making one for each chunk
    /// took a tenth of a scan that reads a few columns.
    constants: Vec<Option<Vector>>,
}

/// `ParquetPrefetchMetrics` and `PrefetchCostModelState` of a scan: what the row groups filtered so far say of
/// the filters, and what the reads say of the gap worth reading through.
#[derive(Debug, Default)]
struct ScanPrefetch {
    /// `prefetch_mode` was turned off: a row group's page offsets were wrong
    off: bool,
    /// the row groups the filters ran on
    row_groups_executed: usize,
    /// those of them with a row that passed
    row_groups_with_matches: usize,
    /// `filter_eliminated_all_rows`: by filter, whether it once left no row of a chunk
    eliminated: Vec<bool>,
    cost_model: prefetch::CostModel,
}

/// A row group being read while prefetching: how, and what its filters did (`ParquetLoggerPrefetchMetrics`).
#[derive(Debug)]
struct RowGroupRead {
    group: usize,
    strategy: Option<prefetch::Strategy>,
    /// the columns read together, by read head
    groups: Vec<Vec<String>>,
    gap: u64,
    /// `filter_ran`
    filter_ran: bool,
    /// `had_match`
    had_match: bool,
    /// `filters_used`: by filter, whether it ran on a chunk
    filters_used: Vec<bool>,
}

/// What [`open_file`] found of the one row group it made a reader of.
struct GroupInfo {
    group: usize,
    metadata: Arc<ParquetMetaData>,
    /// for each column of the scan, its column in the file
    roots: Vec<Option<usize>>,
    /// the columns of the file read
    read_roots: Option<Vec<usize>>,
    /// statistics ruled the row group out
    skipped: bool,
    /// the rows of it the page index keeps, where it leaves some out
    ranges: Option<Vec<page_index::RowRange>>,
}

/// What [`PhysicalParquetScan::register_row_group`] registered of a row group: how many of its read heads are
/// fetched ahead, and the filters and row group it is probed with first.
struct Registered {
    fetch: usize,
    probe: Option<(Arc<ScanFilters>, usize)>,
}

/// The filters of a scan (`ParquetReaderScanState::scan_filters`): the conjuncts on one column each, by that
/// column in order, and the others.
#[derive(Debug)]
struct ScanFilters {
    columns: Vec<(usize, Vec<crate::planner::expression::BoundExpr>)>,
    rest: Vec<crate::planner::expression::BoundExpr>,
}

impl ScanFilters {
    /// The filters of `filter`, by the scan's columns; with `chunk`, the own columns a compact chunk has
    /// ([`batch_chunk`]), the expressions read the columns where that chunk has them.
    fn new(filter: &crate::planner::expression::BoundExpr, chunk: Option<&[bool]>) -> Self {
        use crate::planner::expression::{BoundExpr, BoundExprKind};
        fn conjuncts(expr: &BoundExpr, out: &mut Vec<BoundExpr>) {
            match &expr.kind {
                BoundExprKind::Conjunction { and: true, children } => children.iter().for_each(|c| conjuncts(c, out)),
                _ => out.push(expr.clone()),
            }
        }
        let mut all = Vec::new();
        conjuncts(filter, &mut all);
        let mut columns: Vec<(usize, Vec<BoundExpr>)> = Vec::new();
        let mut rest = Vec::new();
        for conjunct in all {
            let mut referenced = Vec::new();
            page_index::referenced(&conjunct, &mut referenced);
            referenced.sort_unstable();
            referenced.dedup();
            let [column] = referenced.as_slice() else {
                rest.push(conjunct);
                continue;
            };
            match columns.iter_mut().find(|(c, _)| c == column) {
                Some((_, exprs)) => exprs.push(conjunct),
                None => columns.push((*column, vec![conjunct])),
            }
        }
        // `TableFilterSet`: by column
        columns.sort_by_key(|(column, _)| *column);
        if let Some(needed) = chunk {
            // the positions of a compact chunk keep the order of the columns: the filters stay in theirs
            for expr in columns.iter_mut().flat_map(|(_, exprs)| exprs).chain(&mut rest) {
                to_compact(expr, needed);
            }
        }
        Self { columns, rest }
    }

    /// `EvaluateFilters`: slices `chunk` to the rows that pass, the filters of a column at a time, until none is
    /// left; `read` notes which filters ran and whether a row passed, and `eliminated` which left none.
    /// `native` is what the native reader's filters did, where it ran some: those are not run again.
    fn apply(
        &self,
        chunk: &mut DataChunk,
        read: Option<&mut RowGroupRead>,
        eliminated: &mut Vec<bool>,
        native: Option<&native::NativeFiltered>,
    ) -> Result<usize> {
        if eliminated.len() != self.columns.len() {
            eliminated.resize(self.columns.len(), false);
        }
        let mut used = vec![false; self.columns.len()];
        if let Some(native) = native {
            for &at in &native.ran {
                used[at] = true;
            }
            if let Some(at) = native.emptied_by {
                eliminated[at] = true;
            }
        }
        for (at, (_, exprs)) in self.columns.iter().enumerate() {
            if chunk.is_empty() {
                break;
            }
            if native.is_some_and(|native| native.ran.contains(&at)) {
                continue;
            }
            for expr in exprs {
                Self::select(expr, chunk)?;
                if chunk.is_empty() {
                    break;
                }
            }
            used[at] = true;
            if chunk.is_empty() {
                eliminated[at] = true;
            }
        }
        // only filters on a column are the scan's (`TableFilterSet`)
        if let Some(read) = read
            && !self.columns.is_empty()
        {
            read.filters_used.resize(self.columns.len(), false);
            for (to, used) in read.filters_used.iter_mut().zip(used) {
                *to |= used;
            }
            read.filter_ran = true;
            read.had_match |= !chunk.is_empty();
        }
        for expr in &self.rest {
            if chunk.is_empty() {
                break;
            }
            Self::select(expr, chunk)?;
        }
        Ok(chunk.len())
    }

    fn select(expr: &crate::planner::expression::BoundExpr, chunk: &mut DataChunk) -> Result<()> {
        let (sel, matched) = crate::execution::expression_executor::select(expr, chunk)?;
        if matched != chunk.len() {
            chunk.slice(&sel, matched);
        }
        Ok(())
    }
}

/// What opening a file read: the reader of the file and what its row groups' readers are made of.
#[derive(Clone)]
struct OpenedFile {
    file: usize,
    input: PrefetchFile,
    /// the types of the file's columns
    schema: arrow::datatypes::SchemaRef,
    special: Vec<Special>,
    reader: Option<parquet::arrow::arrow_reader::ArrowReaderMetadata>,
    /// where read-ahead opened the file: counted against the open file budget while its jobs hold it
    /// (`read_ahead_open_file`)
    open: Option<Arc<crate::execution::scan_read_ahead::OpenFile>>,
}

/// The rows of a file a reader gives, as runs of consecutive file row numbers.
#[derive(Debug, Default)]
struct RowMap {
    runs: Vec<(u64, u64)>,
    at: usize,
    offset: u64,
}

impl RowMap {
    /// The file row numbers of the next `count` rows.
    fn take(&mut self, count: usize) -> Vector {
        let mut numbers = Vector::new(LogicalType::BIGINT, count);
        let data = numbers.data_mut::<i64>();
        let mut filled = 0;
        while filled < count {
            let Some(&(start, length)) = self.runs.get(self.at) else {
                break;
            };
            let n = ((length - self.offset) as usize).min(count - filled);
            for (i, slot) in data[filled..filled + n].iter_mut().enumerate() {
                *slot = (start + self.offset) as i64 + i as i64;
            }
            filled += n;
            self.offset += n as u64;
            if self.offset == length {
                self.at += 1;
                self.offset = 0;
            }
        }
        numbers
    }

    /// Passes over the next `count` rows, as [`Self::take`] does without their numbers.
    fn skip(&mut self, mut count: usize) {
        while count > 0 {
            let Some(&(_, length)) = self.runs.get(self.at) else {
                break;
            };
            let n = ((length - self.offset) as usize).min(count);
            count -= n;
            self.offset += n as u64;
            if self.offset == length {
                self.at += 1;
                self.offset = 0;
            }
        }
    }
}

/// What a scan reads a file with: the crate's Arrow reader, or PintailDB's own decoder (`docs/PARQUET_DECODER.md`).
enum ScanReader {
    Arrow(ParquetRecordBatchReader),
    Native(Box<native::NativeReader>),
}

/// A batch of rows a [`ScanReader`] read.
enum ScanBatch {
    Arrow(RecordBatch),
    Native(native::NativeBatch),
    /// the totals of a row group by group, for the aggregate above ([`ParquetScanData::aggregate`])
    Totals(native::RowGroupTotals),
}

impl ScanBatch {
    fn num_rows(&self) -> usize {
        match self {
            ScanBatch::Arrow(batch) => batch.num_rows(),
            ScanBatch::Native(batch) => batch.rows,
            ScanBatch::Totals(totals) => totals.rows.len(),
        }
    }

    /// Whether the native reader read past the batch by its row numbers: it has no rows.
    fn read_past(&self) -> bool {
        matches!(self, ScanBatch::Native(batch) if batch.read_past())
    }

    /// What the native reader's filters did to the batch, where it ran some.
    fn native_filtered(&self) -> Option<&native::NativeFiltered> {
        match self {
            ScanBatch::Native(batch) => batch.filtered.as_ref(),
            _ => None,
        }
    }
}

impl Iterator for ScanReader {
    type Item = std::result::Result<ScanBatch, arrow::error::ArrowError>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            ScanReader::Arrow(reader) => reader.next().map(|batch| batch.map(ScanBatch::Arrow)),
            ScanReader::Native(reader) => reader.next().map(|output| {
                output.map(|output| match output {
                    native::NativeOutput::Rows(batch) => ScanBatch::Native(batch),
                    native::NativeOutput::Totals(totals) => ScanBatch::Totals(totals),
                })
            }),
        }
    }
}

impl std::fmt::Debug for ParquetScanState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParquetScanState").field("file", &self.file).finish()
    }
}

/// The row groups of the file whose statistics do not rule out every row of them, and how many there are; `None`
/// where all of them are read (`ParquetReader::PrepareRowGroupBuffer`).
fn row_groups_to_scan(
    scan: &ParquetScanData,
    filter: Option<&crate::planner::expression::BoundExpr>,
    metadata: &ParquetMetaData,
    input: &PrefetchFile,
    path: &str,
    only: Option<usize>,
    gap: u64,
) -> Option<Vec<usize>> {
    // the join filters whose build side is done (`DynamicFilter` of a join), which `prune` leaves out as they have no
    // keys when the scan is planned: checked apart, by the bounds of the row group alone
    let joins: Vec<&crate::planner::expression::BoundExpr> = scan
        .filters
        .iter()
        .filter(|f| {
            matches!(&f.kind, crate::planner::expression::BoundExprKind::JoinFilter { filter, .. } if filter.is_active())
        })
        .collect();
    if filter.is_none() && joins.is_empty() {
        return None;
    }
    // the rows of each row group are numbered from where it starts in the file (`RowMap` keeps those numbers when
    // row groups are skipped), so a filter on the row numbers rules out the row groups outside the rows it keeps:
    // the rows a semi join of a Top-N's late materialization fetches (`ParquetReader` with a `file_row_number` filter)
    let starts: Vec<u64> = metadata
        .row_groups()
        .iter()
        .scan(0u64, |start, group| {
            let at = *start;
            *start += group.num_rows().max(0) as u64;
            Some(at)
        })
        .collect();
    let top = TopLeaves::of(metadata);
    let leaves: Vec<Option<usize>> = (0..scan.names.len())
        .map(|column| statistics_leaf(scan, metadata, &top, column, path))
        .collect();
    let element_leaves: Vec<Option<(usize, LogicalType)>> = (0..scan.names.len())
        .map(|column| element_leaf(scan, metadata, column, path))
        .collect();
    // whether the statistics of the row group leave rows of it that may pass
    let statistics_keep = |index: &usize, group: &parquet::file::metadata::RowGroupMetaData| -> bool {
        // `ColumnReader::Stats` of a VARIANT column in the row group, which the paths of it filtered on have
        // bounds by; each worked out once
        let variant_stats = std::cell::RefCell::new(HashMap::new());
        let variant = |column: usize| -> Option<crate::catalog::ColumnStatistics> {
            let is_variant = scan
                .types
                .get(column)
                .is_some_and(|ty| ty.id() == LogicalTypeId::Variant)
                && column < scan.names.len()
                && scan.schema.is_none()
                && !scan
                    .hive_overrides
                    .iter()
                    .any(|(_, key)| key.eq_ignore_ascii_case(&scan.names[column]));
            if !is_variant {
                return None;
            }
            variant_stats
                .borrow_mut()
                .entry(column)
                .or_insert_with(|| variant_stats::variant_statistics(metadata, &scan.names[column], Some(*index)))
                .clone()
        };
        let zone = |at: usize| -> Option<crate::catalog::ColumnZone> {
            if scan.is_file_row_number(at) {
                let rows = group.num_rows().max(0) as u64;
                if rows == 0 {
                    return None;
                }
                let first = starts[*index];
                return Some(crate::catalog::ColumnZone {
                    min: Some(Value::bigint(first as i64)),
                    max: Some(Value::bigint((first + rows - 1) as i64)),
                    ..Default::default()
                });
            }
            if let Some((leaf, element)) = element_leaves.get(at).and_then(Option::as_ref) {
                // `TransformColumnStatistics` of a LIST or MAP: unknown validity, the elements' statistics
                let elements = group_zone(metadata, group, *leaf, element, scan.page_pruning.can_have_nan)?;
                return (!elements.unknown).then(|| crate::catalog::ColumnZone {
                    has_null: true,
                    elements: Some(Box::new(elements)),
                    ..Default::default()
                });
            }
            if let Some(leaf) = leaves.get(at) {
                let zone = group_zone(
                    metadata,
                    group,
                    (*leaf)?,
                    &scan.types[at],
                    scan.page_pruning.can_have_nan,
                )?;
                return (!zone.unknown).then_some(zone);
            }
            // `RowGroupColumnReader`: the statistics of `file_row_group_number` are the row group's number
            let value = match scan.virtual_column_at(at) {
                Some(crate::execution::multi_file::VirtualColumn::FileRowGroupNumber) => Value::ubigint(*index as u64),
                _ => scan.known_value(at, path)?,
            };
            Some(crate::catalog::ColumnZone {
                has_null: value.is_null(),
                min: (!value.is_null()).then(|| value.clone()),
                max: (!value.is_null()).then_some(value),
                unknown: false,
                ..Default::default()
            })
        };
        if joins
            .iter()
            .any(|join| crate::execution::zone_map::never_true(&zone, join))
        {
            return false;
        }
        let Some(filter) = filter else {
            return true;
        };
        // a filter on one floating point column that may hold NaN: its bounds and NaN are ruled out apart
        let floats_ruled_out = page_index::column_filters(filter).into_iter().any(|(column, exprs)| {
            let Some(Some(leaf)) = leaves.get(column) else {
                return false;
            };
            let Some((bounds, nans)) = float_domains(
                metadata,
                group,
                *leaf,
                &scan.types[column],
                scan.page_pruning.can_have_nan,
            ) else {
                return false;
            };
            let ruled_out = |zone: &crate::catalog::ColumnZone| {
                let zone_of = |at: usize| (at == column).then(|| zone.clone());
                exprs
                    .iter()
                    .any(|expr| crate::execution::zone_map::never_true(&zone_of, expr))
            };
            ruled_out(&bounds) && ruled_out(&nans)
        });
        !floats_ruled_out && !crate::execution::zone_map::never_true_with_variants(&zone, &variant, filter)
    };
    let blooms = BloomChecks {
        scan,
        metadata,
        leaves: &leaves,
        elements: &element_leaves,
        file: input,
        normalized: normalized_interval_blooms(metadata),
        verdicts: scan.footers.blooms(path),
        gap,
        statistics_keep: &|index| statistics_keep(&index, metadata.row_group(index)),
    };
    let selected = metadata
        .row_groups()
        .iter()
        .enumerate()
        .filter(|(index, _)| only.is_none_or(|only| *index == only))
        .filter(|(index, group)| {
            statistics_keep(index, group) && !filter.is_some_and(|filter| bloom_rules_out(&blooms, group, filter))
        })
        .map(|(at, _)| at)
        .collect();
    Some(selected)
}

/// What a scan reads of a file: the row groups, and of each the rows its page index leaves (`None`: all of them).
struct FilePlan {
    groups: Vec<(usize, Option<Vec<page_index::RowRange>>)>,
    /// `ParquetReader` events of the `PhysicalOperator` log: the event, the row group, and the rows its pages skip
    events: Vec<(&'static str, usize, Option<u64>)>,
}

/// The row groups of the file at `path` the scan reads, and the rows of them (`PrepareRowGroupBuffer` and
/// `PreparePageIndex` for each row group). `read_leaves` are the leaves the scan reads.
fn plan_file(
    scan: &ParquetScanData,
    filter: Option<&crate::planner::expression::BoundExpr>,
    metadata: &ParquetMetaData,
    input: &PrefetchFile,
    path: &str,
    read_leaves: &[usize],
    only: Option<usize>,
) -> Result<FilePlan> {
    // the accepted column gap the page index is read with: as pinned, or as the reader has it now
    let gap = scan.prefetch.column_gap.unwrap_or_else(|| input.heads.lock().gap());
    let count = metadata.num_row_groups();
    let selected = row_groups_to_scan(scan, filter, metadata, input, path, only, gap);
    let mut plan = FilePlan {
        groups: Vec::new(),
        events: Vec::new(),
    };
    let page_filter = filter.filter(|_| selected.is_some() && scan.page_pruning.use_page_index);
    let columns = page_filter.map(|filter| page_index::PageIndexColumns::new(scan, metadata, path, filter));
    for group in (0..count).filter(|group| only.is_none_or(|only| only == *group)) {
        if selected.as_ref().is_some_and(|selected| !selected.contains(&group)) {
            plan.events.push(("SkipRowGroup", group, None));
            continue;
        }
        let mut ranges = None;
        if let (Some(filter), Some(columns)) = (page_filter, &columns) {
            let row_group = metadata.row_group(group);
            ranges = page_index::row_ranges(
                scan,
                columns,
                metadata,
                row_group,
                filter,
                input,
                path,
                gap,
                read_leaves,
            )?;
            if let Some(ranges) = &ranges {
                let kept: u64 = ranges.iter().map(|r| r.end - r.begin).sum();
                plan.events
                    .push(("SkipPages", group, Some(row_group.num_rows().max(0) as u64 - kept)));
            }
        }
        if ranges.as_ref().is_some_and(Vec::is_empty) {
            plan.events.push(("SkipRowGroup", group, None));
            continue;
        }
        plan.events.push(("ReadRowGroup", group, None));
        plan.groups.push((group, ranges));
    }
    Ok(plan)
}

/// What the bloom filters of a file are checked with.
struct BloomChecks<'a> {
    scan: &'a ParquetScanData,
    metadata: &'a ParquetMetaData,
    /// by scan column, the leaf of its statistics, and the leaf and type of its elements
    leaves: &'a [Option<usize>],
    elements: &'a [Option<(usize, LogicalType)>],
    file: &'a PrefetchFile,
    normalized: bool,
    /// what the bloom filters read for the query said
    verdicts: BloomVerdicts,
    /// the accepted column gap
    gap: u64,
    /// whether the statistics of a row group leave it to be read
    statistics_keep: &'a dyn Fn(usize) -> bool,
}

impl BloomChecks<'_> {
    /// Whether the bloom filter of `chunk`, of leaf `leaf`, rules out every one of `values`. The first check of a
    /// column plans the reads of its filters: of the row groups the statistics leave, but those where `always` says
    /// that every row passes.
    fn exclude(
        &self,
        chunk: &parquet::file::metadata::ColumnChunkMetaData,
        leaf: usize,
        ty: &LogicalType,
        values: &[Value],
        always: &dyn Fn(&parquet::file::metadata::RowGroupMetaData) -> bool,
    ) -> bool {
        let (hashes, offset) = match bloom_probe(chunk, ty, values, self.normalized) {
            Ok(Some(probe)) => probe,
            Ok(None) | Err(_) => return false,
        };
        if hashes.is_empty() {
            return true;
        }
        let key = (offset, hashes);
        if let Some(verdict) = self.verdicts.lock().get(&key) {
            return *verdict;
        }
        if !self.scan.prefetch.disabled {
            self.file
                .plan_blooms(leaf, self.gap, &self.scan.prefetch.read_ahead, || {
                    let groups = self.metadata.row_groups().iter().enumerate();
                    groups
                        .filter_map(|(index, group)| {
                            let chunk = group.columns().get(leaf)?;
                            let offset = u64::try_from(chunk.bloom_filter_offset()?).ok()?;
                            let len = u64::try_from(chunk.bloom_filter_length()?).ok()?;
                            ((self.statistics_keep)(index) && !always(group)).then_some((offset, len))
                        })
                        .collect()
                });
        }
        let length = chunk.bloom_filter_length().map(i64::from);
        let Some(filter) = read_bloom_filter(self.file, offset, length) else {
            return false;
        };
        let verdict = key.1.iter().all(|hash| !filter.contains(*hash));
        let mut verdicts = self.verdicts.lock();
        // a bound on what is kept, past which the profiler reads the filters again
        if verdicts.len() < 1 << 16 {
            verdicts.insert(key, verdict);
        }
        verdict
    }
}

/// Whether the bloom filters of the row group rule out every row `expr` is true for: an equality of a column and
/// a constant, or conjunctions of those (`ParquetReader::CheckBloomFilters`).
fn bloom_rules_out(
    blooms: &BloomChecks<'_>,
    group: &parquet::file::metadata::RowGroupMetaData,
    expr: &crate::planner::expression::BoundExpr,
) -> bool {
    let BloomChecks {
        scan,
        metadata,
        leaves,
        elements,
        normalized,
        ..
    } = *blooms;
    use crate::planner::expression::BoundExprKind as E;
    match &expr.kind {
        E::Conjunction { and: true, children } => {
            // the filters are checked by the columns they are on, in order: once one rules the row group out the
            // bloom filters of the others are not read
            fn first_column(expr: &crate::planner::expression::BoundExpr) -> usize {
                match expr.kind {
                    E::Reference(at) => at,
                    _ => expr
                        .children()
                        .into_iter()
                        .map(first_column)
                        .min()
                        .unwrap_or(usize::MAX),
                }
            }
            let mut ordered: Vec<&crate::planner::expression::BoundExpr> = children.iter().collect();
            ordered.sort_by_key(|child| first_column(child));
            if ordered.iter().any(|child| bloom_rules_out(blooms, group, child)) {
                return true;
            }
            // `x >= c AND x <= c` is `x = c` (what `FilterCombiner` makes of it)
            use pintaildb_parser::ast::ComparisonOp as C;
            fn bound(expr: &crate::planner::expression::BoundExpr, wanted: C) -> Option<(usize, Value)> {
                match &expr.kind {
                    E::Comparison { op, left, right } if *op == wanted => match (&left.kind, &right.kind) {
                        (E::Reference(column), E::Constant(value)) => Some((*column, value.clone())),
                        _ => None,
                    },
                    _ => None,
                }
            }
            children
                .iter()
                .filter_map(|c| bound(c, C::GreaterThanOrEqual))
                .any(|(column, low)| {
                    let matched = children
                        .iter()
                        .filter_map(|c| bound(c, C::LessThanOrEqual))
                        .any(|(other, high)| other == column && high == low);
                    let ty = scan.types.get(column).cloned().unwrap_or(LogicalType::SQLNULL);
                    let equal = crate::planner::expression::BoundExpr::new(
                        E::Comparison {
                            op: C::Equal,
                            left: Box::new(crate::planner::expression::BoundExpr::new(E::Reference(column), ty)),
                            right: Box::new(crate::planner::expression::BoundExpr::constant(low)),
                        },
                        LogicalType::BOOLEAN,
                    );
                    matched && bloom_rules_out(blooms, group, &equal)
                })
        }
        E::Conjunction { and: false, children } => children.iter().all(|child| bloom_rules_out(blooms, group, child)),
        // `x BETWEEN c AND c` is `x = c` (or never true, with an exclusive bound)
        E::Between {
            input, lower, upper, ..
        } => match (&input.kind, &lower.kind, &upper.kind) {
            (E::Reference(_), E::Constant(low), E::Constant(high)) if low == high => {
                let equal = crate::planner::expression::BoundExpr::new(
                    E::Comparison {
                        op: pintaildb_parser::ast::ComparisonOp::Equal,
                        left: input.clone(),
                        right: lower.clone(),
                    },
                    LogicalType::BOOLEAN,
                );
                bloom_rules_out(blooms, group, &equal)
            }
            _ => false,
        },
        // NULL is never in a bloom filter, and `IS NOT DISTINCT FROM` a value that isn't NULL is `=` it
        E::Comparison {
            op: pintaildb_parser::ast::ComparisonOp::Equal | pintaildb_parser::ast::ComparisonOp::NotDistinctFrom,
            left,
            right,
        } => {
            let (target, value) = match (&left.kind, &right.kind) {
                (_, E::Constant(value)) => (left.as_ref(), value),
                (E::Constant(value), _) => (right.as_ref(), value),
                _ => return false,
            };
            let nested;
            let (leaf, ty) = match bloom_target(scan, leaves, elements, target, normalized) {
                Some(found) => found,
                None => match nested_bloom_target(scan, metadata, target, normalized) {
                    Some((leaf, ty)) => {
                        nested = ty;
                        (leaf, &nested)
                    }
                    None => return false,
                },
            };
            let Some(value) = try_cast_value(value, ty).filter(|v| !v.is_null()) else {
                return false;
            };
            // the statistics say the filter is always true: there is nothing for the bloom filter to rule out
            let always = |group: &parquet::file::metadata::RowGroupMetaData| match target.kind {
                E::Reference(column) => always_equal(scan, metadata, group, leaf, column, std::slice::from_ref(&value)),
                _ => false,
            };
            !always(group) && blooms.exclude(group.column(leaf), leaf, ty, std::slice::from_ref(&value), &always)
        }
        // an IN list is ruled out where every value of it that isn't NULL is
        E::Operator {
            op: crate::planner::expression::BoundOperator::In,
            children,
        } if children.len() > 1 => {
            let nested;
            let (leaf, ty) = match bloom_target(scan, leaves, elements, &children[0], normalized) {
                Some(found) => found,
                None => match nested_bloom_target(scan, metadata, &children[0], normalized) {
                    Some((leaf, ty)) => {
                        nested = ty;
                        (leaf, &nested)
                    }
                    None => return false,
                },
            };
            let mut values = Vec::with_capacity(children.len() - 1);
            for child in &children[1..] {
                let E::Constant(value) = &child.kind else {
                    return false;
                };
                if value.is_null() {
                    continue;
                }
                let Some(value) = try_cast_value(value, ty).filter(|v| !v.is_null()) else {
                    return false;
                };
                values.push(value);
            }
            let always = |group: &parquet::file::metadata::RowGroupMetaData| match children[0].kind {
                E::Reference(column) => always_equal(scan, metadata, group, leaf, column, &values),
                _ => false,
            };
            !always(group) && blooms.exclude(group.column(leaf), leaf, ty, &values, &always)
        }
        _ => false,
    }
}

/// `FILTER_ALWAYS_TRUE` of an equality to one of `values`: every row of the row group holds the one value its
/// statistics allow, which is one of them.
fn always_equal(
    scan: &ParquetScanData,
    metadata: &ParquetMetaData,
    group: &parquet::file::metadata::RowGroupMetaData,
    leaf: usize,
    column: usize,
    values: &[Value],
) -> bool {
    let Some(ty) = scan.types.get(column) else {
        return false;
    };
    let Some(zone) = group_zone(metadata, group, leaf, ty, scan.page_pruning.can_have_nan) else {
        return false;
    };
    let equal = |a: &Value, b: &Value| {
        crate::optimizer::statistics::compare_values(pintaildb_parser::ast::ComparisonOp::Equal, a, b) == Some(true)
    };
    match (&zone.min, &zone.max) {
        (Some(min), Some(max)) if !zone.has_null && !zone.unknown && equal(min, max) => {
            values.iter().any(|value| equal(min, value))
        }
        _ => false,
    }
}

/// `IsBloomFilterColumn` and `TryGetNestedBloomFilterLeaf`: the leaf whose bloom filter `target` can be probed in,
/// and the type of its values. A column, an element of a LIST column, a value of a MAP column, or the
/// `normalized_interval` of an INTERVAL column of a file that hashes normalized intervals.
fn bloom_target<'a>(
    scan: &'a ParquetScanData,
    leaves: &[Option<usize>],
    elements: &'a [Option<(usize, LogicalType)>],
    target: &crate::planner::expression::BoundExpr,
    normalized: bool,
) -> Option<(usize, &'a LogicalType)> {
    use crate::planner::expression::BoundExprKind as E;
    match &target.kind {
        E::Reference(column) => Some(((*leaves.get(*column)?)?, scan.types.get(*column)?)),
        E::Function { function, children, .. } if children.len() == 1 && function.name == "normalized_interval" => {
            let (leaf, ty) = bloom_target(scan, leaves, elements, &children[0], normalized)?;
            (normalized && ty.id() == LogicalTypeId::Interval).then_some((leaf, ty))
        }
        E::Function { function, children, .. } if children.len() == 2 => {
            let E::Reference(column) = children[0].kind else {
                return None;
            };
            let extract = match scan.types.get(column)?.id() {
                LogicalTypeId::List => matches!(function.name.as_str(), "list_extract" | "array_extract"),
                LogicalTypeId::Map => matches!(function.name.as_str(), "map_extract_value" | "array_extract"),
                _ => false,
            };
            match elements.get(column) {
                Some(Some((leaf, element))) if extract => Some((*leaf, element)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// [`bloom_target`] through nested columns (`TryGetNestedBloomFilterLeaf`): fields of STRUCTs, elements of LISTs
/// and values of MAPs, however deep, down to a leaf of the file. Its type is the one the leaf stores.
fn nested_bloom_target(
    scan: &ParquetScanData,
    metadata: &ParquetMetaData,
    target: &crate::planner::expression::BoundExpr,
    normalized: bool,
) -> Option<(usize, LogicalType)> {
    use crate::planner::expression::BoundExprKind as E;
    use parquet::schema::types::Type as Node;
    fn resolve<'a>(
        scan: &ParquetScanData,
        root: &'a Node,
        expr: &crate::planner::expression::BoundExpr,
        path: &mut Vec<String>,
        normalized: bool,
    ) -> Option<(&'a Node, LogicalType)> {
        match &expr.kind {
            E::Reference(column) => {
                let name = scan.names.get(*column)?;
                if scan.schema.is_some()
                    || scan
                        .hive_overrides
                        .iter()
                        .any(|(_, key)| key.eq_ignore_ascii_case(name))
                {
                    return None;
                }
                let node = root.get_fields().iter().find(|f| f.name().eq_ignore_ascii_case(name))?;
                path.push(node.name().to_string());
                Some((node.as_ref(), scan.types.get(*column)?.clone()))
            }
            E::Function { function, children, .. } if !children.is_empty() => {
                let (node, ty) = resolve(scan, root, &children[0], path, normalized)?;
                let name = function.name.as_str();
                if name == "normalized_interval" && children.len() == 1 {
                    return (normalized && ty.id() == LogicalTypeId::Interval).then_some((node, ty));
                }
                // a field of a column only the reader makes nested (an INT96 read as a STRUCT, say) has no leaf
                if node.is_primitive() {
                    return None;
                }
                let single = |node: &'a Node| -> Option<&'a Node> {
                    match node.get_fields() {
                        [one] => Some(one.as_ref()),
                        _ => None,
                    }
                };
                match ty.id() {
                    LogicalTypeId::List if matches!(name, "list_extract" | "array_extract") && children.len() == 2 => {
                        // LIST: a repeated group of the element, or (two-level lists) the repeated element itself
                        let repeated = single(node)?;
                        path.push(repeated.name().to_string());
                        let element = if repeated.is_group() && repeated.get_fields().len() == 1 {
                            let element = single(repeated)?;
                            path.push(element.name().to_string());
                            element
                        } else {
                            repeated
                        };
                        Some((element, ty.child_type()?.clone()))
                    }
                    LogicalTypeId::Map
                        if matches!(name, "map_extract_value" | "array_extract") && children.len() == 2 =>
                    {
                        let entries = single(node)?;
                        let [_, value] = entries.get_fields() else {
                            return None;
                        };
                        path.push(entries.name().to_string());
                        path.push(value.name().to_string());
                        Some((value.as_ref(), ty.child_type()?.struct_children().get(1)?.1.clone()))
                    }
                    LogicalTypeId::Struct if name == "struct_extract" && children.len() == 2 => {
                        let E::Constant(key) = &children[1].kind else {
                            return None;
                        };
                        let fields = ty.struct_children();
                        let index = if key.logical_type().id() == LogicalTypeId::Varchar {
                            let field = key.try_to_string().ok()?;
                            fields.iter().position(|(n, _)| n.eq_ignore_ascii_case(&field))?
                        } else {
                            usize::try_from(key.as_i128()?).ok()?
                        };
                        let (field, field_type) = fields.get(index)?;
                        let child = node
                            .get_fields()
                            .iter()
                            .find(|f| f.name().eq_ignore_ascii_case(field))?;
                        path.push(child.name().to_string());
                        Some((child.as_ref(), field_type.clone()))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }
    let descr = metadata.file_metadata().schema_descr();
    let mut path = Vec::new();
    let (node, ty) = resolve(scan, descr.root_schema(), target, &mut path, normalized)?;
    if node.is_group() {
        return None;
    }
    let leaf = (0..descr.num_columns()).find(|&leaf| descr.column(leaf).path().parts() == path.as_slice())?;
    // the values have to be stored as the type hashes them
    use parquet::basic::Type as Physical;
    let column = descr.column(leaf);
    let stored = match ty.id() {
        LogicalTypeId::TinyInt | LogicalTypeId::SmallInt | LogicalTypeId::Integer | LogicalTypeId::Date => {
            column.physical_type() == Physical::INT32
        }
        LogicalTypeId::BigInt => column.physical_type() == Physical::INT64,
        LogicalTypeId::Float => column.physical_type() == Physical::FLOAT,
        LogicalTypeId::Double => column.physical_type() == Physical::DOUBLE,
        LogicalTypeId::Varchar | LogicalTypeId::Blob => column.physical_type() == Physical::BYTE_ARRAY,
        LogicalTypeId::Interval => {
            column.physical_type() == Physical::FIXED_LEN_BYTE_ARRAY && column.type_length() == 12
        }
        LogicalTypeId::Uuid => column.physical_type() == Physical::FIXED_LEN_BYTE_ARRAY && column.type_length() == 16,
        _ => false,
    };
    (stored && ty.alias().is_none()).then_some((leaf, ty))
}

/// `ParquetColumnSchema::ValidateNullCount`: how many NULLs the statistics of a column count that has no definition
/// levels, and so can't have any.
fn impossible_nulls(chunk: &parquet::file::metadata::ColumnChunkMetaData) -> Option<u64> {
    let nulls = chunk.statistics()?.null_count_opt()?;
    (nulls > 0 && chunk.column_descr().max_def_level() == 0).then_some(nulls)
}

/// `ParquetColumnSchema::ValidateColumnMetadata` with `validate_row_count`, for the top-level columns
/// `reads` says the scan reads: a column outside lists has one value per row of its row group.
fn validate_column_metadata(
    path: &str,
    metadata: &ParquetMetaData,
    only: Option<usize>,
    reads: impl Fn(usize) -> bool,
) -> Result<()> {
    let descr = metadata.file_metadata().schema_descr();
    // a reader of one row group checks that one, as C++ checks a row group as it starts reading it
    // (`ColumnReader::InitializeRead`): checking them all for each took a twentieth of a scan of many row groups
    let groups = match only {
        Some(group) => metadata.row_groups().get(group..=group).unwrap_or_default(),
        None => metadata.row_groups(),
    };
    for group in groups {
        for (leaf, chunk) in group.columns().iter().enumerate() {
            let column = descr.column(leaf);
            if !reads(descr.get_column_root_idx(leaf)) {
                continue;
            }
            let values = chunk.num_values();
            if values < 0 {
                return Err(Error::new(
                    ErrorKind::DataCorruption,
                    format!(
                        "Failed to read file \"{path}\": metadata is corrupt. Column has invalid number of values \
                         ({values})"
                    ),
                ));
            }
            if let Some(nulls) = impossible_nulls(chunk) {
                return Err(Error::new(
                    ErrorKind::Invalid,
                    format!(
                        "Failed to read file \"{path}\": metadata is corrupt. Column \"{}\" cannot hold NULL values \
                         but its statistics count {nulls} NULL values",
                        column.name()
                    ),
                ));
            }
            let top_level = column.path().parts().len() == 1 && column.max_rep_level() == 0;
            if top_level && values != group.num_rows() {
                return Err(Error::new(
                    ErrorKind::DataCorruption,
                    format!(
                        "Failed to read file \"{path}\": metadata is corrupt. Column has {values} values but row \
                         group has {} rows",
                        group.num_rows()
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// `CreateReader` + `InitializeReader`: file `file` of the scan opened, its metadata read, and the builder of its
/// readers.
fn open_reader(
    scan: &ParquetScanData,
    file: usize,
    path: &str,
) -> Result<(OpenedFile, ParquetRecordBatchReaderBuilder<PrefetchFile>)> {
    let input = PrefetchFile::open(path)?;
    let typed = scan.footers.builder_on(&input, path)?;
    if scan.metadata_cache {
        cache_metadata(path, Arc::clone(typed.metadata()));
    }
    let strip = scan.utf8_validation.repairs() || has_interval(typed.parquet_schema().root_schema());
    let builder = if strip {
        open_builder_as_bytes(&input, path, scan.utf8_validation.repairs())?
    } else {
        scan.footers.builder_on(&input, path)?
    };
    let special = special_columns(&builder, scan.geoparquet_conversion)?;
    let builder = with_schema_hints(&input, path, builder, &special, scan.int96_as)?;
    let options = parquet::arrow::arrow_reader::ArrowReaderOptions::new()
        .with_schema(Arc::clone(builder.schema()))
        .with_skip_arrow_metadata(true);
    let reader = parquet::arrow::arrow_reader::ArrowReaderMetadata::try_new(Arc::clone(builder.metadata()), options);
    input.drop_footer();
    let opened = OpenedFile {
        file,
        input,
        schema: Arc::clone(typed.schema()),
        special,
        reader: reader.ok(),
        open: None,
    };
    Ok((opened, builder))
}

/// The filters [`open_file`] takes: the one that prunes row groups and pages, and the one the native reader may run
/// as it reads ([`PhysicalParquetScan::reader_filter`]).
#[derive(Clone, Copy)]
struct OpenFilters<'a> {
    prune: Option<&'a crate::planner::expression::BoundExpr>,
    read: Option<&'a crate::planner::expression::BoundExpr>,
}

fn open_file(
    scan: &ParquetScanData,
    filters: OpenFilters<'_>,
    state: &mut ParquetScanState,
    path: &str,
    logger: Option<&Arc<crate::logging::LogTarget>>,
    only: Option<usize>,
    read_override: Option<&[bool]>,
) -> Result<u64> {
    let OpenFilters {
        prune: filter,
        read: scan_filter,
    } = filters;
    // a file read a row group at a time is opened once: its reader is made again from what the first open read
    let opened = state
        .opened
        .as_ref()
        .filter(|opened| opened.file == state.file && opened.reader.is_some())
        .cloned();
    let (opened, builder) = match opened {
        Some(opened) => {
            let builder = ParquetRecordBatchReaderBuilder::new_with_metadata(
                opened.input.clone(),
                opened.reader.clone().expect("a file is kept with its reader"),
            );
            (opened, builder)
        }
        None => {
            let (opened, builder) = open_reader(scan, state.file, path)?;
            state.opened = Some(opened.clone());
            (opened, builder)
        }
    };
    let builder = builder.with_batch_size(STANDARD_VECTOR_SIZE);
    let int96 = &opened.special;
    // the types of the columns are those of the file, whatever the reader is told to read strings as
    let schema = Arc::clone(&opened.schema);
    let names = deduplicate_names(schema.fields().iter().map(|f| f.name()));
    let mut mapping = Vec::with_capacity(scan.names.len());
    let mut file_types = Vec::with_capacity(scan.names.len());
    let mut transforms = Vec::with_capacity(scan.names.len());
    if let Some(columns) = &scan.schema {
        let fields: Vec<&Field> = schema.fields().iter().map(|f| f.as_ref()).collect();
        for column in columns.iter() {
            let found = crate::execution::parquet_schema::find_column(&fields, column);
            let Some(index) = found else {
                mapping.push(None);
                file_types.push(LogicalType::SQLNULL);
                transforms.push(None);
                continue;
            };
            let file_type = read_type(schema.field(index), int96, index, scan.binary_as_string, scan.int96_as)?;
            transforms.push(Some(crate::execution::parquet_schema::build_transform(
                column,
                schema.field(index),
                &file_type,
            )?));
            file_types.push(file_type);
            mapping.push(Some(index));
        }
    }
    for (at, name) in scan.names.iter().enumerate().filter(|_| scan.schema.is_none()) {
        let found = names.iter().position(|n| n.eq_ignore_ascii_case(name));
        // `MultiFileColumnMapper`: only a column the query reads has to be in every file
        let read = scan
            .projected
            .as_ref()
            .is_none_or(|projected| projected.get(at).copied().unwrap_or(true));
        if found.is_none() && !scan.union_by_name && read {
            return Err(invalid(format!(
                "Failed to read file \"{path}\": schema mismatch in glob: column \"{name}\" was read from the \
                 original file \"{}\", but could not be found in file \"{path}\".\nCandidate names: {}\nIf you are \
                 trying to read files with different schemas, try setting union_by_name=True",
                scan.files.path(0),
                names.iter().map(|n| n.as_str()).collect::<Vec<_>>().join(", "),
            )));
        }
        file_types.push(match found {
            Some(column) => read_type(
                schema.field(column),
                int96,
                column,
                scan.binary_as_string,
                scan.int96_as,
            )?,
            None => LogicalType::SQLNULL,
        });
        mapping.push(found);
        transforms.push(None);
    }
    validate_column_metadata(path, builder.metadata(), only, |root| mapping.contains(&Some(root)))?;
    let file_roots = mapping.clone();
    state.int96 = int96::Int96Columns::new(
        opened.input.clone(),
        Arc::clone(builder.metadata()),
        &file_roots,
        |root| int96.get(root) == Some(&Special::Int96),
    );
    // only the columns the query reads are decoded; a batch holds them in the order of the file
    let mut read_roots: Option<Vec<usize>> = None;
    let mut projection = None;
    let builder = match read_override.or(scan.read.as_deref()) {
        Some(read) => {
            let mut roots: Vec<usize> = mapping
                .iter()
                .zip(read)
                .filter(|(_, read)| **read)
                .filter_map(|(column, _)| *column)
                .collect();
            // (with no column to read, as for `count(*)`, the batches have the rows the metadata counts, and no pages
            // are read)
            roots.sort_unstable();
            roots.dedup();
            for (column, read) in mapping.iter_mut().zip(read) {
                *column = match column {
                    Some(index) if *read => roots.iter().position(|root| root == index),
                    // nothing reads it: NULL, whatever its type
                    _ => None,
                };
            }
            read_roots = Some(roots.clone());
            let mask = parquet::arrow::ProjectionMask::roots(builder.parquet_schema(), roots);
            projection = Some(mask.clone());
            builder.with_projection(mask)
        }
        None => builder,
    };
    let metadata = Arc::clone(builder.metadata());
    let descr = metadata.file_metadata().schema_descr();
    let read_leaves: Vec<usize> = (0..descr.num_columns())
        .filter(|&leaf| {
            read_roots
                .as_ref()
                .is_none_or(|roots| roots.contains(&descr.get_column_root_idx(leaf)))
        })
        .collect();
    let plan = plan_file(scan, filter, &metadata, &opened.input, path, &read_leaves, only)?;
    for (event, group, skipped) in &plan.events {
        let mut info = vec![("file", path.to_string()), ("row_group_id", group.to_string())];
        if let Some(skipped) = skipped {
            info.push(("rows_skipped", skipped.to_string()));
            info.push(("rows_total", metadata.row_group(*group).num_rows().to_string()));
        }
        crate::logging::log_physical_operator(logger, "ParquetReader", event, &info);
    }
    let groups: Vec<usize> = plan.groups.iter().map(|(group, _)| *group).collect();
    // `operator.bytes_scanned`: the column chunks of the row groups read, as they are in the file
    let bytes = groups
        .iter()
        .map(|&group| {
            let group = metadata.row_group(group);
            (0..group.num_columns())
                .filter(|&column| {
                    read_roots
                        .as_ref()
                        .is_none_or(|roots| roots.contains(&descr.get_column_root_idx(column)))
                })
                .map(|column| group.column(column).compressed_size().max(0) as u64)
                .sum::<u64>()
        })
        .sum();
    read_charge(state, &metadata, &groups, &read_leaves)?;
    // `file_row_group_number`: the row groups of the file by the row each starts at
    state.virtual_rows.set_row_group_starts(
        metadata
            .row_groups()
            .iter()
            .scan(0i64, |start, group| {
                let at = *start;
                *start += group.num_rows().max(0);
                Some(at)
            })
            .collect(),
    );
    let all_groups = only.is_none() && groups.len() == metadata.num_row_groups();
    let pages_skipped = plan.groups.iter().any(|(_, ranges)| ranges.is_some());
    // the filters on the file row numbers the native reader checks each batch against, where it reads
    let row_skip = row_skip(scan, filter, &metadata);
    // the rows read are numbered as they are in the file; a reader that reads past batches by their row numbers
    // gives them as no rows, which the map numbers the rows after past
    state.row_map = None;
    if !all_groups || pages_skipped || row_skip.is_some() {
        let starts: Vec<u64> = metadata
            .row_groups()
            .iter()
            .scan(0u64, |start, group| {
                let at = *start;
                *start += group.num_rows().max(0) as u64;
                Some(at)
            })
            .collect();
        let mut runs = Vec::new();
        for (group, ranges) in &plan.groups {
            let rows = metadata.row_group(*group).num_rows().max(0) as u64;
            match ranges {
                Some(ranges) => runs.extend(ranges.iter().map(|r| (starts[*group] + r.begin, r.end - r.begin))),
                None => runs.push((starts[*group], rows)),
            }
        }
        state.row_map = Some(RowMap {
            runs,
            ..RowMap::default()
        });
    }
    // pages the page index skips are not read: the reader is given the offset index to jump over them, which it
    // otherwise does by reading the header of every page
    let builder = match opened.reader.as_ref() {
        Some(reader) if pages_skipped && metadata.page_index().is_none_or(|index| !index.has_offset_indexes()) => {
            match with_offset_index(&opened.input, reader, &plan.groups, &read_leaves) {
                Some(reader) => {
                    let builder = ParquetRecordBatchReaderBuilder::new_with_metadata(opened.input.clone(), reader)
                        .with_batch_size(STANDARD_VECTOR_SIZE);
                    match projection {
                        Some(mask) => builder.with_projection(mask),
                        None => builder,
                    }
                }
                None => builder,
            }
        }
        _ => builder,
    };
    let builder = if all_groups {
        builder
    } else {
        builder.with_row_groups(groups.clone())
    };
    let builder = if pages_skipped {
        use parquet::arrow::arrow_reader::{RowSelection, RowSelector};
        let mut selectors = Vec::new();
        for (group, ranges) in &plan.groups {
            let rows = metadata.row_group(*group).num_rows().max(0) as usize;
            let Some(ranges) = ranges else {
                selectors.push(RowSelector::select(rows));
                continue;
            };
            let mut at = 0usize;
            for range in ranges {
                let (begin, end) = (range.begin as usize, range.end as usize);
                if begin > at {
                    selectors.push(RowSelector::skip(begin - at));
                }
                selectors.push(RowSelector::select(end - begin));
                at = end;
            }
            if rows > at {
                selectors.push(RowSelector::skip(rows - at));
            }
        }
        builder.with_row_selection(RowSelection::from(selectors))
    } else {
        builder
    };
    state.group_info = only.map(|group| GroupInfo {
        group,
        metadata: Arc::clone(&metadata),
        roots: file_roots,
        read_roots: read_roots.clone(),
        skipped: plan.groups.is_empty(),
        ranges: plan.groups.first().and_then(|(_, ranges)| ranges.clone()),
    });
    // the columns read decoded into vectors as they are, where PintailDB's own decoder reads them all
    let native = match scan.native_decoder
        && !pages_skipped
        && scan.schema.is_none()
        && scan.utf8_validation == Utf8Validation::Strict
    {
        true => {
            let roots: Vec<usize> = match &read_roots {
                Some(roots) => roots.clone(),
                None => (0..schema.fields().len()).collect(),
            };
            let plain = roots
                .iter()
                .all(|&root| matches!(int96.get(root), None | Some(Special::None)));
            let types = roots
                .iter()
                .map(|&root| read_type(schema.field(root), int96, root, scan.binary_as_string, scan.int96_as))
                .collect::<Result<Vec<_>>>()?;
            // the columns of which only the lengths of the values are read: those no column but a pushed-down
            // `strlen` reads
            let mut lengths = vec![false; roots.len()];
            for (own, at) in mapping.iter().enumerate() {
                if let Some(at) = at.filter(|&at| at < lengths.len())
                    && scan.byte_lengths.contains(&own)
                {
                    lengths[at] = true;
                }
            }
            for (own, at) in mapping.iter().enumerate() {
                if let Some(at) = at.filter(|&at| at < lengths.len())
                    && !scan.byte_lengths.contains(&own)
                {
                    lengths[at] = false;
                }
            }
            plain
                .then(|| native::native_columns(&metadata, &roots, &types, &lengths, &groups))
                .flatten()
        }
        false => None,
    };
    // the aggregate above, worked out by group where the columns it reads are as it needs them
    let aggregate = match (&native, &scan.aggregate) {
        (Some(columns), Some(spec)) => {
            let native_of = |own: usize| {
                let at = (*mapping.get(own)?)?;
                (file_types.get(own) == scan.types.get(own)).then_some(at)
            };
            let groups: Option<Vec<usize>> = spec
                .groups
                .iter()
                .map(|&own| native_of(own).filter(|&at| columns[at].groups_by_dictionary()))
                .collect();
            let values: Option<Vec<usize>> = spec
                .values
                .iter()
                .map(|&own| native_of(own).filter(|&at| columns[at].adds_up()))
                .collect();
            groups.zip(values).map(|(groups, values)| native::NativeAggregate {
                groups,
                values,
                rows_only: Arc::clone(&spec.rows_only.0),
            })
        }
        _ => None,
    };
    let native_filters = match (&native, scan_filter) {
        (Some(_), Some(filter)) => native_filters(scan, filter, &mapping, &file_types),
        _ => Vec::new(),
    };
    state.reader = Some(match native {
        Some(columns) => ScanReader::Native(Box::new(
            native::NativeReader::new(
                opened.input.clone(),
                Arc::clone(&metadata),
                columns,
                groups,
                STANDARD_VECTOR_SIZE,
                aggregate,
            )
            .with_filters(native_filters)
            .with_row_skip(row_skip),
        )),
        None => ScanReader::Arrow(guarded(path, || {
            builder.build().map_err(|e| read_error(path, "Could not read", e))
        })?),
    });
    state.mapping = mapping;
    state.constants.clear();
    state.file_types = file_types;
    state.transforms = transforms;
    state.row = 0;
    Ok(bytes)
}

/// The conjuncts of `filter` (the scan's filters and optional filters) and the join filters of the scan whose build
/// side is done that read only the file row number: those the native reader checks the row numbers of each batch
/// against ([`native::RowSkip`]). `None` where there are none.
fn row_skip(
    scan: &ParquetScanData,
    filter: Option<&crate::planner::expression::BoundExpr>,
    metadata: &ParquetMetaData,
) -> Option<native::RowSkip> {
    use crate::planner::expression::{BoundExpr, BoundExprKind};
    fn conjuncts<'a>(expr: &'a BoundExpr, out: &mut Vec<&'a BoundExpr>) {
        match &expr.kind {
            BoundExprKind::Conjunction { and: true, children } => children.iter().for_each(|c| conjuncts(c, out)),
            _ => out.push(expr),
        }
    }
    let mut all = Vec::new();
    if let Some(filter) = filter {
        conjuncts(filter, &mut all);
    }
    all.extend(
        scan.filters
            .iter()
            .filter(|f| matches!(&f.kind, BoundExprKind::JoinFilter { filter, .. } if filter.is_active())),
    );
    let exprs: Vec<BoundExpr> = all
        .into_iter()
        .filter(|expr| {
            let mut referenced = Vec::new();
            page_index::referenced(expr, &mut referenced);
            !referenced.is_empty() && referenced.iter().all(|&at| scan.is_file_row_number(at))
        })
        .cloned()
        .collect();
    if exprs.is_empty() {
        return None;
    }
    let numbered = (0..scan.output_types().len())
        .filter(|&at| scan.is_file_row_number(at))
        .collect();
    let starts = metadata
        .row_groups()
        .iter()
        .scan(0u64, |start, group| {
            let at = *start;
            *start += group.num_rows().max(0) as u64;
            Some(at)
        })
        .collect();
    Some(native::RowSkip {
        exprs,
        numbered,
        starts,
    })
}

/// The conjuncts of `filter` on one column each that the native reader runs as it reads (`PlainSelect`), the other
/// columns then read for the rows they keep: those of the first of the scan's filter columns
/// ([`ScanFilters::columns`]), in their order, as long as each is a column of the file read as it is. The scan
/// passes no filter where it numbers its rows ([`PhysicalParquetScan::reader_filter`]).
fn native_filters(
    scan: &ParquetScanData,
    filter: &crate::planner::expression::BoundExpr,
    mapping: &[Option<usize>],
    file_types: &[LogicalType],
) -> Vec<native::NativeFilter> {
    use crate::planner::expression::{BoundExpr, BoundExprKind};
    fn to_first(expr: &mut BoundExpr) {
        if let BoundExprKind::Reference(at) = &mut expr.kind {
            *at = 0;
        }
        for child in expr.children_mut() {
            to_first(child);
        }
    }
    let mut out = Vec::new();
    for (at, (column, exprs)) in ScanFilters::new(filter, None).columns.into_iter().enumerate() {
        let read_as_is = column < scan.types.len()
            && !scan.hive_overrides.iter().any(|(of, _)| *of == column)
            && !scan.byte_lengths.contains(&column)
            && file_types.get(column) == scan.types.get(column);
        let Some(Some(native)) = mapping.get(column).filter(|_| read_as_is) else {
            break;
        };
        let mut exprs = exprs;
        exprs.iter_mut().for_each(to_first);
        let shared = shared_by_filters(scan, column, &mut exprs);
        out.push(native::NativeFilter {
            column: *native,
            exprs,
            at,
            shared,
        });
    }
    out
}

/// Whether `expr` casts text from a column ([`BoundExprKind::Reference`]) as `like` does, whatever the column.
///
/// [`BoundExprKind::Reference`]: crate::planner::expression::BoundExprKind::Reference
fn same_text_cast(expr: &crate::planner::expression::BoundExpr, like: &crate::planner::expression::BoundExpr) -> bool {
    text_cast(expr).is_some()
        && text_cast(expr).map(|(_, try_cast)| try_cast) == text_cast(like).map(|(_, try_cast)| try_cast)
        && expr.return_type == like.return_type
        && expr.return_type.collation() == like.return_type.collation()
}

/// The column of which `expr` is a cast from text, and whether it is a TRY_CAST.
pub(super) fn text_cast(expr: &crate::planner::expression::BoundExpr) -> Option<(usize, bool)> {
    use crate::planner::expression::BoundExprKind;
    let BoundExprKind::Cast { child, try_cast, .. } = &expr.kind else {
        return None;
    };
    match child.kind {
        BoundExprKind::Reference(at) if child.return_type.id() == LogicalTypeId::Varchar => Some((at, *try_cast)),
        _ => None,
    }
}

/// The column of a value worth making once for a filter and what is above the scan: a cast from text, or a function of
/// one column and constants, casts between them included. Not arithmetic, which costs no more than passing its result
/// on, nor a function of a cast from text, where the cast is what is shared, nor of a nested column, whose fields a
/// scan puts out by themselves.
pub(super) fn shared_value(expr: &crate::planner::expression::BoundExpr) -> Option<usize> {
    use crate::planner::expression::{BoundExpr, BoundExprKind};
    if let Some((at, _)) = text_cast(expr) {
        return Some(at);
    }
    let BoundExprKind::Function { is_operator, .. } = &expr.kind else {
        return None;
    };
    if *is_operator && expr.return_type.is_numeric() {
        return None;
    }
    fn plain(expr: &BoundExpr) -> bool {
        let own = match &expr.kind {
            BoundExprKind::Constant(_) => true,
            // a user-defined cast looks the same as its TRY_CAST
            BoundExprKind::Function { function, .. } => function.bound.is_none() || function.name != "CAST",
            BoundExprKind::Cast { .. } => text_cast(expr).is_none(),
            BoundExprKind::Reference(_) => !expr.return_type.is_nested(),
            _ => false,
        };
        own && expr.children().into_iter().all(plain)
    }
    let mut columns = Vec::new();
    referenced_columns(expr, &mut columns);
    match columns[..] {
        [at] if plain(expr) && !expr.is_volatile() && !crate::optimizer::rewriter::contains_barrier(expr) => Some(at),
        _ => None,
    }
}

/// `expr` with the column it reads at `to`.
pub(super) fn of_column(
    expr: &crate::planner::expression::BoundExpr,
    to: usize,
) -> crate::planner::expression::BoundExpr {
    let mut expr = expr.clone();
    expr.walk_mut(&mut |e| {
        if let crate::planner::expression::BoundExprKind::Reference(at) = &mut e.kind {
            *at = to;
        }
    });
    expr
}

/// Whether both are the same shared value ([`shared_value`]) of the same column, whatever they are called.
pub(super) fn same_value(a: &crate::planner::expression::BoundExpr, b: &crate::planner::expression::BoundExpr) -> bool {
    use crate::planner::expression::{BoundExpr, BoundExprKind};
    if text_cast(a).is_some() || text_cast(b).is_some() {
        return same_text_cast(a, b) && text_cast(a) == text_cast(b);
    }
    let name = |expr: &BoundExpr| match &expr.kind {
        BoundExprKind::Function { function, .. } => Some(function.name.clone()),
        _ => None,
    };
    let unnamed = |expr: &BoundExpr| {
        let mut expr = expr.clone();
        expr.walk_mut(&mut |e| e.alias.clear());
        format!("{expr:?}")
    };
    name(a) == name(b)
        && a.return_type == b.return_type
        && a.return_type.collation() == b.return_type.collation()
        && shared_value(a).is_some()
        && shared_value(a) == shared_value(b)
        && unnamed(a) == unnamed(b)
}

/// The columns `expr` reads ([`page_index::referenced`]).
pub(super) fn referenced_columns(expr: &crate::planner::expression::BoundExpr, columns: &mut Vec<usize>) {
    page_index::referenced(expr, columns);
}

/// The shared values in `expr` ([`shared_value`]), outer ones first.
pub(super) fn shared_values(
    expr: &crate::planner::expression::BoundExpr,
    found: &mut Vec<crate::planner::expression::BoundExpr>,
) {
    expr.walk(&mut |e| {
        if shared_value(e).is_some() {
            found.push(e.clone());
        }
    });
}

/// The shared values in the filter `expr` that every row it keeps has without an error: those that cannot fail, and
/// those the filter works out for each row it keeps, so not one that only some branch of an OR or a CASE reads.
pub(super) fn values_of_kept_rows(
    expr: &crate::planner::expression::BoundExpr,
    found: &mut Vec<crate::planner::expression::BoundExpr>,
) {
    use crate::planner::expression::{BoundExpr, BoundExprKind, BoundOperator};
    /// Whether `expr` can fail; a function with bind data, as user-defined ones have, is taken to.
    fn can_fail(expr: &BoundExpr) -> bool {
        let mut bound = false;
        expr.walk(&mut |e| {
            bound |= matches!(&e.kind, BoundExprKind::Function { function, .. }
                if function.bound.is_some() && !function.cannot_error);
        });
        bound || crate::optimizer::rewriter::can_throw(expr)
    }
    /// `made`: `expr` is worked out for every row the filter keeps
    fn visit(expr: &BoundExpr, made: bool, found: &mut Vec<BoundExpr>) {
        if shared_value(expr).is_some() && (made || !can_fail(expr)) {
            found.push(expr.clone());
        }
        let short_circuits = matches!(
            expr.kind,
            BoundExprKind::Conjunction { .. }
                | BoundExprKind::Case { .. }
                | BoundExprKind::Operator {
                    op: BoundOperator::Coalesce | BoundOperator::Try | BoundOperator::HasError,
                    ..
                }
        );
        for child in expr.children() {
            visit(child, made && !short_circuits, found);
        }
    }
    match &expr.kind {
        // each of them is true for a row that is kept
        BoundExprKind::Conjunction { and: true, children } => {
            children.iter().for_each(|child| values_of_kept_rows(child, found));
        }
        _ => visit(expr, true, found),
    }
}

/// Makes each value of `expr` that is the same as `value` the column `to`.
pub(super) fn replace_value(
    expr: &mut crate::planner::expression::BoundExpr,
    value: &crate::planner::expression::BoundExpr,
    to: usize,
) {
    if same_value(expr, value) {
        // it keeps its name
        let alias = if expr.alias.is_empty() {
            expr.to_string()
        } else {
            expr.alias.clone()
        };
        *expr = crate::planner::expression::BoundExpr::new(
            crate::planner::expression::BoundExprKind::Reference(to),
            expr.return_type.clone(),
        )
        .with_alias(alias);
        return;
    }
    for child in expr.children_mut() {
        replace_value(child, value, to);
    }
}

/// The value that the filters `exprs` of the scan's `column` (at 0 in them) make more than once, or that is a pushed
/// field of the scan as well: they read it at 1 then, so that it is worked out once for each row.
fn shared_by_filters(
    scan: &ParquetScanData,
    column: usize,
    exprs: &mut [crate::planner::expression::BoundExpr],
) -> Option<native::SharedValue> {
    let mut values = Vec::new();
    exprs.iter().for_each(|expr| shared_values(expr, &mut values));
    let field = |value: &crate::planner::expression::BoundExpr| {
        scan.extracts
            .iter()
            .position(|(base, extract)| *base == column && same_value(&extract.expression, value))
    };
    let value = values
        .iter()
        .find(|value| field(value).is_some())
        .or_else(|| {
            values
                .iter()
                .find(|value| values.iter().filter(|other| same_value(other, value)).count() > 1)
        })?
        .clone();
    for expr in exprs {
        replace_value(expr, &value, 1);
    }
    Some(native::SharedValue {
        field: field(&value),
        value,
    })
}

/// `PAGE_INDEX_WHOLE_CHUNK_AFTER_CACHED_BLOCKS`: a column chunk with at least this many small cached blocks is read
/// whole instead of page by page, unless it is larger than `PAGE_INDEX_WHOLE_CHUNK_MAX_MEMORY_SHARE` of the limit.
const PAGE_INDEX_WHOLE_CHUNK_AFTER_CACHED_BLOCKS: usize = 4;
const PAGE_INDEX_WHOLE_CHUNK_MAX_MEMORY_SHARE: u64 = 4;

/// `reader` with the OffsetIndexes of the leaves `leaves` of the row groups `groups` read, those the page index
/// planning read, where each is valid.
fn with_offset_index(
    input: &PrefetchFile,
    reader: &parquet::arrow::arrow_reader::ArrowReaderMetadata,
    groups: &[(usize, Option<Vec<page_index::RowRange>>)],
    leaves: &[usize],
) -> Option<parquet::arrow::arrow_reader::ArrowReaderMetadata> {
    use parquet::file::metadata::ParquetMetaDataBuilder;
    let metadata = reader.metadata();
    let mut offsets: Vec<Vec<Option<parquet::file::page_index::offset_index::OffsetIndexMetaData>>> = metadata
        .row_groups()
        .iter()
        .map(|group| vec![None; group.num_columns()])
        .collect();
    for (group, _) in groups {
        let row_group = metadata.row_group(*group);
        let rows = row_group.num_rows().max(0) as u64;
        for &leaf in leaves {
            offsets[*group][leaf] = Some(page_index::arrow_offset_index(input, row_group.column(leaf), rows)?);
        }
    }
    let provider: Arc<dyn parquet::file::metadata::page_index::PageIndexProvider> = Arc::new(OffsetIndexes(offsets));
    let metadata = ParquetMetaDataBuilder::new_from_metadata((**metadata).clone())
        .set_page_index(Some(provider))
        .build();
    let options = parquet::arrow::arrow_reader::ArrowReaderOptions::new()
        .with_schema(Arc::clone(reader.schema()))
        .with_skip_arrow_metadata(true);
    parquet::arrow::arrow_reader::ArrowReaderMetadata::try_new(Arc::new(metadata), options).ok()
}

/// The OffsetIndexes of a file the reader skips pages with, by row group and leaf.
#[derive(Debug)]
struct OffsetIndexes(Vec<Vec<Option<parquet::file::page_index::offset_index::OffsetIndexMetaData>>>);

impl parquet::file::metadata::page_index::PageIndexProvider for OffsetIndexes {
    fn has_offset_indexes(&self) -> bool {
        true
    }

    fn has_column_indexes(&self) -> bool {
        false
    }

    fn column_index(
        &self,
        _row_group: usize,
        _column: usize,
    ) -> Option<&parquet::file::page_index::column_index::ColumnIndexMetaData> {
        None
    }

    fn offset_index(
        &self,
        row_group: usize,
        column: usize,
    ) -> Option<&parquet::file::page_index::offset_index::OffsetIndexMetaData> {
        self.0.get(row_group)?.get(column)?.as_ref()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// The page size of a column chunk that does not say how many pages it has: what writers default to (parquet-mr,
/// Arrow).
const DEFAULT_PAGE_SIZE: usize = 1 << 20;

/// What reading a page of a column chunk holds: the page as it is in the file and decompressed. The page reader
/// reads a chunk a page at a time; a chunk's pages are taken to be of one size, `encoding_stats` saying how many
/// there are, or failing that, as many as fill [`DEFAULT_PAGE_SIZE`].
fn page_bytes(column: &parquet::file::metadata::ColumnChunkMetaData) -> (usize, usize) {
    let compressed = usize::try_from(column.compressed_size()).unwrap_or(0);
    let uncompressed = usize::try_from(column.uncompressed_size()).unwrap_or(0);
    let pages = column
        .page_encoding_stats()
        .map(|stats| {
            stats
                .iter()
                .filter(|stat| stat.page_type != parquet::basic::PageType::DICTIONARY_PAGE)
                .map(|stat| usize::try_from(stat.count).unwrap_or(0))
                .sum::<usize>()
        })
        .filter(|&pages| pages > 0)
        .unwrap_or_else(|| uncompressed.div_ceil(DEFAULT_PAGE_SIZE))
        .max(1);
    (compressed.div_ceil(pages), uncompressed.div_ceil(pages))
}

/// The reader of `state` holding of the memory limit what reading the row groups `groups` takes, a row group at a
/// time: a page of each column it reads ([`page_bytes`]). C++ reads and decompresses those through its buffer
/// allocator, which the pool counts (tag `ALLOCATOR`), and fails with "failed to allocate data" when it has no room.
fn read_charge(
    state: &mut ParquetScanState,
    metadata: &parquet::file::metadata::ParquetMetaData,
    groups: &[usize],
    leaves: &[usize],
) -> Result<()> {
    use crate::execution::temporary::{current, data_error};
    let held = state
        .memory
        .get_or_insert_with(|| current().held(pintaildb_common::memory_tag::MemoryTag::Allocator));
    held.set(0, String::new)?;
    let Some(group) = groups.iter().copied().max_by_key(|&group| {
        let group = metadata.row_group(group);
        leaves
            .iter()
            .map(|&leaf| {
                let (compressed, uncompressed) = page_bytes(group.column(leaf));
                compressed + uncompressed
            })
            .sum::<usize>()
    }) else {
        return Ok(());
    };
    let group = metadata.row_group(group);
    for &leaf in leaves {
        let (compressed, uncompressed) = page_bytes(group.column(leaf));
        let bytes = held.bytes() + compressed + uncompressed;
        held.set(bytes, || data_error(compressed.max(uncompressed)))?;
    }
    Ok(())
}

/// A value cast to `ty`, as a cast of its column would.
pub fn cast_value(value: &Value, ty: &LogicalType) -> Result<Value> {
    let mut source = Vector::new(value.logical_type().clone(), 1);
    source.set_value(0, value)?;
    let mut result = Vector::new(ty.clone(), 1);
    cast_vector(&source, &mut result, 1, CastMode::Strict)?;
    Ok(result.get_value(0))
}

/// A value cast to `ty`, or `None` if it doesn't cast.
pub fn try_cast_value(value: &Value, ty: &LogicalType) -> Option<Value> {
    let result = cast_value(value, ty).ok()?;
    (value.is_null() || !result.is_null()).then_some(result)
}

/// A column that is `value` in every row, as a constant vector: the columns of a file that nothing reads, the
/// defaults of those it lacks, its name and its hive partitions are the same for a whole chunk.
fn constant_column(ty: &LogicalType, value: &Value) -> Result<Vector> {
    let mut column = Vector::new(ty.clone(), 1);
    column.set_value(0, value)?;
    column.set_constant();
    Ok(column)
}

/// The constant of column `index` that `slots` keeps for the file being read, made by `make` the first time.
fn cached_constant(
    slots: &mut Vec<Option<Vector>>,
    index: usize,
    make: impl FnOnce() -> Result<Vector>,
) -> Result<Vector> {
    if slots.len() <= index {
        slots.resize(index + 1, None);
    }
    if let Some(vector) = &slots[index] {
        return Ok(vector.clone());
    }
    let vector = make()?;
    slots[index] = Some(vector.clone());
    Ok(vector)
}

/// Where the dictionary of column `index` of a scan is kept between batches.
fn dictionary_slot(
    dictionaries: &mut Vec<Option<super::parquet_typed::ScannedDictionary>>,
    index: usize,
) -> &mut Option<super::parquet_typed::ScannedDictionary> {
    if dictionaries.len() <= index {
        dictionaries.resize_with(index + 1, || None);
    }
    &mut dictionaries[index]
}

/// The lengths in bytes of the strings of `vector`, as BIGINT: what a pushed-down `strlen` or `octet_length` of the
/// column reads.
fn byte_lengths(vector: &Vector, count: usize) -> Result<Vector> {
    let mut lengths = Vector::new(LogicalType::BIGINT, count);
    if vector.physical_type() != PhysicalType::Varchar {
        for row in 0..count {
            let length = match vector.get_value(row).data() {
                ValueData::Bytes(bytes) => Value::bigint(bytes.len() as i64),
                _ => Value::null(LogicalType::BIGINT),
            };
            lengths.set_value(row, &length)?;
        }
        return Ok(lengths);
    }
    let unified = vector.to_unified(count);
    let strings = unified.data::<StringT>();
    for (row, slot) in lengths.data_mut::<i64>()[..count].iter_mut().enumerate() {
        *slot = strings[unified.sel.get(row)].len() as i64;
    }
    for row in 0..count {
        if !unified.is_valid(row) {
            lengths.validity_mut().set_invalid(row);
        }
    }
    Ok(lengths)
}

/// The chunk of a batch: the scan's own columns, then its file row numbers, file name and hive partitions. With
/// `compact`, only the own columns `needed` are there, and [`compact_position`] says where a column is.
fn batch_chunk(
    scan: &ParquetScanData,
    state: &mut ParquetScanState,
    batch: &ScanBatch,
    path: &str,
    needed: &[bool],
    compact: bool,
) -> Result<DataChunk> {
    // the rows that come out, of those read: fewer where the native reader ran filters
    let count = match batch {
        ScanBatch::Native(native) => native.kept(),
        _ => batch.num_rows(),
    };
    let mut columns = Vec::with_capacity(scan.types.len() + 2);
    for (index, ty) in scan.types.iter().enumerate() {
        // a column nothing reads holds its place with a vector of nothing on the heap: of a scan of a few of a wide
        // file's columns, a constant for each of the others was cloned and dropped with every chunk
        if !needed.get(index).copied().unwrap_or(true) {
            // of a scan of a few of a wide file's columns, even a vector of nothing for each of the others was a
            // third of the scan: where nothing finds a column by its place, it is left out
            if !compact {
                columns.push(Vector::sequence(LogicalType::BIGINT, 0, 0)?);
            }
            continue;
        }
        // a hive partition that is a column of the file as well: the path gives its values (below)
        if scan.hive_overrides.iter().any(|(column, _)| *column == index) {
            columns.push(cached_constant(&mut state.constants, index, || {
                constant_column(ty, &Value::null(ty.clone()))
            })?);
            continue;
        }
        let Some(column) = state.mapping[index] else {
            columns.push(cached_constant(&mut state.constants, index, || {
                let default = match &scan.schema {
                    Some(schema) => schema[index].default.clone(),
                    None => Value::null(ty.clone()),
                };
                constant_column(ty, &default)
            })?);
            continue;
        };
        let file_type = &state.file_types[index];
        // a VARIANT the file has shredded into a `typed_value`, which reads as a SHREDDED_VECTOR
        let mut shredded = false;
        let vector = match batch {
            // the native decoder gives the vector of the column as it is in the file
            ScanBatch::Native(native) => native.columns[column].clone(),
            ScanBatch::Totals(_) => {
                return Err(Error::new(
                    ErrorKind::Internal,
                    "the totals of a row group read as its rows",
                ));
            }
            ScanBatch::Arrow(batch) => {
                let mut array = batch.column(column);
                // a dictionary read a row at a time is made plain first: `array_value` would cast it for every row
                let plain;
                if let DataType::Dictionary(_, value) = array.data_type()
                    && state.transforms[index].as_ref().is_some_and(|transform| {
                        !matches!(transform, crate::execution::parquet_schema::Transform::Direct)
                    })
                {
                    plain = arrow::compute::cast(array, value)
                        .map_err(|e| invalid(format!("Could not read a dictionary in a Parquet file: {e}")))?;
                    array = &plain;
                }
                if let Some(transform) = &state.transforms[index]
                    && !matches!(transform, crate::execution::parquet_schema::Transform::Direct)
                {
                    let mut vector = Vector::new(ty.clone(), count);
                    for row in 0..count {
                        let value = array_value(array, row, file_type)?;
                        let value = crate::execution::parquet_schema::apply(transform, value, ty, &cast_value)?;
                        vector.set_value(row, &value)?;
                    }
                    columns.push(vector);
                    continue;
                }
                let vector = match array.as_binary_opt::<i32>() {
                    // `ImpalaTimestampToTimestamp` and the like, from the raw values the crate does not keep
                    _ if state.int96.as_ref().is_some_and(|columns| columns.reads(index)) => {
                        let rows: Vec<u64> = match &state.batch_numbers {
                            Some(numbers) => numbers.data::<i64>()[..count].iter().map(|&row| row as u64).collect(),
                            None => (0..count).map(|at| (state.row + at as i64) as u64).collect(),
                        };
                        let columns = state.int96.as_mut().expect("checked above");
                        columns.vector(index, &rows, scan.int96_as, file_type)?
                    }
                    Some(wkb) if file_type.id() == LogicalTypeId::Geometry => geometry_vector(wkb, file_type, count)?,
                    // a column of values that are the same in Arrow comes over at once, a dictionary as a dictionary
                    _ => match super::parquet_typed::dictionary_vector(
                        array,
                        file_type,
                        count,
                        dictionary_slot(&mut state.dictionaries, index),
                    )
                    .or_else(|| super::parquet_typed::typed_vector(array, file_type, count))
                    {
                        Some(vector) => vector,
                        None => {
                            let plain = match array.data_type() {
                                DataType::Dictionary(_, value) => arrow::compute::cast(array, value).map_err(|e| {
                                    invalid(format!("Could not read a dictionary in a Parquet file: {e}"))
                                })?,
                                _ => Arc::clone(array),
                            };
                            let mut vector = Vector::new(file_type.clone(), count);
                            for row in 0..count {
                                vector.set_value(row, &array_value(&plain, row, file_type)?)?;
                            }
                            vector
                        }
                    },
                };
                shredded = file_type.id() == LogicalTypeId::Variant
                    && array
                        .as_struct_opt()
                        .is_some_and(|group| group.column_by_name("typed_value").is_some());
                vector
            }
        };
        let mut vector = vector;
        if scan.byte_lengths.contains(&index) {
            // the native reader reads the lengths themselves
            if matches!(batch, ScanBatch::Native(_)) && vector.logical_type().id() == LogicalTypeId::BigInt {
                columns.push(vector);
            } else {
                columns.push(byte_lengths(&vector, count)?);
            }
            continue;
        }
        if shredded {
            vector.set_shredded();
        }
        if file_type == ty {
            columns.push(vector);
        } else if file_type.id() == LogicalTypeId::Varchar && ty.id() == LogicalTypeId::Blob {
            // text read as BLOB keeps its bytes, which a cast would read as escapes
            let mut blobs = Vector::new(ty.clone(), count);
            for row in 0..count {
                let value = vector.get_value(row);
                let blob = if value.is_null() {
                    Value::null(ty.clone())
                } else {
                    Value::blob(value.try_to_string()?.into_bytes())
                };
                blobs.set_value(row, &blob)?;
            }
            columns.push(blobs);
        } else {
            let mut cast = Vector::new(ty.clone(), count);
            cast_vector(&vector, &mut cast, count, CastMode::Strict)
                .map_err(|error| cast_error(scan, index, path, file_type, ty, error))?;
            columns.push(cast);
        }
    }
    if scan.file_row_number {
        let numbers = match &state.batch_numbers {
            Some(numbers) => numbers.clone(),
            None => Vector::sequence(LogicalType::BIGINT, state.row, 1)?,
        };
        columns.push(numbers);
    }
    state.row += batch.num_rows() as i64;
    if scan.filename {
        columns.push(constant_column(&LogicalType::VARCHAR, &Value::varchar(path))?);
    }
    for (key, ty) in &scan.hive {
        let value = super::csv::hive_value(path, key, ty)?;
        columns.push(constant_column(ty, &value)?);
    }
    // the hive partitions that are columns of the files as well take their place
    for (column, key) in &scan.hive_overrides {
        if compact && !needed.get(*column).copied().unwrap_or(true) {
            continue;
        }
        let value = super::csv::hive_value(path, key, &scan.types[*column])?;
        let at = if compact {
            compact_position(needed, *column)
        } else {
            *column
        };
        columns[at] = constant_column(&scan.types[*column], &value)?;
    }
    Ok(DataChunk::from_columns(columns, count))
}

/// Where column `at` of the scan's columns ([`ParquetScanData::output_types`]) is in a chunk [`batch_chunk`] made
/// compact: an own column after the `needed` ones before it, any other after all the `needed` ones.
fn compact_position(needed: &[bool], at: usize) -> usize {
    match needed.get(at) {
        Some(_) => needed[..at].iter().filter(|&&read| read).count(),
        None => at - needed.len() + needed.iter().filter(|&&read| read).count(),
    }
}

/// `expr`, a filter of the scan, reading the columns where a compact chunk has them.
fn to_compact(expr: &mut crate::planner::expression::BoundExpr, needed: &[bool]) {
    if let crate::planner::expression::BoundExprKind::Reference(at) = &mut expr.kind {
        *at = compact_position(needed, *at);
    }
    for child in expr.children_mut() {
        to_compact(child, needed);
    }
}

// Ported from cpp-baseline/extension/parquet/parquet_geometry.cpp (GeometryColumnReader) @ rust-port-baseline
/// `GeometryColumnReader`: the BLOBs of a GEOMETRY column through `ST_GeomFromWKB`, into a vector of `ty`.
fn geometry_vector(wkb: &arrow::array::BinaryArray, ty: &LogicalType, count: usize) -> Result<Vector> {
    let mut vector = Vector::new(ty.clone(), count);
    for row in 0..count {
        if wkb.is_null(row) {
            vector.set_null(row, true);
        } else {
            vector.set_str(row, &pintaildb_common::geometry::from_wkb(wkb.value(row))?);
        }
    }
    Ok(vector)
}

/// A call to copy that reads `paths` with `union_by_name`, on a line of its own; nothing for a long list.
fn union_by_name_example(paths: &[String]) -> String {
    let quoted = |path: &String| format!("'{}'", path.replace('\'', "''"));
    let files = match paths {
        [path] => quoted(path),
        [_, _, ..] if paths.len() <= 4 => format!("[{}]", paths.iter().map(quoted).collect::<Vec<_>>().join(", ")),
        _ => return String::new(),
    };
    format!("\nFor example: FROM read_parquet({files}, union_by_name = true);")
}

/// `GetExtendedMultiFileError`: a value of a file that does not cast to the type the scan reads.
fn cast_error(
    scan: &ParquetScanData,
    index: usize,
    path: &str,
    from: &LogicalType,
    to: &LogicalType,
    error: Error,
) -> Error {
    if error.kind == ErrorKind::Internal {
        return error;
    }
    let name = &scan.names[index];
    let extended = if scan.table_columns.is_empty() {
        format!(
            "In file \"{path}\" the column \"{name}\" has type {from}, but we are trying to read it as type {to}.\nThis \
             can happen when reading multiple Parquet files. The schema information is taken from the first Parquet file \
             by default. Possible solutions:\n* Enable the union_by_name=True option to combine the schema of all Parquet \
             files{}",
            union_by_name_example(&scan.files.given_paths())
        )
    } else {
        let target = scan
            .table_columns
            .get(index)
            .map(|column| format!("\"{column}\" "))
            .unwrap_or_default();
        format!(
            "In file \"{path}\" the column \"{name}\" has type {from}, but we are trying to load it into column \
             {target}with type {to}.\nThis means the Parquet schema does not match the schema of the table.\nPossible \
             solutions:\n* Insert by name instead of by position using \"INSERT INTO tbl BY NAME SELECT * FROM \
             read_parquet(...)\"\n* Manually specify which columns to insert using \"INSERT INTO tbl SELECT ... FROM \
             read_parquet(...)\""
        )
    };
    Error::new(
        ErrorKind::Conversion,
        format!(
            "Error while reading file \"{path}\": failed to cast column \"{name}\" from type {from} to {to}: : {}\n\n{extended}",
            error.message
        ),
    )
}

/// The Top-N filters among the conjuncts of a scan's filter: the column they bound, and the filter.
fn top_n_filters(
    filter: Option<&crate::planner::expression::BoundExpr>,
) -> impl Iterator<
    Item = (
        &crate::planner::expression::BoundExpr,
        &Arc<crate::execution::join_filter::TopNFilter>,
    ),
> {
    use crate::planner::expression::BoundExprKind as E;
    let conjuncts: Vec<&crate::planner::expression::BoundExpr> = match filter.map(|f| &f.kind) {
        Some(E::Conjunction { and: true, children }) => children.iter().collect(),
        Some(_) => filter.into_iter().collect(),
        None => Vec::new(),
    };
    conjuncts.into_iter().filter_map(|conjunct| match &conjunct.kind {
        E::TopNFilter { child, filter } => Some((child.as_ref(), filter)),
        _ => None,
    })
}

/// Whether the join filters of the scan rule out the file at `path` by the values its path gives the rows (the hive
/// partitions and the file name), before the file is opened (`MultiFileReader` with the dynamic filters of a join).
fn join_filters_rule_out(
    scan: &ParquetScanData,
    filter: Option<&crate::planner::expression::BoundExpr>,
    path: &str,
) -> Result<bool> {
    use crate::planner::expression::BoundExprKind as E;
    let conjuncts: Vec<&crate::planner::expression::BoundExpr> = match filter.map(|f| &f.kind) {
        Some(E::Conjunction { and: true, children }) => children.iter().collect(),
        Some(_) => filter.into_iter().collect(),
        None => return Ok(false),
    };
    for conjunct in conjuncts {
        let E::JoinFilter { child, filter, .. } = &conjunct.kind else {
            continue;
        };
        let E::Reference(position) = child.kind else {
            continue;
        };
        let Some(value) = scan.known_value(position, path) else {
            continue;
        };
        let value = if value.logical_type() == &child.return_type {
            value
        } else {
            match cast_value(&value, &child.return_type) {
                Ok(value) => value,
                Err(_) => continue,
            }
        };
        if filter.excludes_value(&value) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the boundary a Top-N above has now rules out every row of row group `group`, by its statistics.
/// `opened` is the file as it was opened, whose footer is used; without one the footer is read.
fn top_n_rules_out(
    scan: &ParquetScanData,
    filter: Option<&crate::planner::expression::BoundExpr>,
    path: &str,
    group: usize,
    opened: Option<&OpenedFile>,
) -> bool {
    // the footer is parsed once for the file, not for each row group: a scan checks every row group
    let read;
    let metadata: &ParquetMetaData = match opened.and_then(|opened| opened.reader.as_ref()) {
        Some(reader) => reader.metadata(),
        None => match scan.footers.metadata(path) {
            Ok((metadata, _)) => {
                read = metadata;
                &read
            }
            Err(_) => return false,
        },
    };
    if group >= metadata.num_row_groups() {
        return false;
    }
    let row_group = metadata.row_group(group);
    let top = TopLeaves::of(metadata);
    let zone = |at: usize| -> Option<crate::catalog::ColumnZone> {
        let leaf = statistics_leaf(scan, metadata, &top, at, path)?;
        group_zone(
            metadata,
            row_group,
            leaf,
            scan.types.get(at)?,
            scan.page_pruning.can_have_nan,
        )
        .filter(|z| !z.unknown)
    };
    top_n_filters(filter).any(|(child, top_n)| {
        top_n
            .expression_on(child.clone())
            .is_some_and(|passes| crate::execution::zone_map::never_true(&zone, &passes))
    })
}

/// A file of one row group is worth a thread beside others from this many rows on: those of a row group of a table.
const LONE_ROW_GROUP_ROWS: i64 = 122_880;

/// The `read_parquet` table function.
#[derive(Debug)]
pub struct PhysicalParquetScan {
    pub types: Vec<LogicalType>,
    pub scan: Arc<ParquetScanData>,
    /// the conjunction of the scan's filters, which each row passes
    pub filter: Option<crate::planner::expression::BoundExpr>,
    /// the conjunction of those and the optional filters, which only skip row groups
    pub prune: Option<crate::planner::expression::BoundExpr>,
    /// the logger of the statement the scan runs in (`ParquetReaderScanState::op`)
    pub logger: Option<Arc<crate::logging::LogTarget>>,
    /// the files the scan opened (`MultiFileGlobalState::files_opened`), by their index
    pub opened: Mutex<Vec<bool>>,
    /// the row groups a Top-N's boundary ruled out as the scan came to them, which it did not read
    pub top_n_skipped: std::sync::atomic::AtomicUsize,
}

impl PhysicalParquetScan {
    /// The chunk the scan gives of a batch of a file: its columns and the virtual ones, the rows the filter keeps
    /// (`None` if it keeps none), the pushed fields, and of all that the columns the scan puts out.
    fn batch_output(&self, state: &mut ParquetScanState, batch: &ScanBatch, path: &str) -> Result<Option<DataChunk>> {
        if let ScanBatch::Totals(totals) = batch {
            return self.totals_chunk(totals).map(Some);
        }
        if batch.read_past() {
            Self::pass_rows(state, batch.num_rows());
            return Ok(None);
        }
        let mut chunk = self.batch_columns(state, batch, path)?;
        // the casts the reader's filters made that are pushed fields too go along, after the other columns, through
        // the filters that are left
        let first_made = chunk.column_count();
        let made = batch.native_filtered().map_or(&[][..], |native| native.made.as_slice());
        if !made.is_empty() {
            let columns = chunk
                .columns()
                .iter()
                .chain(made.iter().map(|(_, vector)| vector))
                .cloned()
                .collect();
            chunk = DataChunk::from_columns(columns, chunk.len());
        }
        if let Some(filter) = &self.filter {
            if state.row_group.is_some() {
                // a row group read with prefetching: the filters run a column at a time, for what they tell it
                let filters = self.scan_filters(state, filter);
                if filters.apply(
                    &mut chunk,
                    state.row_group.as_mut(),
                    &mut state.prefetch.eliminated,
                    batch.native_filtered(),
                )? == 0
                {
                    return Ok(None);
                }
            } else if let Some(native) = batch.native_filtered() {
                // the reader ran some of the filters: the rest a column at a time
                let filters = self.scan_filters(state, filter);
                if filters.apply(&mut chunk, None, &mut state.prefetch.eliminated, Some(native))? == 0 {
                    return Ok(None);
                }
            } else {
                let filter = match self.compact_needed(state) {
                    Some(needed) => &*state.chunk_filter.get_or_insert_with(|| {
                        let mut compact = filter.clone();
                        to_compact(&mut compact, &needed);
                        compact
                    }),
                    None => filter,
                };
                let (sel, matched) = crate::execution::expression_executor::select(filter, &chunk)?;
                if matched == 0 {
                    return Ok(None);
                }
                if matched != chunk.len() {
                    chunk.slice(&sel, matched);
                }
            }
        }
        // the pushed fields, of the columns they are of
        if !self.scan.extracts.is_empty() {
            let mut columns: Vec<_> = (0..first_made).map(|c| chunk.column(c).clone()).collect();
            for (at, (base, extract)) in self.scan.extracts.iter().enumerate() {
                if let Some(of_made) = made.iter().position(|(of, _)| *of == at) {
                    columns.push(chunk.column(first_made + of_made).clone());
                    continue;
                }
                let input = DataChunk::from_columns(vec![chunk.column(*base).clone()], chunk.len());
                columns.push(crate::execution::expression_executor::execute(
                    &extract.expression,
                    &input,
                )?);
            }
            chunk = DataChunk::from_columns(columns, chunk.len());
        }
        if let Some(output) = &self.scan.output {
            let columns = match state.own_needed.as_deref() {
                Some(needed) if self.compact_chunks() => output
                    .iter()
                    .map(|&at| chunk.column(compact_position(needed, at)).clone())
                    .collect(),
                _ => output.iter().map(|&at| chunk.column(at).clone()).collect(),
            };
            chunk = DataChunk::from_columns(columns, chunk.len());
        }
        Ok(Some(chunk))
    }

    /// Whether [`batch_chunk`] leaves out the own columns nothing reads: where the output and the filters find the
    /// columns where they are ([`compact_position`]), and no pushed field reads them.
    fn compact_chunks(&self) -> bool {
        self.scan.extracts.is_empty() && self.scan.output.is_some()
    }

    /// The own columns a compact chunk of the scan has, where its chunks are compact.
    fn compact_needed(&self, state: &mut ParquetScanState) -> Option<Vec<bool>> {
        if !self.compact_chunks() {
            return None;
        }
        Some(state.own_needed.get_or_insert_with(|| self.own_needed()).clone())
    }

    /// The filters of the scan as they run on its chunks, made once for `state`.
    fn scan_filters(
        &self,
        state: &mut ParquetScanState,
        filter: &crate::planner::expression::BoundExpr,
    ) -> Arc<ScanFilters> {
        if let Some(filters) = &state.filters {
            return Arc::clone(filters);
        }
        let needed = self.compact_needed(state);
        Arc::clone(
            state
                .filters
                .insert(Arc::new(ScanFilters::new(filter, needed.as_deref()))),
        )
    }

    /// The `rows` of a batch the native reader read past by their row numbers: numbered, and not put out.
    fn pass_rows(state: &mut ParquetScanState, rows: usize) {
        if let Some(map) = state.row_map.as_mut() {
            map.skip(rows);
        }
        state.row += rows as i64;
    }

    /// By virtual column of the scan, whether the columns it puts out, its filter or a pushed field reads it: the
    /// binder offers them all, and one nothing reads is NULL rather than worked out for every row.
    /// Which of the scan's own columns (those before the virtual ones and the pushed fields) something reads: the
    /// output, the filter or a pushed field. All of them when the output is the columns as they are, where a column
    /// the scan does not project is still there, as NULLs.
    fn own_needed(&self) -> Vec<bool> {
        let scan = &self.scan;
        let Some(output) = &scan.output else {
            return vec![true; scan.types.len()];
        };
        let mut needed = vec![false; scan.types.len()];
        let mut mark = |at: usize| {
            if let Some(read) = needed.get_mut(at) {
                *read = true;
            }
        };
        output.iter().for_each(|&at| mark(at));
        scan.extracts.iter().for_each(|(base, _)| mark(*base));
        fn references(expr: &crate::planner::expression::BoundExpr, mark: &mut impl FnMut(usize)) {
            if let crate::planner::expression::BoundExprKind::Reference(at) = expr.kind {
                mark(at);
            }
            for child in expr.children() {
                references(child, mark);
            }
        }
        if let Some(filter) = &self.filter {
            references(filter, &mut mark);
        }
        needed
    }

    fn open_filters(&self) -> OpenFilters<'_> {
        OpenFilters {
            prune: self.prune.as_ref(),
            read: self.reader_filter(),
        }
    }

    /// The filter the native reader may run as it reads, which leaves rows out of its batches: none where the scan
    /// numbers the rows it reads (its file row numbers, their row groups or INT96 values), which counts them.
    fn reader_filter(&self) -> Option<&crate::planner::expression::BoundExpr> {
        use crate::execution::multi_file::VirtualColumn;
        let numbered = self.scan.file_row_number
            || self
                .scan
                .virtual_columns
                .iter()
                .zip(self.virtual_needed())
                .any(|(column, needed)| {
                    needed && matches!(column, VirtualColumn::FileRowNumber | VirtualColumn::FileRowGroupNumber)
                });
        self.filter.as_ref().filter(|_| !numbered)
    }

    fn virtual_needed(&self) -> Vec<bool> {
        fn references(expr: &crate::planner::expression::BoundExpr, mark: &mut impl FnMut(usize)) {
            if let crate::planner::expression::BoundExprKind::Reference(at) = expr.kind {
                mark(at);
            }
            for child in expr.children() {
                references(child, mark);
            }
        }
        let scan = &self.scan;
        let output: Vec<usize> = match (&scan.output, &scan.projected) {
            (Some(output), _) => output.clone(),
            (None, Some(projected)) => (0..projected.len()).filter(|&at| projected[at]).collect(),
            (None, None) => return vec![true; scan.virtual_columns.len()],
        };
        let first = scan.output_types().len() - scan.extracts.len() - scan.virtual_columns.len();
        let mut needed = vec![false; scan.virtual_columns.len()];
        let mut mark = |at: usize| {
            if let Some(read) = at.checked_sub(first).and_then(|at| needed.get_mut(at)) {
                *read = true;
            }
        };
        output.iter().for_each(|&at| mark(at));
        scan.extracts.iter().for_each(|(base, _)| mark(*base));
        if let Some(filter) = &self.filter {
            references(filter, &mut mark);
        }
        needed
    }

    /// The chunk of the totals of a row group by group: a row for each group, with the values of the group columns
    /// and NULLs in the others, in the columns the scan emits, and the totals attached to every vector of it.
    fn totals_chunk(&self, totals: &native::RowGroupTotals) -> Result<DataChunk> {
        let spec = self
            .scan
            .aggregate
            .as_ref()
            .ok_or_else(|| Error::new(ErrorKind::Internal, "totals of a scan without an aggregate"))?;
        let count = totals.rows.len();
        let attached: Arc<dyn std::any::Any + Send + Sync> = Arc::new(crate::function::aggregates::GroupTotals {
            rows: totals.rows.clone(),
            sums: totals.sums.clone(),
            valid: totals.valid.clone(),
            of_aggregate: spec.of_aggregate.clone(),
            rows_only: Some(Arc::clone(&spec.rows_only.0)),
        });
        let types = self.scan.emitted_types();
        let mut columns = Vec::with_capacity(types.len());
        for (at, ty) in types.iter().enumerate() {
            let own = self.scan.output.as_ref().map_or(at, |output| output[at]);
            let mut vector = match spec.groups.iter().position(|&group| group == own) {
                Some(group) => {
                    let (dictionary, entries) = &totals.groups[group];
                    let mut vector = dictionary.clone();
                    vector.slice(&SelectionVector::from_vec(entries.clone()), count);
                    vector
                }
                None => Vector::constant(&Value::null(ty.clone())),
            };
            vector.set_auxiliary(Arc::clone(&attached));
            columns.push(vector);
        }
        Ok(DataChunk::from_columns(columns, count))
    }

    /// The columns of a batch of a file, and the virtual ones, before the filter.
    fn batch_columns(&self, state: &mut ParquetScanState, batch: &ScanBatch, path: &str) -> Result<DataChunk> {
        // the file row numbers of the batch's rows, where something reads them: `file_row_number`, the row groups of
        // the rows, or INT96 values (made for each batch, they took a twentieth of a scan of a few columns)
        let needed = state.virtual_needed.get_or_insert_with(|| self.virtual_needed());
        let numbered = self.scan.file_row_number
            || state.int96.is_some()
            || self
                .scan
                .virtual_columns
                .iter()
                .zip(needed.iter())
                .any(|(column, &needed)| {
                    needed
                        && matches!(
                            column,
                            crate::execution::multi_file::VirtualColumn::FileRowNumber
                                | crate::execution::multi_file::VirtualColumn::FileRowGroupNumber
                        )
                });
        state.batch_numbers = match state.row_map.as_mut() {
            Some(map) if numbered => Some(map.take(batch.num_rows())),
            Some(map) => {
                map.skip(batch.num_rows());
                None
            }
            None => None,
        };
        let needed = match state.own_needed.take() {
            Some(needed) => needed,
            None => self.own_needed(),
        };
        let compact = self.compact_chunks();
        let chunk = with_utf8_validation(self.scan.utf8_validation, || {
            batch_chunk(&self.scan, state, batch, path, &needed, compact)
        });
        state.own_needed = Some(needed);
        let chunk = chunk?;
        let own_columns = chunk.column_count();
        let needed = state.virtual_needed.get_or_insert_with(|| self.virtual_needed());
        let mut chunk = crate::execution::multi_file::append_virtual_columns(
            chunk,
            &self.scan.virtual_columns,
            path,
            state.file,
            &mut state.virtual_rows,
            Some(needed),
        )?;
        if let Some(numbers) = state.batch_numbers.take() {
            for (at, column) in self.scan.virtual_columns.iter().enumerate() {
                if !needed[at] {
                    continue;
                }
                match column {
                    crate::execution::multi_file::VirtualColumn::FileRowNumber => {
                        *chunk.column_mut(own_columns + at) = numbers.clone();
                    }
                    crate::execution::multi_file::VirtualColumn::FileRowGroupNumber => {
                        *chunk.column_mut(own_columns + at) =
                            state.virtual_rows.row_group_numbers_of(&numbers, chunk.len());
                    }
                    _ => {}
                }
            }
        }
        Ok(chunk)
    }

    /// Morsel `index` of a parallel scan: the chunks of its row group, in order.
    /// The chunks of morsel `index`, and whether it was there.
    fn read_morsel(
        &self,
        shared: &ParallelParquetScan,
        index: usize,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<bool> {
        if let Some(read_ahead) = &shared.read_ahead {
            let Some(mut job) = self.acquire(read_ahead, index)? else {
                return Ok(false);
            };
            let result = (|| {
                if !self.start_job(read_ahead, &mut job)? {
                    return Ok(());
                }
                let path = &self.scan.files.path(job.state.file);
                loop {
                    let Some(reader) = job.state.reader.as_mut() else {
                        return Ok(());
                    };
                    let Some(batch) = guarded(path, || Ok(reader.next()))? else {
                        return Ok(());
                    };
                    let batch = batch.map_err(|e| read_error(path, "Could not read", e))?;
                    if batch.num_rows() > 0
                        && let Some(chunk) = self.batch_output(&mut job.state, &batch, path)?
                    {
                        emit(chunk)?;
                    }
                }
            })();
            self.finish_job(read_ahead, job);
            return result.map(|()| true);
        }
        let Some((file, group)) = self.morsel(&shared.morsels, index)? else {
            return Ok(false);
        };
        let path = &self.scan.files.path(file);
        if join_filters_rule_out(&self.scan, self.filter.as_ref(), path)? {
            return Ok(true);
        }
        // the boundary of a Top-N above, as the rows of the morsels before tightened it, rules the row group out
        if let Some(group) = group
            && top_n_filters(self.filter.as_ref()).any(|(_, top_n)| top_n.boundary().is_some())
            && top_n_rules_out(&self.scan, self.filter.as_ref(), path, group, None)
        {
            self.top_n_skipped.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let info = [("file", path.to_string()), ("row_group_id", group.to_string())];
            crate::logging::log_physical_operator(shared.logger.as_ref(), "ParquetReader", "SkipRowGroup", &info);
            return Ok(true);
        }
        // a reader of the one row group, as a Top-N filter has them: the rows it gives are numbered as they are in
        // the file
        let mut state = ParquetScanState {
            file,
            ..ParquetScanState::default()
        };
        let logger = shared.logger.as_ref();
        let bytes = open_file(&self.scan, self.open_filters(), &mut state, path, logger, group, None)?;
        self.mark_opened(file);
        if let Some(profiler) = crate::execution::profiler::current() {
            profiler.add_bytes_scanned(self, bytes);
        }
        // what the row groups read before tell of the filters, as a thread's reader of them knows it
        let prefetching = !self.scan.prefetch.disabled && group.is_some();
        if prefetching {
            let shared_prefetch = shared.prefetch.lock();
            state.prefetch.row_groups_executed = shared_prefetch.row_groups_executed;
            state.prefetch.row_groups_with_matches = shared_prefetch.row_groups_with_matches;
            state.prefetch.eliminated = shared_prefetch.eliminated.clone();
            state.prefetch.cost_model = shared_prefetch.cost_model.clone();
            drop(shared_prefetch);
            self.start_row_group(&mut state, path, logger)?;
        }
        let result = (|| loop {
            let Some(reader) = state.reader.as_mut() else {
                return Ok(());
            };
            let Some(batch) = guarded(path, || Ok(reader.next()))? else {
                return Ok(());
            };
            let batch = batch.map_err(|e| read_error(path, "Could not read", e))?;
            if batch.num_rows() > 0
                && let Some(chunk) = self.batch_output(&mut state, &batch, path)?
            {
                emit(chunk)?;
            }
        })();
        if prefetching {
            let before = (
                state.prefetch.row_groups_executed,
                state.prefetch.row_groups_with_matches,
            );
            self.finish_row_group(&mut state, path, logger);
            let mut shared_prefetch = shared.prefetch.lock();
            shared_prefetch.row_groups_executed += state.prefetch.row_groups_executed - before.0;
            shared_prefetch.row_groups_with_matches += state.prefetch.row_groups_with_matches - before.1;
            if shared_prefetch.eliminated.len() < state.prefetch.eliminated.len() {
                shared_prefetch
                    .eliminated
                    .resize(state.prefetch.eliminated.len(), false);
            }
            for (to, eliminated) in shared_prefetch.eliminated.iter_mut().zip(&state.prefetch.eliminated) {
                *to |= *eliminated;
            }
            shared_prefetch.cost_model = state.prefetch.cost_model.clone();
        }
        result.map(|()| true)
    }

    /// Morsel `index` of a parallel scan: of the files found so far, the row groups of the next files made morsels
    /// as it takes (`ParquetScanParallelStateNext`, which lists them as it comes to them); none past the last.
    fn morsel(&self, morsels: &Morsels, index: usize) -> Result<Option<(usize, Option<usize>)>> {
        let found = match morsels {
            Morsels::All(morsels) => return Ok(morsels.get(index).copied()),
            Morsels::Found(found) => found,
        };
        let mut found = found.lock();
        while found.morsels.len() <= index && !found.done {
            let file = found.file;
            let Some(path) = self.scan.files.get(file)? else {
                found.done = true;
                break;
            };
            let (metadata, _) = self.scan.footers.metadata(&path)?;
            match metadata.num_row_groups() {
                0 => found.morsels.push((file, None)),
                groups => found.morsels.extend((0..groups).map(|group| (file, Some(group)))),
            }
            found.file += 1;
        }
        Ok(found.morsels.get(index).copied())
    }

    /// `RegisterRowGroupReads` and `ScheduleRowGroupReads`: once [`open_file`] made a reader of a row group,
    /// registers the ranges it reads and fetches them as the strategy says. With `prefetch_filters` the filter
    /// columns are read first, and a row group none of whose rows pass is not read further.
    fn start_row_group(
        &self,
        state: &mut ParquetScanState,
        path: &str,
        logger: Option<&Arc<crate::logging::LogTarget>>,
    ) -> Result<()> {
        let Some(registered) = self.register_row_group(state, logger)? else {
            return Ok(());
        };
        if let Some(opened) = &state.opened {
            opened.input.heads.lock().fetch_range(0..registered.fetch)?;
        }
        self.probe_row_group(state, path, logger, registered.probe)
    }

    /// `RegisterRowGroupReads`: the strategy of the row group [`open_file`] made a reader of, and the ranges it
    /// reads registered; how many of the read heads are fetched ahead, and the filters the row group is probed
    /// with first where its payload is read once a row passes. `None` where it is not prefetched.
    fn register_row_group(
        &self,
        state: &mut ParquetScanState,
        logger: Option<&Arc<crate::logging::LogTarget>>,
    ) -> Result<Option<Registered>> {
        let Some(info) = state.group_info.take() else {
            return Ok(None);
        };
        let filters = self
            .filter
            .as_ref()
            .map(|filter| self.scan_filters(state, filter))
            .filter(|filters| !filters.columns.is_empty());
        let mut read = RowGroupRead {
            group: info.group,
            strategy: None,
            groups: Vec::new(),
            gap: 0,
            filter_ran: false,
            had_match: false,
            filters_used: Vec::new(),
        };
        let input = state.opened.as_ref().map(|opened| opened.input.clone());
        let Some(input) = input.filter(|_| !info.skipped && !state.prefetch.off) else {
            state.row_group = Some(read);
            return Ok(None);
        };
        let log = crate::logging::logs_parquet_prefetch(logger);
        let Some((strategy, filter_heads)) =
            self.register(&mut state.prefetch, &info, filters.as_deref(), &input, log, &mut read)?
        else {
            state.row_group = Some(read);
            return Ok(None);
        };
        let fetch = {
            let heads = input.heads.lock();
            read.gap = heads.gap();
            if strategy.lazy() {
                filter_heads
            } else {
                heads.head_count()
            }
        };
        read.strategy = Some(strategy);
        state.row_group = Some(read);
        Ok(Some(Registered {
            fetch,
            probe: filters.filter(|_| strategy.lazy()).map(|filters| (filters, info.group)),
        }))
    }

    /// The filter columns of a row group read first, by a reader of their own; a row group none of whose rows
    /// pass is not read further.
    fn probe_row_group(
        &self,
        state: &mut ParquetScanState,
        path: &str,
        logger: Option<&Arc<crate::logging::LogTarget>>,
        probe: Option<(Arc<ScanFilters>, usize)>,
    ) -> Result<()> {
        let Some((filters, group)) = probe else {
            return Ok(());
        };
        let columns = self
            .scan
            .schema
            .as_ref()
            .map_or(self.scan.names.len(), |columns| columns.len());
        let mut probe_columns = vec![false; columns];
        for (column, _) in &filters.columns {
            if let Some(read) = probe_columns.get_mut(*column) {
                *read = true;
            }
        }
        let mut probe = ParquetScanState {
            file: state.file,
            opened: state.opened.clone(),
            ..ParquetScanState::default()
        };
        open_file(
            &self.scan,
            self.open_filters(),
            &mut probe,
            path,
            None,
            Some(group),
            Some(&probe_columns),
        )?;
        while let Some(reader) = probe.reader.as_mut() {
            let Some(batch) = guarded(path, || Ok(reader.next()))? else {
                break;
            };
            let batch = batch.map_err(|e| read_error(path, "Could not read", e))?;
            if batch.num_rows() == 0 {
                continue;
            }
            if batch.read_past() {
                Self::pass_rows(&mut probe, batch.num_rows());
                continue;
            }
            let mut chunk = self.batch_columns(&mut probe, &batch, path)?;
            filters.apply(
                &mut chunk,
                state.row_group.as_mut(),
                &mut state.prefetch.eliminated,
                batch.native_filtered(),
            )?;
            if state.row_group.as_ref().is_some_and(|read| read.had_match) {
                break;
            }
        }
        if state.row_group.as_ref().is_some_and(|read| !read.had_match) {
            // nothing passes: the other columns are not read
            state.reader = None;
            state.memory = None;
            self.finish_row_group(state, path, logger);
        }
        Ok(())
    }

    /// `RegisterRowGroupReads`: the gap, the strategy, and the ranges of the row group registered by it; the
    /// strategy and how many of the heads are the filter columns'. `None` where the row group is not
    /// prefetched.
    #[allow(clippy::too_many_arguments)]
    fn register(
        &self,
        prefetch: &mut ScanPrefetch,
        info: &GroupInfo,
        filters: Option<&ScanFilters>,
        input: &PrefetchFile,
        log: bool,
        read: &mut RowGroupRead,
    ) -> Result<Option<(prefetch::Strategy, usize)>> {
        use prefetch::Strategy;
        let metadata = &info.metadata;
        let group = metadata.row_group(info.group);
        let descr = metadata.file_metadata().schema_descr();
        let mut heads = input.heads.lock();
        heads.clear();
        // `DetermineAcceptedColumnGap`
        let gap = match self.scan.prefetch.column_gap {
            Some(gap) => gap,
            None => {
                if let Some(estimate) = heads.estimate() {
                    prefetch.cost_model.refine(estimate);
                }
                prefetch
                    .cost_model
                    .column_gap()
                    .unwrap_or(prefetch::DEFAULT_ACCEPTED_COLUMN_GAP)
            }
        };
        heads.set_gap(gap);
        let chunk = |leaf: usize| {
            let column = group.column(leaf);
            (page_index::chunk_offset(column), column.compressed_size().max(0) as u64)
        };
        let leaves_of =
            |root: usize| (0..descr.num_columns()).filter(move |&leaf| descr.get_column_root_idx(leaf) == root);
        let root_name = |root: usize| descr.root_schema().get_fields()[root].name().to_string();
        // the columns read, in the order of the scan's
        let mut roots: Vec<usize> = Vec::new();
        let scan_columns: Vec<usize> = (0..info.roots.len()).collect();
        for root in self
            .scan
            .column_order
            .arrange(&scan_columns)
            .into_iter()
            .filter_map(|column| info.roots[column])
        {
            let read = info.read_roots.as_ref().is_none_or(|read| read.contains(&root));
            if read && !roots.contains(&root) {
                roots.push(root);
            }
        }
        let all_chunks: Vec<(String, u64, u64)> = (0..group.num_columns())
            .map(|leaf| {
                let (start, size) = chunk(leaf);
                (descr.column(leaf).path().string(), start, size)
            })
            .collect();
        // `GetGroupOffset` and `GetGroupSpan`
        let group_offset = all_chunks.iter().map(|(_, start, _)| *start).min().unwrap_or(0);
        let group_end = all_chunks
            .iter()
            .map(|(_, start, size)| start + size)
            .max()
            .unwrap_or(0);
        let span = group_end.saturating_sub(group_offset);
        let to_scan: u64 = roots
            .iter()
            .flat_map(|&root| leaves_of(root))
            .map(|leaf| chunk(leaf).1)
            .sum();
        if to_scan > span {
            // page offsets that are wrong cannot be prefetched: the file is read as the reader asks
            prefetch.off = true;
            return Ok(None);
        }
        let scan_percentage = to_scan as f64 / span as f64;
        let filter_roots: Vec<Option<usize>> = filters
            .map(|filters| {
                filters
                    .columns
                    .iter()
                    .map(|(column, _)| info.roots.get(*column).copied().flatten())
                    .collect()
            })
            .unwrap_or_default();
        let page_index_active = info.ranges.is_some();
        let rows = group.num_rows().max(0) as u64;
        // `ColumnReader::RegisterPrefetch`: a column's chunks, or with a page index the pages it reads; where its
        // name is looked up
        let register = |heads: &mut prefetch::ReadAhead, root: usize| -> Result<u64> {
            let mut offset = None;
            for leaf in leaves_of(root) {
                let column = group.column(leaf);
                let (start, size) = chunk(leaf);
                let pages = match &info.ranges {
                    Some(ranges) if descr.column(leaf).max_rep_level() == 0 => {
                        page_index::page_ranges(input, column, rows, ranges)
                    }
                    _ => None,
                };
                match pages {
                    // `ShouldReadChunkWhole`: a chunk the cache holds several small pieces of is probed again and
                    // again; once a probe misses a page it is read whole, so that later reads of it hit the cache
                    Some(pages)
                        if heads.count_cached_blocks(start, size) >= PAGE_INDEX_WHOLE_CHUNK_AFTER_CACHED_BLOCKS
                            && !pages.iter().all(|&(pos, len)| heads.is_cached(pos, len))
                            && size
                                <= crate::execution::temporary::current().limit() as u64
                                    / PAGE_INDEX_WHOLE_CHUNK_MAX_MEMORY_SHARE =>
                    {
                        offset.get_or_insert(start);
                        heads.add_absorbing(start, size, true, true)?;
                    }
                    Some(pages) => {
                        let first_page = pages.first().map(|(pos, _)| *pos).filter(|&pos| pos >= start);
                        offset.get_or_insert(first_page.unwrap_or(start));
                        for (pos, len) in pages {
                            heads.add(pos, len, true)?;
                        }
                    }
                    None => {
                        offset.get_or_insert(start);
                        if size > 0 {
                            heads.add(start, size, true)?;
                        }
                    }
                }
            }
            Ok(offset.unwrap_or(0))
        };
        let whole_group = |heads: &mut prefetch::ReadAhead, read: &mut RowGroupRead| -> Result<Strategy> {
            if group.compressed_size() > 0 {
                heads.add(group_offset, span, false)?;
                heads.finalize();
            }
            if log {
                let mut requested: Vec<(String, u64)> = all_chunks
                    .iter()
                    .map(|(name, start, _)| (name.clone(), *start))
                    .collect();
                read.groups.extend(heads.prefetch_groups(&mut requested, &all_chunks));
            }
            Ok(Strategy::WholeGroup)
        };
        let strategy = if self.scan.prefetch.strategy == prefetch::StrategyOption::WholeGroup {
            (whole_group(&mut heads, read)?, 0)
        } else {
            let mut unselective = false;
            if filters.is_some() {
                if prefetch.row_groups_executed == 0 {
                    unselective = true;
                    if scan_percentage > prefetch::WHOLE_GROUP_PREFETCH_MINIMUM_SCAN {
                        let mut filter_leaves: Vec<usize> = filter_roots
                            .iter()
                            .flatten()
                            .flat_map(|&root| leaves_of(root))
                            .collect();
                        filter_leaves.sort_unstable();
                        filter_leaves.dedup();
                        let bytes: u64 = filter_leaves.iter().map(|&leaf| chunk(leaf).1).sum();
                        unselective = filter_leaves.is_empty()
                            || bytes as f64 / span as f64 > prefetch::FIRST_GROUP_PREFETCH_MAXIMUM_FILTER_SCAN;
                    }
                } else {
                    unselective = prefetch.row_groups_with_matches as f64 / prefetch.row_groups_executed as f64
                        > prefetch::PREFETCH_FILTER_MINIMUM_MATCH_RATIO;
                }
            }
            if (filters.is_none() || unselective)
                && scan_percentage > prefetch::WHOLE_GROUP_PREFETCH_MINIMUM_SCAN
                && !page_index_active
            {
                (whole_group(&mut heads, read)?, 0)
            } else {
                // `ColumnWisePrefetch`
                let lazy = filters.is_some() && !unselective;
                let mut registered: Vec<usize> = Vec::new();
                let mut requested: Vec<(String, u64)> = Vec::new();
                let mut filter_heads = 0;
                if lazy {
                    for (at, root) in filter_roots.iter().enumerate() {
                        // the filters after one that left no rows go in reads of their own
                        if at > 0 && prefetch.eliminated.get(at - 1).copied().unwrap_or(false) {
                            heads.finalize();
                            if log {
                                read.groups.extend(heads.prefetch_groups(&mut requested, &all_chunks));
                            }
                        }
                        let Some(root) = *root else {
                            continue;
                        };
                        let offset = register(&mut heads, root)?;
                        requested.push((root_name(root), offset));
                        registered.push(root);
                    }
                    heads.finalize();
                    filter_heads = heads.head_count();
                    if log {
                        read.groups.extend(heads.prefetch_groups(&mut requested, &all_chunks));
                    }
                }
                for &root in &roots {
                    if registered.contains(&root) {
                        continue;
                    }
                    let offset = register(&mut heads, root)?;
                    requested.push((root_name(root), offset));
                }
                heads.finalize();
                if log {
                    read.groups.extend(heads.prefetch_groups(&mut requested, &all_chunks));
                }
                let strategy = match (page_index_active, lazy) {
                    (true, true) => Strategy::PrefetchFiltersPages,
                    (true, false) => Strategy::ColumnWiseEagerPages,
                    (false, true) => Strategy::PrefetchFilters,
                    (false, false) => Strategy::ColumnWiseEager,
                };
                (strategy, filter_heads)
            }
        };
        Ok(Some(strategy))
    }

    /// `FinishRowGroup`: logs the row group's prefetch, counts what its filters did, and lets its reads go.
    fn finish_row_group(
        &self,
        state: &mut ParquetScanState,
        path: &str,
        logger: Option<&Arc<crate::logging::LogTarget>>,
    ) {
        let Some(read) = state.row_group.take() else {
            return;
        };
        if read.filter_ran {
            if let Some(strategy) = read.strategy
                && crate::logging::logs_parquet_prefetch(logger)
            {
                let filters = state.filters.as_deref();
                let minimal_filters: Vec<String> = read
                    .filters_used
                    .iter()
                    .enumerate()
                    .filter(|(_, used)| **used)
                    .filter_map(|(at, _)| filters.and_then(|filters| filters.columns.get(at)))
                    .map(|(column, _)| self.filter_column_name(state, *column))
                    .collect();
                crate::logging::log_parquet_prefetch(
                    logger,
                    &crate::logging::ParquetPrefetchEntry {
                        file_path: path,
                        row_group_id: read.group,
                        fully_filtered: !read.had_match,
                        strategy: strategy.name(),
                        prefetch_groups: &read.groups,
                        minimal_filters: &minimal_filters,
                        accepted_column_gap: read.gap,
                    },
                );
            }
            state.prefetch.row_groups_executed += 1;
            if read.had_match {
                state.prefetch.row_groups_with_matches += 1;
            }
        }
        if let Some(opened) = &state.opened {
            opened.input.heads.lock().clear();
        }
    }

    /// The name of the column of the scan a filter is on, as the file has it.
    fn filter_column_name(&self, state: &ParquetScanState, column: usize) -> String {
        let name = self.scan.names.get(column).cloned().unwrap_or_default();
        state
            .opened
            .as_ref()
            .and_then(|opened| {
                let fields = opened.schema.fields();
                fields
                    .iter()
                    .find(|field| field.name().eq_ignore_ascii_case(&name))
                    .map(|field| field.name().clone())
            })
            .unwrap_or(name)
    }

    fn mark_opened(&self, file: usize) {
        let mut opened = self.opened.lock();
        if opened.len() <= file {
            opened.resize(file + 1, false);
        }
        opened[file] = true;
    }
}

/// The row groups a scan read ahead claims, in the order of their rows (`MultiFileGlobalState`'s file and
/// `ParquetReadGlobalState::row_group_index`).
#[derive(Debug)]
enum Cursor {
    /// the morsels of a parallel scan, a job each: the batch index is the morsel's
    Morsels {
        morsels: Vec<(usize, Option<usize>)>,
        next: usize,
    },
    /// the files of the scan, read as the scan gets to them: the row groups of the file not claimed yet
    Files {
        file: usize,
        pending: Option<std::collections::VecDeque<usize>>,
        next_batch: usize,
    },
}

/// A file of a scan read ahead (`MultiFileFileState`): being opened on an async thread, open with its row groups,
/// ruled out by the filters, or failed to open.
enum FileOpen {
    Opening,
    Open { opened: OpenedFile, groups: usize },
    Skipped,
    Failed(Error),
}

/// The files of a scan read ahead opened or opening ahead of its jobs, and a way to wait for one to settle
/// (`async_open_settled`).
#[derive(Default)]
struct FileOpens {
    states: Mutex<HashMap<usize, FileOpen>>,
    settled: parking_lot::Condvar,
}

/// A job of a scan read ahead (`MultiFileScanJobState`): a row group of a file, opened, its reads registered and
/// scheduled.
struct ScanJob {
    state: ParquetScanState,
    group: Option<usize>,
    /// the bytes of the row group, counted once it is decoded (`pending_bytes_scanned`)
    bytes: u64,
    /// the filters it is probed with first, and its row group
    probe: Option<(Arc<ScanFilters>, usize)>,
    /// what the shared prefetch knowledge counted when it was given to the job
    before: (usize, usize),
}

/// What a scan that reads ahead shares between the threads that claim and decode its jobs.
struct ReadAheadScan {
    read_ahead: crate::execution::scan_read_ahead::ScanReadAhead<ScanJob>,
    cursor: Mutex<Cursor>,
    /// the files opening or open ahead of the jobs, until the cursor is past them
    files: Arc<FileOpens>,
    /// what the row groups decoded so far tell prefetching (C++ has it per scan state, recycled by the jobs)
    prefetch: Mutex<ScanPrefetch>,
    logger: Option<Arc<crate::logging::LogTarget>>,
    top_n: bool,
}

impl std::fmt::Debug for ReadAheadScan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadAheadScan")
            .field("read_ahead", &self.read_ahead)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for ScanJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScanJob")
            .field("file", &self.state.file)
            .field("group", &self.group)
            .finish_non_exhaustive()
    }
}

impl PhysicalParquetScan {
    /// The row groups of every file, in the order of their rows; a file without row groups is there too, for what
    /// opening it checks.
    fn all_morsels(&self) -> Result<Vec<(usize, Option<usize>)>> {
        let mut morsels = Vec::new();
        for (file, path) in self.scan.files.all()?.iter().enumerate() {
            let (metadata, _) = self.scan.footers.metadata(path)?;
            match metadata.num_row_groups() {
                0 => morsels.push((file, None)),
                groups => morsels.extend((0..groups).map(|group| (file, Some(group)))),
            }
        }
        Ok(morsels)
    }

    /// What threads share that read `morsels`, and how many those are.
    fn source_of(
        &self,
        morsels: Vec<(usize, Option<usize>)>,
        logger: Option<Arc<crate::logging::LogTarget>>,
        file_logger: Option<Arc<crate::logging::LogTarget>>,
    ) -> (super::physical::SharedSourceState, usize) {
        let count = morsels.len();
        let read_ahead = self.read_ahead_scan(Cursor::Morsels {
            morsels: morsels.clone(),
            next: 0,
        });
        let shared = ParallelParquetScan {
            morsels: Morsels::All(morsels),
            logger,
            file_logger,
            prefetch: Mutex::new(ScanPrefetch::default()),
            read_ahead,
        };
        (Box::new(shared), count)
    }

    /// `InitializeReadAhead`: the read-ahead of the scan over `cursor`, if the settings have one.
    fn read_ahead_scan(&self, cursor: Cursor) -> Option<Arc<ReadAheadScan>> {
        let logger = self.logger.clone().or_else(crate::logging::current_file_logger);
        // the first file, or the pattern where none is found yet
        let first = (self.scan.files.found(0)).or_else(|| self.scan.files.paths().into_iter().next());
        let remote = first.is_some_and(|path| pintaildb_common::file_system::is_remote(&path));
        let config = self.scan.prefetch.read_ahead;
        let read_ahead = crate::execution::scan_read_ahead::ScanReadAhead::create(config, remote, logger.clone())?;
        Some(Arc::new(ReadAheadScan {
            read_ahead,
            cursor: Mutex::new(cursor),
            files: Arc::new(FileOpens::default()),
            prefetch: Mutex::new(ScanPrefetch::default()),
            logger,
            top_n: top_n_filters(self.filter.as_ref()).next().is_some(),
        }))
    }

    /// `ClaimNextJobInternal`: the batch index, file and row group of the next job, and its file as it was opened
    /// (none where the filters rule the file out); none once all are claimed. The files are opened ahead on the
    /// async threads, and the front one waited for here, in the order of the claims.
    #[allow(clippy::type_complexity)]
    fn claim(&self, read_ahead: &ReadAheadScan) -> Result<Option<(usize, usize, Option<usize>, Option<OpenedFile>)>> {
        let mut cursor = read_ahead.cursor.lock();
        match &mut *cursor {
            Cursor::Morsels { morsels, next } => {
                let Some(&(file, group)) = morsels.get(*next) else {
                    return Ok(None);
                };
                let batch = *next;
                *next += 1;
                // the files before are no longer claimed: the jobs that have them keep them open
                read_ahead.files.states.lock().retain(|&at, _| at >= file);
                self.schedule_file_opens(read_ahead, file)?;
                let opened = self.wait_for_open(read_ahead, file)?.map(|(opened, _)| opened);
                Ok(Some((batch, file, group, opened)))
            }
            Cursor::Files {
                file,
                pending,
                next_batch,
            } => loop {
                // `GetFile`: the next file, listed if it takes that
                if self.scan.files.get(*file)?.is_none() {
                    return Ok(None);
                }
                if pending.is_none() {
                    self.schedule_file_opens(read_ahead, *file)?;
                    let Some((_, groups)) = self.wait_for_open(read_ahead, *file)? else {
                        read_ahead.files.states.lock().remove(file);
                        *file += 1;
                        continue;
                    };
                    // a file without row groups is opened whole, for what opening it checks
                    *pending = Some(if groups == 0 && !read_ahead.top_n {
                        std::collections::VecDeque::from([usize::MAX])
                    } else {
                        (0..groups).collect()
                    });
                }
                let Some(group) = pending.as_mut().and_then(std::collections::VecDeque::pop_front) else {
                    *pending = None;
                    // `FinishFile`: the jobs that have the file keep it open
                    read_ahead.files.states.lock().remove(file);
                    *file += 1;
                    continue;
                };
                let opened = self.wait_for_open(read_ahead, *file)?.map(|(opened, _)| opened);
                let batch = *next_batch;
                *next_batch += 1;
                return Ok(Some((batch, *file, (group != usize::MAX).then_some(group), opened)));
            },
        }
    }

    /// `ScheduleFileOpens`: the files from `from` on not opened yet are opened on the async threads, the first of
    /// them always, so the scan gets on, and then as many as the read-ahead keeps open ahead of it, of those found
    /// already (`FETCH_IF_AVAILABLE`: it lists no more for them).
    fn schedule_file_opens(&self, read_ahead: &ReadAheadScan, from: usize) -> Result<()> {
        let mut states = read_ahead.files.states.lock();
        let mut at = from;
        let mut ahead = 0;
        let mut progress = false;
        while !progress || read_ahead.read_ahead.can_schedule_open(ahead) {
            let Some(path) = self.scan.files.found(at) else {
                return Ok(());
            };
            let file = at;
            at += 1;
            match states.get(&file) {
                None => {
                    // `TrySkipFileFromFilters`
                    if join_filters_rule_out(&self.scan, self.filter.as_ref(), &path)? {
                        states.insert(file, FileOpen::Skipped);
                        continue;
                    }
                    states.insert(file, FileOpen::Opening);
                    self.schedule_open(read_ahead, file);
                    ahead += 1;
                    progress = true;
                }
                Some(FileOpen::Opening | FileOpen::Open { .. }) => {
                    ahead += 1;
                    progress = true;
                }
                Some(FileOpen::Skipped | FileOpen::Failed(_)) => {}
            }
        }
        Ok(())
    }

    /// `OpenMarkedFileAsync`: opens file `file` on an async thread, with what the statement's thread has of the
    /// logger, the file cache, the memory limit and the file system delay. An error fails the scan.
    fn schedule_open(&self, read_ahead: &ReadAheadScan, file: usize) {
        let scan = Arc::clone(&self.scan);
        let files = Arc::clone(&read_ahead.files);
        let cancelled = Arc::clone(&read_ahead.files);
        let errors = read_ahead.read_ahead.executor();
        let open = Arc::new(crate::execution::scan_read_ahead::OpenFile::new());
        let logger = crate::logging::current_file_logger();
        let cache = crate::storage::external_file_cache::current();
        let memory = crate::execution::temporary::current();
        let delay = u64::try_from(crate::execution::file_system::local_delay().as_millis()).unwrap_or(u64::MAX);
        let file_system = crate::execution::file_system::current_file_system();
        let work = move || {
            let path = &scan.files.path(file);
            let run = || -> Result<(OpenedFile, usize)> {
                let (metadata, _) = scan.footers.metadata(path)?;
                let (mut opened, _) = open_reader(&scan, file, path)?;
                opened.open = Some(open);
                Ok((opened, metadata.num_row_groups()))
            };
            let run = || match &logger {
                Some(logger) => crate::logging::with_file_logging(logger, run),
                None => run(),
            };
            let run = || match cache {
                Some(cache) => crate::storage::external_file_cache::with_cache(cache, run),
                None => run(),
            };
            let result = crate::execution::file_system::with_file_system(file_system, || {
                crate::execution::temporary::with_memory(memory, || {
                    crate::execution::file_system::with_local_delay(delay, run)
                })
            });
            let state = match result {
                Ok((opened, groups)) => FileOpen::Open { opened, groups },
                Err(error) => {
                    errors.push_error(error.clone());
                    FileOpen::Failed(error)
                }
            };
            files.states.lock().insert(file, state);
            files.settled.notify_all();
        };
        let cancel = move || {
            // the open never runs: the waiters stop instead of waiting for it
            let error = Error::new(ErrorKind::Interrupt, crate::execution::interrupt::INTERRUPT_MESSAGE);
            cancelled.states.lock().insert(file, FileOpen::Failed(error));
            cancelled.settled.notify_all();
        };
        read_ahead
            .read_ahead
            .schedule_file_open(Box::new(work), Box::new(cancel));
    }

    /// `WaitForAsyncOpen`: file `file` as it was opened, and its row groups; none where the filters rule it out.
    /// The tasks queued run here meanwhile, as the open may wait behind them.
    fn wait_for_open(&self, read_ahead: &ReadAheadScan, file: usize) -> Result<Option<(OpenedFile, usize)>> {
        loop {
            match read_ahead.files.states.lock().get(&file) {
                Some(FileOpen::Open { opened, groups }) => return Ok(Some((opened.clone(), *groups))),
                Some(FileOpen::Skipped) => return Ok(None),
                Some(FileOpen::Failed(error)) => return Err(error.clone()),
                None => {
                    return Err(Error::new(
                        ErrorKind::Internal,
                        "a file of a scan read ahead was claimed before it was opened",
                    ));
                }
                Some(FileOpen::Opening) => {}
            }
            // without the lock: the task run may be an open, which settles under it
            if read_ahead.read_ahead.try_run_pending_task() {
                continue;
            }
            {
                let mut states = read_ahead.files.states.lock();
                if matches!(states.get(&file), Some(FileOpen::Opening)) {
                    // the open is running: until it settles, at most 10 ms, which bounds how late an interrupt is
                    // seen
                    read_ahead
                        .files
                        .settled
                        .wait_for(&mut states, std::time::Duration::from_millis(10));
                }
            }
            crate::execution::interrupt::check()?;
        }
    }

    /// `ProduceJob`: claims the next job, opens its row group, registers its reads, and gives them to schedule.
    fn produce_job(&self, read_ahead: &ReadAheadScan) -> Result<crate::execution::scan_read_ahead::Produced<ScanJob>> {
        use crate::execution::scan_read_ahead::{IoTask, Produced};
        let Some((batch, file, group, opened)) = self.claim(read_ahead)? else {
            return Ok(Produced::Done);
        };
        let path = &self.scan.files.path(file);
        let logger = read_ahead.logger.as_ref();
        let mut job = ScanJob {
            state: ParquetScanState {
                file,
                ..ParquetScanState::default()
            },
            group,
            bytes: 0,
            probe: None,
            before: (0, 0),
        };
        let Some(opened) = opened else {
            // the filters rule the file out
            return Ok(Produced::Job(batch, job, Vec::new()));
        };
        if read_ahead.top_n
            && let Some(group) = group
            && top_n_rules_out(&self.scan, self.filter.as_ref(), path, group, Some(&opened))
        {
            self.top_n_skipped.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let info = [("file", path.to_string()), ("row_group_id", group.to_string())];
            crate::logging::log_physical_operator(logger, "ParquetReader", "SkipRowGroup", &info);
            return Ok(Produced::Job(batch, job, Vec::new()));
        }
        // the file as it was opened, with read heads of this job's own
        job.state.opened = Some(OpenedFile {
            input: opened.input.reopen(),
            ..opened
        });
        job.bytes = open_file(
            &self.scan,
            self.open_filters(),
            &mut job.state,
            path,
            logger,
            group,
            None,
        )?;
        self.mark_opened(file);
        let mut io = Vec::new();
        if !self.scan.prefetch.disabled && group.is_some() {
            {
                let shared = read_ahead.prefetch.lock();
                let prefetch = &mut job.state.prefetch;
                prefetch.off = shared.off;
                prefetch.row_groups_executed = shared.row_groups_executed;
                prefetch.row_groups_with_matches = shared.row_groups_with_matches;
                prefetch.eliminated = shared.eliminated.clone();
                prefetch.cost_model = shared.cost_model.clone();
                job.before = (shared.row_groups_executed, shared.row_groups_with_matches);
            }
            if let Some(registered) = self.register_row_group(&mut job.state, logger)? {
                if let Some(opened) = &job.state.opened {
                    for at in 0..registered.fetch {
                        if let Some((bytes, work)) = prefetch::ReadAhead::fetch_task(&opened.input.heads, at)? {
                            io.push(IoTask { bytes, work });
                        }
                    }
                }
                job.probe = registered.probe;
            }
        }
        Ok(Produced::Job(batch, job, io))
    }

    /// `Process` as a job's row group starts: a row group queued before the dynamic filters got where they are is
    /// checked again, and its filter columns probed. False where the job has no rows to give.
    fn start_job(&self, read_ahead: &ReadAheadScan, job: &mut ScanJob) -> Result<bool> {
        if job.state.reader.is_none() {
            return Ok(false);
        }
        let path = &self.scan.files.path(job.state.file);
        let logger = read_ahead.logger.as_ref();
        if read_ahead.top_n
            && let Some(group) = job.group
            && top_n_rules_out(&self.scan, self.filter.as_ref(), path, group, job.state.opened.as_ref())
        {
            self.top_n_skipped.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            job.state.reader = None;
            job.state.memory = None;
            self.finish_row_group(&mut job.state, path, logger);
            return Ok(false);
        }
        if let Some(profiler) = crate::execution::profiler::current() {
            profiler.add_bytes_scanned(self, job.bytes);
        }
        let probe = job.probe.take();
        self.probe_row_group(&mut job.state, path, logger, probe)?;
        Ok(job.state.reader.is_some())
    }

    /// `FinishRowGroup` of a job, and what its row group told prefetching kept for the jobs after.
    fn finish_job(&self, read_ahead: &ReadAheadScan, mut job: ScanJob) {
        let path = &self.scan.files.path(job.state.file);
        job.state.reader = None;
        job.state.memory = None;
        self.finish_row_group(&mut job.state, path, read_ahead.logger.as_ref());
        if self.scan.prefetch.disabled || job.group.is_none() {
            return;
        }
        let prefetch = &job.state.prefetch;
        let mut shared = read_ahead.prefetch.lock();
        shared.off |= prefetch.off;
        shared.row_groups_executed += prefetch.row_groups_executed.saturating_sub(job.before.0);
        shared.row_groups_with_matches += prefetch.row_groups_with_matches.saturating_sub(job.before.1);
        if shared.eliminated.len() < prefetch.eliminated.len() {
            shared.eliminated.resize(prefetch.eliminated.len(), false);
        }
        for (to, eliminated) in shared.eliminated.iter_mut().zip(&prefetch.eliminated) {
            *to |= *eliminated;
        }
        shared.cost_model = prefetch.cost_model.clone();
    }

    /// The job of batch index `batch`, its reads done.
    fn acquire(&self, read_ahead: &ReadAheadScan, batch: usize) -> Result<Option<ScanJob>> {
        let job = read_ahead
            .read_ahead
            .acquire_job(batch, &mut || self.produce_job(read_ahead))?;
        Ok(job.map(|job| job.payload))
    }

    /// `MultiFileScan` with read-ahead: the next chunk of the jobs in their order.
    fn get_data_read_ahead(
        &self,
        state: &mut ParquetScanState,
        read_ahead: &Arc<ReadAheadScan>,
    ) -> Result<Option<DataChunk>> {
        loop {
            if state.job.is_none() {
                let Some(mut job) = self.acquire(read_ahead, state.batch)? else {
                    read_ahead.read_ahead.cancel_and_drain();
                    return Ok(None);
                };
                state.batch += 1;
                if !self.start_job(read_ahead, &mut job)? {
                    self.finish_job(read_ahead, job);
                    continue;
                }
                state.job = Some(Box::new(job));
            }
            let job = state.job.as_mut().expect("just set");
            let path = &self.scan.files.path(job.state.file);
            let next = match job.state.reader.as_mut() {
                Some(reader) => guarded(path, || Ok(reader.next()))?,
                None => None,
            };
            match next {
                Some(batch) => {
                    let batch = batch.map_err(|e| read_error(path, "Could not read", e))?;
                    if batch.num_rows() > 0
                        && let Some(chunk) = self.batch_output(&mut job.state, &batch, path)?
                    {
                        return Ok(Some(chunk));
                    }
                }
                None => {
                    let job = state.job.take().expect("a job");
                    self.finish_job(read_ahead, *job);
                }
            }
        }
    }
}

/// The morsels of a parallel scan: of every file, or of the files found so far, which threads find more of as they
/// claim them (`MultiFileGlobalState`), while a remote glob is listed.
enum Morsels {
    All(Vec<(usize, Option<usize>)>),
    Found(Mutex<FoundMorsels>),
}

#[derive(Default)]
struct FoundMorsels {
    morsels: Vec<(usize, Option<usize>)>,
    /// the next file whose row groups are not morsels yet
    file: usize,
    /// every file's are
    done: bool,
}

/// What the threads of a parallel scan share: its morsels, in the order of their rows.
struct ParallelParquetScan {
    /// a file and a row group of it, or the whole of a file without row groups, which is opened for what opening
    /// it checks
    morsels: Morsels,
    /// the logger of the scan's row groups: the statement's, which the threads that read have no other way to
    logger: Option<Arc<crate::logging::LogTarget>>,
    /// the logger of the files the thread that started the scan opens, for the threads that open them
    file_logger: Option<Arc<crate::logging::LogTarget>>,
    /// what the row groups read so far tell prefetching (C++ has it per thread)
    prefetch: Mutex<ScanPrefetch>,
    /// the scan's read-ahead, a job per morsel
    read_ahead: Option<Arc<ReadAheadScan>>,
}

impl PhysicalOperator for PhysicalParquetScan {
    fn name(&self) -> &'static str {
        "READ_PARQUET"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(ParquetScanState::default())
    }
    fn dynamic_filters(&self) -> Option<String> {
        crate::execution::physical::dynamic_filters_of(self.filter.as_ref())
    }
    fn planned_filters(&self) -> Vec<String> {
        crate::execution::physical::top_n_filters_of(self.filter.as_ref())
    }
    fn reports_bytes_scanned(&self) -> bool {
        true
    }
    fn files_opened(&self) -> Option<Vec<u32>> {
        let opened = self.opened.lock();
        Some(
            (0..)
                .zip(opened.iter())
                .filter_map(|(file, &opened)| opened.then_some(file))
                .collect(),
        )
    }
    fn row_groups_scanned(&self) -> Option<(usize, usize)> {
        let (mut scanned, mut total) = (0, 0);
        // the files found: those the scan came to, or every one
        for path in &self.scan.files.known() {
            let (metadata, _) = self.scan.footers.metadata(path).ok()?;
            let groups = metadata.num_row_groups();
            total += groups;
            // the join filters, which `prune` leaves out, rule row groups out too once their joins have keys
            let joins = self
                .scan
                .filters
                .iter()
                .any(|f| matches!(f.kind, crate::planner::expression::BoundExprKind::JoinFilter { .. }));
            if self.prune.is_none() && !joins {
                scanned += groups;
                continue;
            }
            let descr = metadata.file_metadata().schema_descr();
            let leaves: Vec<usize> = (0..descr.num_columns()).collect();
            let plan = PrefetchFile::open_unlogged(path)
                .and_then(|input| plan_file(&self.scan, self.prune.as_ref(), &metadata, &input, path, &leaves, None));
            scanned += match plan {
                Ok(plan) => plan.groups.len(),
                Err(_) => groups,
            };
        }
        // and those a Top-N's boundary ruled out as the scan came to them
        let scanned = scanned.saturating_sub(self.top_n_skipped.load(std::sync::atomic::Ordering::Relaxed));
        (total > 0).then_some((scanned, total))
    }
    /// `ParquetScanFunction::ParquetScanParallelStateNext`: a row group of a file is a morsel, in the order of the
    /// files and of the row groups in them, which is the order of the rows.
    fn parallel_source(&self) -> Option<(super::physical::SharedSourceState, usize)> {
        // a Top-N filter doesn't keep the scan on one thread: the Top-N takes rows from threads (and lets ties of its
        // boundary through to them), and each morsel checks the boundary as it is when the morsel starts
        if !self.filter.as_ref().is_none_or(super::physical::parallel_expression) {
            return None;
        }
        let file_logger = crate::logging::current_file_logger();
        let logger = self.logger.clone().or_else(|| file_logger.clone());
        // files still listed from a remote glob: the threads find them, and their row groups, as they claim them,
        // rather than all of them first
        if self.scan.files.listing() {
            let read_ahead = self.read_ahead_scan(Cursor::Files {
                file: 0,
                pending: None,
                next_batch: 0,
            });
            let shared = ParallelParquetScan {
                morsels: Morsels::Found(Mutex::new(FoundMorsels::default())),
                logger,
                file_logger,
                prefetch: Mutex::new(ScanPrefetch::default()),
                read_ahead,
            };
            return Some((Box::new(shared), 0));
        }
        // an error is the scan's, read in order
        let morsels = self.all_morsels().ok()?;
        if morsels.len() < 2 {
            return None;
        }
        Some(self.source_of(morsels, logger, file_logger))
    }
    fn lone_source(&self) -> Option<(super::physical::SharedSourceState, usize)> {
        if self.scan.files.listing() || !self.filter.as_ref().is_none_or(super::physical::parallel_expression) {
            return None;
        }
        // an error is the scan's, read in order
        let morsels = self.all_morsels().ok()?;
        let [(file, Some(group))] = morsels[..] else {
            return None;
        };
        let (metadata, _) = self.scan.footers.metadata(&self.scan.files.path(file)).ok()?;
        if metadata.row_group(group).num_rows() < LONE_ROW_GROUP_ROWS {
            return None;
        }
        let file_logger = crate::logging::current_file_logger();
        let logger = self.logger.clone().or_else(|| file_logger.clone());
        Some(self.source_of(morsels, logger, file_logger))
    }
    /// Every `shares`-th row group: they are as they are in the files, whoever reads them.
    fn share_source(&self, share: usize, shares: usize) -> Result<Option<(super::physical::SharedSourceState, usize)>> {
        if !self.filter.as_ref().is_none_or(super::physical::parallel_expression) {
            return Ok(None);
        }
        let morsels = self.all_morsels()?.into_iter().skip(share).step_by(shares).collect();
        let file_logger = crate::logging::current_file_logger();
        let logger = self.logger.clone().or_else(|| file_logger.clone());
        Ok(Some(self.source_of(morsels, logger, file_logger)))
    }
    /// A morsel is a row group, unless files are read ahead: then each morsel claims the next job.
    fn morsel_unit(&self, state: &super::physical::SharedSourceState) -> Option<usize> {
        let shared: &ParallelParquetScan = state.downcast_ref().expect("parallel parquet scan state");
        (shared.read_ahead.is_none() && matches!(shared.morsels, Morsels::All(_))).then_some(1)
    }
    fn open_ended(&self, state: &super::physical::SharedSourceState) -> bool {
        let shared: &ParallelParquetScan = state.downcast_ref().expect("parallel parquet scan state");
        matches!(shared.morsels, Morsels::Found(_))
    }
    fn parallel_morsel(
        &self,
        state: &super::physical::SharedSourceState,
        index: usize,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<bool> {
        let shared: &ParallelParquetScan = state.downcast_ref().expect("parallel parquet scan state");
        match &shared.file_logger {
            Some(target) => crate::logging::with_file_logging(target, || self.read_morsel(shared, index, emit)),
            None => self.read_morsel(shared, index, emit),
        }
        .map_err(|error| self.scan.footers.error_of_read(error))
    }
    fn parallel_chunks(
        &self,
        state: &super::physical::SharedSourceState,
        index: usize,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<()> {
        let shared: &ParallelParquetScan = state.downcast_ref().expect("parallel parquet scan state");
        match &shared.file_logger {
            Some(target) => crate::logging::with_file_logging(target, || self.read_morsel(shared, index, emit)),
            None => self.read_morsel(shared, index, emit),
        }
        .map(|_| ())
        .map_err(|error| self.scan.footers.error_of_read(error))
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let state: &mut ParquetScanState = state.downcast_mut().expect("parquet scan state");
        self.next_chunk(state)
            .map_err(|error| self.scan.footers.error_of_read(error))
    }
}

impl PhysicalParquetScan {
    /// The next chunk of a scan on one thread.
    fn next_chunk(&self, state: &mut ParquetScanState) -> Result<Option<DataChunk>> {
        let read_ahead = state
            .read_ahead
            .get_or_insert_with(|| {
                self.read_ahead_scan(Cursor::Files {
                    file: 0,
                    pending: None,
                    next_batch: 0,
                })
            })
            .clone();
        if let Some(read_ahead) = read_ahead {
            return self.get_data_read_ahead(state, &read_ahead);
        }
        loop {
            let Some(path) = self.scan.files.get(state.file)? else {
                return Ok(None);
            };
            let path = &path;
            if state.reader.is_none() {
                if state.pending_groups.is_none() && join_filters_rule_out(&self.scan, self.filter.as_ref(), path)? {
                    state.file += 1;
                    continue;
                }
                let logger = self.logger.clone().or_else(crate::logging::current_file_logger);
                // `DynamicFilterData::CheckStatistics`: a Top-N filter is checked as each row group starts, so each
                // row group gets a reader of its own; and so does each a scan prefetches
                let top_n = top_n_filters(self.filter.as_ref()).next().is_some();
                let mut only = None;
                if top_n || !self.scan.prefetch.disabled {
                    if state.pending_groups.is_none() {
                        let (metadata, _) = self.scan.footers.metadata(path)?;
                        let groups = metadata.num_row_groups();
                        // a file without row groups is opened whole, for what opening it checks
                        state.pending_groups = Some(if groups == 0 && !top_n {
                            std::collections::VecDeque::from([usize::MAX])
                        } else {
                            (0..groups).collect()
                        });
                    }
                    let pending = state.pending_groups.as_mut().expect("just set");
                    let Some(group) = pending.pop_front() else {
                        state.pending_groups = None;
                        state.file += 1;
                        continue;
                    };
                    if top_n
                        && top_n_rules_out(
                            &self.scan,
                            self.filter.as_ref(),
                            path,
                            group,
                            state.opened.as_ref().filter(|opened| opened.file == state.file),
                        )
                    {
                        self.top_n_skipped.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let info = [("file", path.to_string()), ("row_group_id", group.to_string())];
                        crate::logging::log_physical_operator(logger.as_ref(), "ParquetReader", "SkipRowGroup", &info);
                        continue;
                    }
                    only = (group != usize::MAX).then_some(group);
                }
                let bytes = open_file(
                    &self.scan,
                    self.open_filters(),
                    state,
                    path,
                    logger.as_ref(),
                    only,
                    None,
                )?;
                self.mark_opened(state.file);
                if let Some(profiler) = crate::execution::profiler::current() {
                    profiler.add_bytes_scanned(self, bytes);
                }
                if !self.scan.prefetch.disabled && only.is_some() {
                    self.start_row_group(state, path, logger.as_ref())?;
                    if state.reader.is_none() {
                        continue;
                    }
                }
            }
            let reader = state.reader.as_mut().expect("just opened");
            match guarded(path, || Ok(reader.next()))? {
                Some(batch) => {
                    let batch = batch.map_err(|e| read_error(path, "Could not read", e))?;
                    if batch.num_rows() > 0
                        && let Some(chunk) = self.batch_output(state, &batch, path)?
                    {
                        return Ok(Some(chunk));
                    }
                }
                None => {
                    state.reader = None;
                    state.memory = None;
                    let logger = self.logger.clone().or_else(crate::logging::current_file_logger);
                    self.finish_row_group(state, path, logger.as_ref());
                    if state.pending_groups.is_none() {
                        state.file += 1;
                    }
                }
            }
        }
    }
}

/// `PARTITION_BY`: files in `key=value` directories.
#[derive(Debug, Clone)]
pub struct Partitioning {
    /// the columns of the rows that name a file
    pub columns: Vec<usize>,
    pub write_columns: bool,
    /// `HIVE_FILE_PATTERN`: files in `key=value` directories; without it, every file in the target directory
    pub hive_file_pattern: bool,
    /// `PARTITION_PATH`: the directory of a partition, over the values of its columns in order
    pub path_expression: Option<crate::planner::expression::BoundExpr>,
    /// with `PARTITION_PATH`: the partition of each directory, and the directory of each partition
    pub claims: Arc<Mutex<HashMap<String, String>>>,
    /// `partitioned_write_max_open_files`: more open files close the ones opened first
    pub max_open_files: usize,
    /// `partitioned_write_flush_threshold`: the rows a partition buffers before they go to its file
    pub flush_threshold: usize,
    /// `{i}` and `{uuid}` become a number and a UUID
    pub filename_pattern: String,
    pub extension: String,
    /// `ORDER_BY`: each run of buffered rows is sorted by these, over the rows' columns, and written to a file
    pub order: Vec<(
        crate::planner::expression::BoundExpr,
        pintaildb_common::sort_key::OrderModifiers,
    )>,
}

/// What a COPY TO says of the file.
#[derive(Debug, Clone, Default)]
pub struct ParquetWriteOptions {
    pub writer: crate::execution::parquet_writer::WriterOptions,
    pub partitioning: Option<Partitioning>,
    pub rotation: Option<Rotation>,
    pub output: CopyOutputOptions,
    /// by column, those the statistics say have no NULLs
    pub not_null_columns: Vec<bool>,
    /// `USE_TMP_FILE false` of one file: the file is opened (and emptied) when the copy starts, so a query that fails
    /// leaves it unfinished (`PhysicalCopyToFile::GetGlobalSinkState`)
    pub open_at_start: bool,
}

impl Partitioning {
    /// `CopyToSortedRuns`: the rows of `pieces` in the order of `ORDER_BY`.
    pub fn sorted(&self, pieces: Vec<DataChunk>) -> Result<Vec<DataChunk>> {
        let Some(first) = pieces.first() else {
            return Ok(pieces);
        };
        if self.order.is_empty() {
            return Ok(pieces);
        }
        let types = first.types();
        let mut keyed: Vec<(Vec<u8>, usize, usize)> = Vec::new();
        for (index, piece) in pieces.iter().enumerate() {
            let vectors = self
                .order
                .iter()
                .map(|(expression, _)| crate::execution::expression_executor::execute(expression, piece))
                .collect::<Result<Vec<_>>>()?;
            let columns: Vec<_> = vectors.iter().zip(&self.order).map(|(v, (_, m))| (v, *m)).collect();
            let keys = pintaildb_common::sort_key::create_sort_keys(&columns, piece.len())?;
            keyed.extend(keys.into_iter().enumerate().map(|(row, key)| (key, index, row)));
        }
        keyed.sort();
        let mut sorted: Vec<DataChunk> = Vec::new();
        let mut row_values = Vec::with_capacity(types.len());
        for (_, index, row) in keyed {
            if sorted.last().is_none_or(|chunk| chunk.len() == chunk.capacity()) {
                sorted.push(DataChunk::new(&types));
            }
            row_values.clear();
            row_values.extend((0..types.len()).map(|column| pieces[index].get_value(column, row)));
            sorted.last_mut().expect("just pushed").append_row(&row_values)?;
        }
        Ok(sorted)
    }

    /// The columns that go in a file, of `count`, by their position in the rows.
    pub fn written_columns(&self, count: usize) -> Vec<usize> {
        (0..count)
            .filter(|column| self.write_columns || !self.columns.contains(column))
            .collect()
    }

    /// The directory of a row's partition, under `path`.
    pub fn directory(&self, path: &str, names: &[String], chunk: &DataChunk, row: usize) -> Result<String> {
        let mut directory = path.to_string();
        for &column in &self.columns {
            let value = chunk.get_value(column, row);
            let text = if value.is_null() {
                "__HIVE_DEFAULT_PARTITION__".to_string()
            } else {
                hive_escape_value(&value.try_to_string()?)
            };
            directory += &format!("/{}={text}", hive_escape(&names[column]));
        }
        Ok(directory)
    }

    /// The rows of `chunk` by the values of the partition columns, in the order those first appear: rows of one group
    /// have the same bits in each column, or NULL.
    fn rows_by_value(&self, chunk: &DataChunk) -> Vec<Vec<usize>> {
        use pintaildb_common::types::PhysicalType;
        let count = chunk.len();
        // the group of each row by the columns so far
        let mut group_of = vec![0u32; count];
        let mut groups = u32::from(count > 0);
        for &column in &self.columns {
            let vector = chunk.column(column);
            if vector.vector_type() == pintaildb_common::vector::VectorType::Constant {
                continue;
            }
            let unified = vector.to_unified(count);
            macro_rules! split {
                ($t:ty, $key:expr) => {{
                    let data = unified.data::<$t>();
                    split_groups(&mut group_of, |row| {
                        let index = unified.sel.get(row);
                        unified.validity.is_valid(index).then(|| $key(data[index]))
                    })
                }};
            }
            groups = match vector.physical_type() {
                PhysicalType::Bool => split!(bool, |v| v),
                PhysicalType::Int8 => split!(i8, |v| v),
                PhysicalType::Int16 => split!(i16, |v| v),
                PhysicalType::Int32 => split!(i32, |v| v),
                PhysicalType::Int64 => split!(i64, |v| v),
                PhysicalType::Int128 => split!(i128, |v| v),
                PhysicalType::UInt8 => split!(u8, |v| v),
                PhysicalType::UInt16 => split!(u16, |v| v),
                PhysicalType::UInt32 => split!(u32, |v| v),
                PhysicalType::UInt64 => split!(u64, |v| v),
                PhysicalType::UInt128 => split!(u128, |v| v),
                PhysicalType::Float => split!(f32, f32::to_bits),
                PhysicalType::Double => split!(f64, f64::to_bits),
                PhysicalType::Varchar => {
                    split_groups(&mut group_of, |row| unified.is_valid(row).then(|| unified.str_at(row)))
                }
                // each row a group of its own, for the text of its values to tell
                _ => {
                    group_of
                        .iter_mut()
                        .enumerate()
                        .for_each(|(row, group)| *group = row as u32);
                    count as u32
                }
            };
        }
        let mut rows = vec![Vec::new(); groups as usize];
        for (row, group) in group_of.into_iter().enumerate() {
            rows[group as usize].push(row);
        }
        rows
    }

    /// The rows of `chunk`, grouped by the directory of their partition, in the order they first appear.
    pub fn group_rows(&self, path: &str, names: &[String], chunk: &DataChunk) -> Result<Vec<(String, Vec<usize>)>> {
        let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        // rows of the same values are of the same directory, whose name is made once
        for rows in self.rows_by_value(chunk) {
            let directory = self.directory(path, names, chunk, rows[0])?;
            match index.get(&directory) {
                Some(&at) => {
                    groups[at].1.extend(rows);
                    groups[at].1.sort_unstable();
                }
                None => {
                    index.insert(directory.clone(), groups.len());
                    groups.push((directory, rows));
                }
            }
        }
        let Some(expression) = &self.path_expression else {
            return Ok(groups);
        };
        groups
            .into_iter()
            .map(|(hive, rows)| {
                Ok((
                    self.evaluate_path(expression, path, names, chunk, rows[0], &hive)?,
                    rows,
                ))
            })
            .collect()
    }

    /// `PartitionValuesToString`: e.g. `year=2024, month=NULL`.
    fn values_text(&self, names: &[String], chunk: &DataChunk, row: usize) -> String {
        self.columns
            .iter()
            .map(|&column| {
                let value = chunk.get_value(column, row);
                let text = if value.is_null() {
                    "NULL".to_string()
                } else {
                    value.try_to_string().unwrap_or_default()
                };
                format!("{}={text}", names[column])
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// `BuildDirectory` with `EvaluatePartitionPath`: the directory PARTITION_PATH gives the partition of `row`.
    fn evaluate_path(
        &self,
        expression: &crate::planner::expression::BoundExpr,
        path: &str,
        names: &[String],
        chunk: &DataChunk,
        row: usize,
        hive: &str,
    ) -> Result<String> {
        let invalid = |message: String| Error::new(ErrorKind::InvalidInput, message);
        let columns = self
            .columns
            .iter()
            .map(|&column| {
                let value = chunk.get_value(column, row);
                let mut vector = Vector::new(chunk.column(column).logical_type().clone(), 1);
                vector.set_value(0, &value)?;
                Ok(vector)
            })
            .collect::<Result<Vec<_>>>()?;
        let values = DataChunk::from_columns(columns, 1);
        let result = crate::execution::expression_executor::execute(expression, &values)?.get_value(0);
        if result.is_null() {
            return Err(invalid(format!(
                "PARTITION_PATH evaluated to NULL for partition {}",
                self.values_text(names, chunk, row)
            )));
        }
        let relative = result.try_to_string()?;
        if relative.starts_with('/') || relative.starts_with('\\') || relative.contains("://") {
            return Err(invalid(format!(
                "PARTITION_PATH must be relative to the COPY target, but got \"{relative}\""
            )));
        }
        let mut components = Vec::new();
        for component in relative.split('/') {
            if component.is_empty() || component == "." {
                continue;
            }
            if component == ".." {
                return Err(invalid(format!(
                    "PARTITION_PATH cannot contain \"..\", but got \"{relative}\""
                )));
            }
            components.push(component);
        }
        if components.is_empty() {
            return Err(invalid(format!(
                "PARTITION_PATH evaluated to an empty path for partition {}",
                self.values_text(names, chunk, row)
            )));
        }
        let relative = components.join("/");
        let mut claims = self.claims.lock();
        // `ClaimDirectory`: by the hive directory of the partition, and by the directory it gets
        let partition_key = format!("partition:{hive}");
        let directory_key = format!("directory:{relative}");
        if claims.get(&partition_key) != Some(&relative) {
            if let Some(owner) = claims.get(&directory_key) {
                return Err(invalid(format!(
                    "PARTITION_PATH puts partitions ({owner}) and ({}) in the same directory \"{relative}\"",
                    self.values_text(names, chunk, row)
                )));
            }
            claims.insert(directory_key, self.values_text(names, chunk, row));
            claims.insert(partition_key, relative.clone());
        }
        Ok(format!("{path}/{relative}"))
    }

    /// Creates the directory of a partition, and says the path of its file.
    pub fn create_file_path(&self, directory: &str) -> Result<String> {
        self.create_file_path_at(directory, 0)
    }

    /// The path of file number `offset` of a partition's directory, which it creates.
    pub fn create_file_path_at(&self, directory: &str, offset: usize) -> Result<String> {
        super::file_system::create_directory_all(directory)?;
        Ok(file_name(directory, &self.filename_pattern, &self.extension, offset))
    }
}

/// Splits the groups of `group_of` by the `key` of their rows, and numbers them in the order they first appear: how many
/// there are.
fn split_groups<K: std::hash::Hash + Eq + Copy>(group_of: &mut [u32], key: impl Fn(usize) -> Option<K>) -> u32 {
    let mut numbers: hashbrown::HashMap<(u32, Option<K>), u32> = hashbrown::HashMap::new();
    // rows next to each other are often of the same group
    let mut last = None;
    for (row, group) in group_of.iter_mut().enumerate() {
        let key = (*group, key(row));
        *group = match last {
            Some((previous, number)) if previous == key => number,
            _ => {
                let next = numbers.len() as u32;
                *numbers.entry(key).or_insert(next)
            }
        };
        last = Some((key, *group));
    }
    numbers.len() as u32
}

/// `RETURN_FILES`, `RETURN_STATS`, `RETURN_COLUMN_TYPES` and `WRITE_EMPTY_FILE`.
#[derive(Debug, Clone)]
pub struct CopyOutputOptions {
    pub return_files: bool,
    pub return_stats: bool,
    pub write_empty_file: bool,
    /// `RETURN_COLUMN_TYPES`: the `columns` value every row of the result ends with, the name and type of each
    /// column of the query
    pub column_types: Option<Value>,
}

impl Default for CopyOutputOptions {
    fn default() -> Self {
        Self {
            return_files: false,
            return_stats: false,
            write_empty_file: true,
            column_types: None,
        }
    }
}

/// `GetCopyFunctionReturnLogicalTypes` of `columns`: the name and type of each copied column.
pub fn column_types_type() -> LogicalType {
    LogicalType::list(LogicalType::struct_type(vec![
        ("name".to_string(), LogicalType::VARCHAR),
        ("type".to_string(), LogicalType::new(LogicalTypeId::Type)),
    ]))
}

/// The files written, and the partition values of the files being written, by path.
pub type WrittenFiles = (Vec<WrittenFile>, HashMap<String, Vec<(String, String)>>);

/// A file a COPY TO wrote with `RETURN_STATS`, and the values of its partition.
#[derive(Debug, Clone)]
pub struct WrittenFile {
    pub path: String,
    pub stats: crate::execution::parquet_writer::WrittenFileStats,
    pub partition_keys: Option<Vec<(String, String)>>,
}

/// `MAP(VARCHAR, value)` of `entries`.
fn map_value(value_type: LogicalType, entries: Vec<(String, Value)>) -> Result<Value> {
    let items = entries
        .into_iter()
        .map(|(key, value)| {
            Value::struct_value(vec![
                ("key".to_string(), Value::varchar(key)),
                ("value".to_string(), value),
            ])
        })
        .collect();
    Value::new(
        LogicalType::map(LogicalType::VARCHAR, value_type),
        ValueData::List(items),
    )
}

fn to_variant(value: &Value) -> Result<Value> {
    let mut source = Vector::new(value.logical_type().clone(), 1);
    source.set_value(0, value)?;
    let mut result = Vector::new(LogicalType::new(LogicalTypeId::Variant), 1);
    crate::function::cast::cast_vector(&source, &mut result, 1, crate::function::cast::CastMode::Strict)?;
    Ok(result.get_value(0))
}

impl CopyOutputOptions {
    /// `WRITTEN_FILE_STATISTICS`: the names of what a COPY with RETURN_STATS returns.
    pub fn stats_names() -> Vec<String> {
        [
            "filename",
            "count",
            "file_size_bytes",
            "footer_size_bytes",
            "column_statistics",
            "partition_keys",
            "extra_info",
        ]
        .map(String::from)
        .to_vec()
    }

    fn stats_types() -> Vec<LogicalType> {
        let stats_map = LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR);
        vec![
            LogicalType::VARCHAR,
            LogicalType::BIGINT,
            LogicalType::BIGINT,
            LogicalType::BIGINT,
            LogicalType::map(LogicalType::VARCHAR, stats_map.clone()),
            stats_map,
            LogicalType::map(LogicalType::VARCHAR, LogicalType::new(LogicalTypeId::Variant)),
        ]
    }

    /// `ReturnStatistics`: a row for each file.
    pub fn stats_result(&self, files: &[WrittenFile]) -> Result<DataChunk> {
        let types = Self::stats_types();
        let mut columns: Vec<Vector> = types
            .iter()
            .map(|ty| Vector::new(ty.clone(), files.len().max(1)))
            .collect();
        for (row, file) in files.iter().enumerate() {
            let stats = &file.stats;
            let column_statistics = stats
                .column_statistics
                .iter()
                .map(|(name, column)| {
                    let entries = column
                        .iter()
                        .map(|(key, value)| Ok((key.clone(), Value::varchar(value.try_to_string()?))))
                        .collect::<Result<Vec<_>>>()?;
                    Ok((name.clone(), map_value(LogicalType::VARCHAR, entries)?))
                })
                .collect::<Result<Vec<_>>>()?;
            let partition_keys = match &file.partition_keys {
                Some(keys) => map_value(
                    LogicalType::VARCHAR,
                    keys.iter()
                        .map(|(k, v)| (k.clone(), Value::varchar(v.as_str())))
                        .collect(),
                )?,
                None => Value::null(types[5].clone()),
            };
            let extra_info = map_value(
                LogicalType::new(LogicalTypeId::Variant),
                vec![(
                    "row_group_count".to_string(),
                    to_variant(&Value::ubigint(stats.row_group_count))?,
                )],
            )?;
            let values = [
                Value::varchar(file.path.as_str()),
                Value::bigint(stats.row_count as i64),
                Value::bigint(stats.file_size_bytes as i64),
                Value::bigint(stats.footer_size_bytes as i64),
                map_value(
                    LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR),
                    column_statistics,
                )?,
                partition_keys,
                extra_info,
            ];
            for (column, value) in columns.iter_mut().zip(values.iter()) {
                column.set_value(row, value)?;
            }
        }
        // `ReturnNoFileStatistics`: with the columns, no file (WRITE_EMPTY_FILE false, or a PARTITION_BY without
        // rows) is still a row: no filename, no rows, and nothing else
        let rows = if files.is_empty() && self.column_types.is_some() {
            for column in columns.iter_mut() {
                let ty = column.logical_type().clone();
                column.set_value(0, &Value::null(ty))?;
            }
            columns[1].set_value(0, &Value::bigint(0))?;
            1
        } else {
            files.len()
        };
        self.push_column_types(&mut columns, rows)?;
        Ok(DataChunk::from_columns(columns, rows))
    }

    /// The types of what the COPY returns.
    pub fn types(&self) -> Vec<LogicalType> {
        let mut types = if self.return_stats {
            Self::stats_types()
        } else if self.return_files {
            vec![LogicalType::BIGINT, LogicalType::list(LogicalType::VARCHAR)]
        } else {
            vec![LogicalType::BIGINT]
        };
        if self.column_types.is_some() {
            types.push(column_types_type());
        }
        types
    }

    /// `ReturnColumnTypes`: the `columns` value as the last column of each of `rows` rows.
    fn push_column_types(&self, columns: &mut Vec<Vector>, rows: usize) -> Result<()> {
        if let Some(value) = &self.column_types {
            let mut vector = Vector::new(column_types_type(), rows.max(1));
            for row in 0..rows {
                vector.set_value(row, value)?;
            }
            columns.push(vector);
        }
        Ok(())
    }

    /// The row a COPY returns: the rows, and with RETURN_FILES the files.
    pub fn result(&self, rows: u64, files: &[String]) -> Result<DataChunk> {
        let mut columns = vec![Vector::new(LogicalType::BIGINT, 1)];
        columns[0].set_value(0, &Value::bigint(rows as i64))?;
        if self.return_files {
            let mut list = Vector::new(LogicalType::list(LogicalType::VARCHAR), 1);
            let mut sorted = files.to_vec();
            sorted.sort();
            let items = sorted.iter().map(|f| Value::varchar(f.as_str())).collect();
            list.set_value(0, &Value::list(LogicalType::VARCHAR, items)?)?;
            columns.push(list);
        }
        self.push_column_types(&mut columns, 1)?;
        Ok(DataChunk::from_columns(columns, 1))
    }
}

/// When a COPY TO starts a new file (`FILE_SIZE_BYTES`, `ROW_GROUPS_PER_FILE`), or writes one per thread
/// (`PER_THREAD_OUTPUT`): into the directory of the path.
#[derive(Debug, Clone)]
pub struct Rotation {
    pub file_size_bytes: Option<usize>,
    pub row_groups_per_file: Option<usize>,
    pub per_thread: bool,
    pub filename_pattern: String,
    pub extension: String,
}

impl Rotation {
    /// `PhysicalCopyRotateNow`: a file with data that reached a limit.
    pub fn rotate_now(&self, bytes: usize, row_groups: usize, has_data: bool) -> bool {
        has_data
            && (self.file_size_bytes.is_some_and(|limit| bytes >= limit)
                || self.row_groups_per_file.is_some_and(|limit| row_groups >= limit))
    }
}

/// `FilenamePattern::CreateFilename`: `{i}` is the number of the file, `{uuid}` (`{uuidv4}`) a new UUID, `{uuidv7}` one
/// of version 7; a pattern of neither
/// gets the number at its end.
pub fn file_name(directory: &str, pattern: &str, extension: &str, offset: usize) -> String {
    let has_placeholder = ["{i}", "{uuid}", "{uuidv4}", "{uuidv7}"]
        .iter()
        .any(|p| pattern.contains(p));
    let mut name = pattern.to_string();
    // only a pattern that is all literal gets the number at its end; an empty one is the bare extension
    if !has_placeholder && !pattern.is_empty() {
        name += "{i}";
    }
    let name = name.replace("{i}", &offset.to_string());
    let mut result = String::new();
    let mut rest = name.as_str();
    while let Some(at) = rest.find("{uuid") {
        result += &rest[..at];
        let end = rest[at..].find('}').map_or(rest.len(), |e| at + e + 1);
        result += &if &rest[at..end] == "{uuidv7}" {
            crate::function::generic::uuid_v7_text()
        } else {
            crate::function::generic::random_uuid_text()
        };
        rest = &rest[end..];
    }
    result += rest;
    format!("{directory}/{result}.{extension}")
}

/// `HivePartitioning::EscapeValue`: a value spelled like the NULL directory gets a directory of its own.
pub fn hive_escape_value(text: &str) -> String {
    let result = hive_escape(text);
    if !result.eq_ignore_ascii_case("__HIVE_DEFAULT_PARTITION__") {
        return result;
    }
    format!("%{:02X}{}", result.as_bytes()[0], &result[1..])
}

/// `HivePartitioning::Escape`
pub fn hive_escape(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => result.push(char::from(byte)),
            _ => result += &format!("%{byte:02X}"),
        }
    }
    result
}

/// The codec a `compression` option names, and the level of ZSTD.
pub fn parse_compression(name: &str, level: Option<i32>) -> Result<Codec> {
    Ok(match name.to_lowercase().as_str() {
        "uncompressed" | "none" => Codec::Uncompressed,
        "snappy" => Codec::Snappy,
        "gzip" => Codec::Gzip,
        "zstd" => Codec::Zstd(level.unwrap_or(3)),
        "brotli" => Codec::Brotli,
        "lz4" | "lz4_raw" => Codec::Lz4Raw,
        other => {
            return Err(Error::new(
                ErrorKind::Binder,
                format!("Expected uncompressed, snappy, gzip, zstd, lz4, lz4_raw or brotli, got {other}"),
            ));
        }
    })
}

/// `DelayedPartitionBuffers`: the rows of each partition, until there are enough to write.
#[derive(Debug, Default)]
pub struct PartitionBuffers {
    buffers: HashMap<String, (Vec<DataChunk>, usize)>,
    /// the directories, in the order their first rows came
    order: Vec<String>,
}

impl PartitionBuffers {
    /// Buffers `rows` of `chunk` for `directory`; the rows of the partition, once they reach `threshold`.
    pub fn add(
        &mut self,
        directory: &str,
        chunk: &DataChunk,
        rows: &[usize],
        threshold: usize,
    ) -> Result<Option<Vec<DataChunk>>> {
        if !self.buffers.contains_key(directory) {
            self.order.push(directory.to_string());
        }
        let (pieces, count) = self.buffers.entry(directory.to_string()).or_default();
        let rows: Vec<u32> = rows.iter().map(|&row| row as u32).collect();
        append_rows(pieces, chunk, &rows);
        *count += rows.len();
        if *count < threshold.max(1) {
            return Ok(None);
        }
        *count = 0;
        Ok(Some(std::mem::take(pieces)))
    }

    /// The rows still buffered, by directory in the order they came.
    pub fn drain(&mut self) -> Vec<(String, Vec<DataChunk>)> {
        let order = std::mem::take(&mut self.order);
        order
            .into_iter()
            .filter_map(|directory| {
                let (pieces, _) = self.buffers.remove(&directory)?;
                (!pieces.is_empty()).then_some((directory, pieces))
            })
            .collect()
    }
}

/// Appends `rows` of `chunk` to `pieces`, filling the last piece before starting another (`ColumnDataCollection`).
pub fn append_rows(pieces: &mut Vec<DataChunk>, chunk: &DataChunk, rows: &[u32]) {
    let mut done = 0;
    while done < rows.len() {
        if pieces.last().is_none_or(|piece| piece.len() >= piece.capacity()) {
            pieces.push(DataChunk::new(&chunk.types()));
        }
        let piece = pieces.last_mut().expect("just pushed");
        let at = piece.len();
        let take = (piece.capacity() - at).min(rows.len() - done);
        let sel = pintaildb_common::vector::SelectionVector::from_vec(rows[done..done + take].to_vec());
        for column in 0..chunk.column_count() {
            piece.column_mut(column).copy_from(
                chunk.column(column),
                &sel,
                take,
                at,
                pintaildb_common::vector::StringCopy::Deep,
            );
        }
        piece.set_len(at + take);
        done += take;
    }
}

/// The files a COPY TO has open, and how many each directory got (`last_file_offset`).
#[derive(Debug)]
pub struct OutputFiles<W> {
    pub open: HashMap<String, W>,
    pub offsets: HashMap<String, usize>,
    /// the folder of each partition, where it is not the one of its name ([`partition_folder`])
    folders: HashMap<String, String>,
    pub created: usize,
    /// the paths of the files, in the order they were created
    pub paths: Vec<String>,
    /// the keys of the open files, in the order they were opened
    pub opened: Vec<String>,
}

impl<W> Default for OutputFiles<W> {
    fn default() -> Self {
        Self {
            open: HashMap::new(),
            offsets: HashMap::new(),
            folders: HashMap::new(),
            created: 0,
            paths: Vec::new(),
            opened: Vec::new(),
        }
    }
}

/// The folder for the partition `directory` of `target`, which it creates. Many file systems of Macs and Windows take
/// `k=a` and `k=A` for the same folder, where the files of one partition would replace those of the other, and all rows
/// would read as `a`. The value of the second one is then written as the codes of its bytes, `k=%41`, which reads as `A`.
fn partition_folder(target: &str, directory: &str) -> Result<String> {
    let parts = directory.strip_prefix(target).and_then(|rest| rest.strip_prefix('/'));
    let Some(parts) = parts.filter(|_| !pintaildb_common::file_system::is_remote(target)) else {
        super::file_system::create_directory_all(directory)?;
        return Ok(directory.to_string());
    };
    let mut folder = target.to_string();
    for part in parts.split('/') {
        let path = format!("{folder}/{part}");
        super::file_system::create_directory_all(&path)?;
        folder = match name_on_disk(&path).filter(|name| name != part) {
            None => path,
            Some(name) => match part.split_once('=') {
                Some((key, value)) => {
                    let codes: String = super::csv::hive_unescape(value)
                        .bytes()
                        .map(|byte| format!("%{byte:02X}"))
                        .collect();
                    let path = format!("{folder}/{key}={codes}");
                    super::file_system::create_directory_all(&path)?;
                    path
                }
                // PARTITION_PATH gives any names: the folder is shared, and its files are numbered on
                None => format!("{folder}/{name}"),
            },
        };
    }
    Ok(folder)
}

/// The name of the folder `path` as the file system has it; `None` for a link, and where it can't tell.
fn name_on_disk(path: &str) -> Option<String> {
    if std::fs::symlink_metadata(path).ok()?.is_symlink() {
        return None;
    }
    let path = std::fs::canonicalize(path).ok()?;
    Some(path.file_name()?.to_str()?.to_string())
}

/// How many partitions are written at a time once all rows are there. Whatever `partitioned_write_max_open_files` says,
/// there may be more of them than a process can have files open.
pub(super) const LAST_DIRECTORIES: usize = 64;

impl<W> OutputFiles<W> {
    /// Opens `writer` for `key`; with more than `limit` open, takes out those opened first, to be closed.
    pub fn insert_limited(&mut self, key: String, writer: W, limit: Option<usize>) -> Vec<W> {
        self.opened.retain(|k| *k != key && self.open.contains_key(k));
        self.opened.push(key.clone());
        self.open.insert(key, writer);
        let mut evicted = Vec::new();
        let Some(limit) = limit else {
            return evicted;
        };
        while self.open.len() > limit.max(1) && self.opened.len() > 1 {
            let oldest = self.opened.remove(0);
            if let Some(writer) = self.open.remove(&oldest) {
                evicted.push(writer);
            }
        }
        evicted
    }

    /// The path of the next file of `directory` (`""` for the target itself).
    pub fn next_path(
        &mut self,
        target: &str,
        directory: &str,
        partitioning: Option<&Partitioning>,
        rotation: Option<&Rotation>,
    ) -> Result<String> {
        self.created += 1;
        let path = self.path_of(target, directory, partitioning, rotation)?;
        self.paths.push(path.clone());
        Ok(path)
    }

    fn path_of(
        &mut self,
        target: &str,
        directory: &str,
        partitioning: Option<&Partitioning>,
        rotation: Option<&Rotation>,
    ) -> Result<String> {
        match (partitioning, rotation) {
            (Some(partitioning), _) => {
                let (directory, offset_key) = if partitioning.hive_file_pattern {
                    if !self.folders.contains_key(directory) {
                        self.folders
                            .insert(directory.to_string(), partition_folder(target, directory)?);
                    }
                    let folder = self.folders[directory].as_str();
                    (folder, folder)
                } else {
                    (target, "")
                };
                let offset = self.offsets.entry(offset_key.to_string()).or_insert(0);
                let path = partitioning.create_file_path_at(directory, *offset)?;
                *offset += 1;
                Ok(path)
            }
            (None, Some(rotation)) => {
                let offset = self.offsets.entry(String::new()).or_insert(0);
                let path = file_name(target, &rotation.filename_pattern, &rotation.extension, *offset);
                *offset += 1;
                Ok(path)
            }
            (None, None) => Ok(target.to_string()),
        }
    }
}

/// `is_min_value_exact` / `is_max_value_exact`, which a file sets only with the bound itself.
fn exact_or_null(stats: Option<&Statistics>, min: bool) -> String {
    match stats {
        Some(stats) if min && stats.min_bytes_opt().is_some() => stats.min_is_exact().to_string(),
        Some(stats) if !min && stats.max_bytes_opt().is_some() => stats.max_is_exact().to_string(),
        _ => "NULL::BOOLEAN".to_string(),
    }
}

fn sql_text(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn sql_or_null(text: Option<String>) -> String {
    text.map_or("NULL".to_string(), |t| sql_text(&t))
}

fn sql_number(number: Option<i64>) -> String {
    number.map_or("NULL".to_string(), |n| n.to_string())
}

fn read_metadata(path: &str) -> Result<(ParquetMetaData, u64)> {
    if let Some(metadata) = cached_metadata(path)
        && let Some((len, _)) = file_version(path)
    {
        return Ok((metadata.as_ref().clone(), len));
    }
    parse_metadata(path)
}

/// [`read_metadata`] without a copy of a footer from the cache.
/// With the version of the file it is of, if that is known.
fn read_metadata_shared(path: &str) -> Result<(Arc<ParquetMetaData>, u64, Option<Arc<SeenVersion>>)> {
    if let Some((len, modified, metadata)) = cached_footer(path) {
        // (of a remote file the cache does not know the ETag)
        let version = (!pintaildb_common::file_system::is_remote(path)).then(|| {
            Arc::new(SeenVersion {
                size: len,
                tag: String::new(),
                last_modified: modified,
            })
        });
        return Ok((metadata, len, version));
    }
    let file = PrefetchFile::open(path)?;
    let (metadata, len) = parse_metadata_on(&file, path)?;
    Ok((Arc::new(metadata), len, file.version().cloned()))
}

/// The footers of the files of a scan, by path: each is parsed once for the query, and what binds, plans and reads
/// the scan uses it from here (C++ keeps the reader it opened at bind for the scan, and one reader per file after).
/// A scan's data is made by each bind of the query, a prepared statement's too, so a file that changes between two
/// runs is read again.
#[derive(Clone, Default)]
pub struct Footers(Arc<Mutex<HashMap<String, Footer>>>);

/// The statistics of a scan's columns from the footers of its files ([`file_scan_statistics`]), by column, worked
/// out once for the query: statistics propagation and the estimates of join ordering, of the join filters and of
/// compressed materialization each asked for them, and of a wide file they were most of a short query's time. Kept
/// for the files they are of: filters that leave files out make others.
#[derive(Clone, Default)]
pub struct StatisticsMemo(Arc<Mutex<MemoizedStatistics>>);

#[derive(Default)]
struct MemoizedStatistics {
    files: Option<crate::execution::multi_file::FileList>,
    files_for_stats: usize,
    columns: HashMap<usize, Option<crate::catalog::ColumnStatistics>>,
    /// by column, [`scan_distinct_counts`] of these files, or of the first of them
    distinct: Option<(
        crate::execution::multi_file::FileList,
        usize,
        HashMap<usize, Option<u64>>,
    )>,
    /// what comes after the files' columns (`file_row_number`), once worked out
    after: Option<Vec<Option<crate::catalog::ColumnStatistics>>>,
}

impl std::fmt::Debug for StatisticsMemo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // nothing of what was worked out: `scalar_aggregate_merger` tells scans apart by what this prints
        f.write_str("StatisticsMemo")
    }
}

/// The footer of a file of a scan: the length of the file and the footer, and, once a reader was opened on it, the
/// footer as [`open_builder_on`] checked and fixed it, for the readers after.
#[derive(Clone)]
struct Footer {
    len: u64,
    /// which version of the file it is of, if that is known: every open of the file for the query has to find the same
    version: Option<Arc<SeenVersion>>,
    metadata: Arc<ParquetMetaData>,
    reader: Option<parquet::arrow::arrow_reader::ArrowReaderMetadata>,
    blooms: BloomVerdicts,
}

impl Footer {
    /// Whether `other` puts the same columns in the same places with the same statistics.
    fn says_the_same(&self, other: &ParquetMetaData) -> bool {
        *self.metadata == *other
    }
}

/// By where a bloom filter is in its file and the hashes it was asked for, whether it has none of them: what the scan
/// read is not read again for the profiler's count of the row groups.
type BloomVerdicts = Arc<Mutex<HashMap<(u64, Vec<u64>), bool>>>;

impl std::fmt::Debug for Footers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // nothing of what was parsed: `scalar_aggregate_merger` tells scans apart by what this prints
        f.write_str("Footers")
    }
}

impl Footers {
    /// The footer of the file at `path` and the file's length, parsed the first time it is asked for.
    pub fn metadata(&self, path: &str) -> Result<(Arc<ParquetMetaData>, u64)> {
        if let Some(footer) = self.0.lock().get(path) {
            return Ok((Arc::clone(&footer.metadata), footer.len));
        }
        // parsed outside the lock: threads that open other files at once don't wait for this one
        let (metadata, len, version) = read_metadata_shared(path)?;
        let mut footers = self.0.lock();
        // another thread may have parsed it meanwhile
        let footer = footers.entry(path.to_string()).or_insert_with(|| Footer {
            len,
            version: version.clone(),
            metadata: Arc::clone(&metadata),
            reader: None,
            blooms: BloomVerdicts::default(),
        });
        if let Err(changed) = file_versions::check(path, footer.version.as_deref(), version.as_deref())
            && !footer.says_the_same(&metadata)
        {
            return Err(changed);
        }
        Ok((Arc::clone(&footer.metadata), footer.len))
    }

    /// The files whose footers are here, with the version each is of, if that is known.
    pub fn versions(&self) -> Vec<(String, SeenVersion)> {
        let footers = self.0.lock();
        footers
            .iter()
            .filter_map(|(path, footer)| Some((path.clone(), footer.version.as_deref()?.clone())))
            .collect()
    }

    /// `error` of a read, or where it is of a local file that is no longer the one whose footer is here, what
    /// became of that: what the read found instead of its pages says nothing to anyone.
    fn error_of_read(&self, error: Error) -> Error {
        let named: Vec<(String, SeenVersion)> = self
            .versions()
            .into_iter()
            .filter(|(path, _)| error.message.contains(path.as_str()))
            .collect();
        let replaced = named.into_iter().find(|(path, version)| {
            let now = SeenVersion::at(path);
            file_versions::check(path, Some(version), now.as_ref()).is_err()
                // (one that has no footer to read now is another)
                && !PrefetchFile::open_unlogged(path).is_ok_and(|input| self.still_true(&input, path))
        });
        replaced.map_or(error, |(path, _)| file_versions::changed(&path))
    }

    /// Whether the footer that is here of the file at `path` is also that of `input`, another version of the file: one
    /// that was only touched, or written again as it was. What the query knows of the file is then true of it too.
    fn still_true(&self, input: &PrefetchFile, path: &str) -> bool {
        let Some(footer) = self.0.lock().get(path).cloned() else {
            return false;
        };
        // a footer here is as it was parsed, or as `open_builder_on` leaves it
        parse_metadata_on(input, path).is_ok_and(|(metadata, _)| footer.says_the_same(&metadata))
            || open_builder_on(input, path).is_ok_and(|builder| footer.says_the_same(builder.metadata()))
    }

    /// Fails if `input` has another file open than the one at `path` whose footer is here ([`Footers::still_true`]).
    fn check_version(&self, input: &PrefetchFile, path: &str) -> Result<()> {
        let now = input.version();
        let before = match self.0.lock().get(path) {
            Some(footer) => footer.version.clone(),
            None => return Ok(()),
        };
        file_versions::check(path, before.as_deref(), now.map(|now| &**now)).or_else(|changed| {
            if !self.still_true(input, path) {
                return Err(changed);
            }
            if let Some(footer) = self.0.lock().get_mut(path) {
                footer.version = now.cloned();
            }
            Ok(())
        })
    }

    /// What the bloom filters of the file at `path` said so far.
    fn blooms(&self, path: &str) -> BloomVerdicts {
        let footers = self.0.lock();
        footers
            .get(path)
            .map(|footer| Arc::clone(&footer.blooms))
            .unwrap_or_default()
    }

    /// [`open_builder_on`] of the file at `path` through `input`: the first one parses and checks the footer, and
    /// those after start from it.
    fn builder_on(&self, input: &PrefetchFile, path: &str) -> Result<ParquetRecordBatchReaderBuilder<PrefetchFile>> {
        self.check_version(input, path)?;
        let known = self.0.lock().get(path).and_then(|footer| footer.reader.clone());
        if let Some(reader) = known {
            return Ok(ParquetRecordBatchReaderBuilder::new_with_metadata(
                input.clone(),
                reader,
            ));
        }
        let builder = open_builder_on(input, path)?;
        let reader = parquet::arrow::arrow_reader::ArrowReaderMetadata::try_new(
            Arc::clone(builder.metadata()),
            parquet::arrow::arrow_reader::ArrowReaderOptions::new(),
        )
        .ok();
        let len = parquet::file::reader::Length::len(input);
        let mut footer = Footer {
            len,
            version: input.version().cloned(),
            metadata: Arc::clone(builder.metadata()),
            reader,
            blooms: self.blooms(path),
        };
        let mut footers = self.0.lock();
        // another thread may have opened it meanwhile
        if let Some(before) = footers.get(path) {
            if let Err(changed) = file_versions::check(path, before.version.as_deref(), footer.version.as_deref())
                && !before.says_the_same(&footer.metadata)
            {
                return Err(changed);
            }
            footer.version = footer.version.or_else(|| before.version.clone());
        }
        footers.insert(path.to_string(), footer);
        drop(footers);
        Ok(builder)
    }
}

/// The footer of the file at `path`, parsed, and the file's length.
fn parse_metadata(path: &str) -> Result<(ParquetMetaData, u64)> {
    parse_metadata_on(&PrefetchFile::open(path)?, path)
}

/// [`parse_metadata`] through `file`.
fn parse_metadata_on(file: &PrefetchFile, path: &str) -> Result<(ParquetMetaData, u64)> {
    let size = parquet::file::reader::Length::len(file);
    let options = parquet::file::metadata::ParquetMetaDataOptions::new().with_encoding_stats_as_mask(false);
    let metadata = guarded(path, || {
        ParquetMetaDataReader::new()
            .with_metadata_options(Some(options.clone()))
            .parse_and_finish(file)
            .map_err(|e| read_error(path, "Invalid Parquet file", e))
    })
    .or_else(|error| lenient_metadata(file, Some(&options)).ok_or(error))?;
    Ok((metadata, size))
}

/// What statistics say, as text: smallest, largest, NULLs and distinct values.
fn statistics_text(stats: &Statistics) -> (Option<String>, Option<String>, Option<i64>, Option<i64>) {
    fn shown<T: ToString>(min: Option<&T>, max: Option<&T>) -> (Option<String>, Option<String>) {
        (min.map(T::to_string), max.map(T::to_string))
    }
    let bytes = |value: Option<&[u8]>| value.map(|b| String::from_utf8_lossy(b).into_owned());
    let (min, max) = match stats {
        Statistics::Boolean(s) => shown(s.min_opt(), s.max_opt()),
        Statistics::Int32(s) => shown(s.min_opt(), s.max_opt()),
        Statistics::Int64(s) => shown(s.min_opt(), s.max_opt()),
        Statistics::Float(s) => shown(s.min_opt(), s.max_opt()),
        Statistics::Double(s) => shown(s.min_opt(), s.max_opt()),
        Statistics::Int96(_) => (None, None),
        Statistics::ByteArray(s) => (
            bytes(s.min_opt().map(|v| v.data())),
            bytes(s.max_opt().map(|v| v.data())),
        ),
        Statistics::FixedLenByteArray(s) => (
            bytes(s.min_opt().map(|v| v.data())),
            bytes(s.max_opt().map(|v| v.data())),
        ),
    };
    (
        min,
        max,
        stats.null_count_opt().map(|n| n as i64),
        stats.distinct_count_opt().map(|n| n as i64),
    )
}

/// A row group's rows, the zones of its columns, and whether their bounds are exact.
pub type PartitionStatistics = (u64, Vec<Option<crate::catalog::ColumnZone>>, bool);

/// `ParquetReader::GetPartitionStats` of the files of a scan: per row group, its rows, the zone of each column
/// of the file, and whether all the columns' bounds are exact (`ParquetPartitionRowGroup::MinMaxIsExact`).
pub fn partition_statistics(scan: &ParquetScanData) -> Option<Vec<PartitionStatistics>> {
    // one file, or several whose footers the metadata cache keeps
    let single = matches!(scan.files.count(2), Ok((1, true)));
    if !single && !scan.metadata_cache {
        return None;
    }
    let files = scan.files.all().ok()?;
    let cached = scan.metadata_cache && files.iter().all(|file| cached_metadata(file).is_some());
    if !single && !cached {
        return None;
    }
    let mut groups = Vec::new();
    for file in &files {
        groups.extend(file_partition_statistics(scan, file)?);
    }
    Some(groups)
}

/// [`partition_statistics`] of the row groups of one file.
fn file_partition_statistics(scan: &ParquetScanData, file: &str) -> Option<Vec<PartitionStatistics>> {
    let (metadata, _) = scan.footers.metadata(file).ok()?;
    let top = TopLeaves::of(&metadata);
    let leaves: Vec<Option<usize>> = (0..scan.names.len())
        .map(|column| statistics_leaf(scan, &metadata, &top, column, file))
        .collect();
    let groups = metadata
        .row_groups()
        .iter()
        .map(|group| {
            let zones = leaves
                .iter()
                .enumerate()
                .map(|(at, leaf)| {
                    group_zone(
                        &metadata,
                        group,
                        (*leaf)?,
                        &scan.types[at],
                        scan.page_pruning.can_have_nan,
                    )
                    .filter(|z| !z.unknown)
                })
                .collect();
            let exact = leaves.iter().zip(&scan.types).all(|(leaf, ty)| {
                // (a max that is NaN only because the column may hold one is no value of it)
                let open =
                    scan.page_pruning.can_have_nan && matches!(ty.id(), LogicalTypeId::Float | LogicalTypeId::Double);
                leaf.and_then(|leaf| group.column(leaf).statistics())
                    .is_some_and(|s| s.min_is_exact() && s.max_is_exact() && (!open || s.nan_count_opt().is_some()))
            });
            (group.num_rows().max(0) as u64, zones, exact)
        })
        .collect();
    Some(groups)
}

/// `MultiFileFunction::MultiFileCardinality`'s `max_cardinality`: the rows of the row groups of each
/// file it opened (`ReadSingleParquetFileCardinality`; the footer's total is not what the scan
/// reads), which is the one file, or all of them with `union_by_name`.
pub fn scan_max_cardinality(scan: &ParquetScanData) -> Option<u64> {
    if !all_files_opened(scan) {
        return None;
    }
    let files = scan.files.all().ok()?;
    if files.is_empty() {
        return None;
    }
    files.iter().try_fold(0u64, |total, file| {
        let (metadata, _) = scan.footers.metadata(file).ok()?;
        metadata.row_groups().iter().try_fold(total, |total, group| {
            total.checked_add(u64::try_from(group.num_rows()).ok()?)
        })
    })
}

/// The rows of a file as its footer says. Some writers say that the file has none, but give the rows of its row groups.
fn footer_rows(metadata: &ParquetMetaData) -> u64 {
    let of_groups = (metadata.row_groups().iter()).fold(0i64, |sum, group| sum.saturating_add(group.num_rows().max(0)));
    metadata.file_metadata().num_rows().max(of_groups) as u64
}

/// `MultiFileCardinality`: the rows of the one file, or of all files when the bind opened them all; otherwise
/// `ParquetMultiFileInfo::GetCardinality`, the rows of the first for each file, at least 1000 (there are no file
/// sizes to tell more by).
pub fn scan_cardinality(scan: &ParquetScanData) -> Option<u64> {
    // `ExplicitCardinality`: the rows the caller says the whole scan has
    if let Some(rows) = scan.explicit_cardinality.filter(|rows| *rows > 0) {
        return Some(rows);
    }
    let Some(first) = scan.files.first().ok()? else {
        return Some(0);
    };
    let (metadata, _) = scan.footers.metadata(&first).ok()?;
    let rows = footer_rows(&metadata);
    if matches!(scan.files.count(2), Ok((1, true))) {
        return Some(rows);
    }
    // the files opened at bind: their footers' totals
    if all_files_opened(scan) {
        let mut total = 0u64;
        for file in &scan.files.all().ok()? {
            let (metadata, _) = scan.footers.metadata(file).ok()?;
            total = total.checked_add(footer_rows(&metadata))?;
        }
        return Some(total);
    }
    // `GetFileCount(500)`: past 500 files not all listed, probably twice as many
    let (found, all) = scan.files.count(500).ok()?;
    let files = if all { found } else { found * 2 };
    Some(rows.max(1000) * files as u64)
}

/// Whether the bind opened every file of the scan (`union_readers` of them all): one file, `union_by_name`, or no
/// more than `maximum_files_for_stats`. Only then do their statistics and row counts describe the scan.
fn all_files_opened(scan: &ParquetScanData) -> bool {
    if scan.union_by_name {
        return true;
    }
    // the files are counted as far as it takes to tell, not listed whole
    let opened = scan.files_for_stats.max(1);
    matches!(scan.files.count(opened + 1), Ok((found, true)) if found <= opened)
}

/// `ParquetFileMetadataCache` in the `ObjectCache`: the footers of the files read with `parquet_metadata_cache`, by
/// path, with the size and modification time they were read at.
type MetadataCache = HashMap<String, (u64, Option<i64>, Arc<ParquetMetaData>)>;
static METADATA_CACHE: std::sync::LazyLock<Mutex<MetadataCache>> = std::sync::LazyLock::new(Default::default);

/// By file, the size and modification time it had when [`footer_error`] found nothing wrong in its footer: that
/// check reads the footer again, as a tree of values, which took longer than the crate's own parse of it, at every
/// open of the file (the binder's, the statistics', each scan's). What it says depends only on the file's bytes.
static FOOTERS_CHECKED: std::sync::LazyLock<Mutex<HashMap<String, (u64, i64)>>> =
    std::sync::LazyLock::new(Default::default);

/// Whether [`footer_error`] found nothing wrong in the footer of the file at `path` as it is now.
fn footer_checked(path: &str) -> bool {
    let Some((len, Some(modified))) = file_version(path) else {
        return false;
    };
    FOOTERS_CHECKED.lock().get(&cache_key(path)) == Some(&(len, modified))
}

/// Notes that [`footer_error`] found nothing wrong in the footer of the file at `path` as it is now, where its
/// size and modification time are known.
fn mark_footer_checked(path: &str) {
    if let Some((len, Some(modified))) = file_version(path) {
        let mut checked = FOOTERS_CHECKED.lock();
        // a bound on what is kept: a scan of many files starts again
        if checked.len() >= 4096 {
            checked.clear();
        }
        checked.insert(cache_key(path), (len, modified));
    }
}

/// The size and modification time of the file at `path`, which tell whether a kept footer is still its: of a
/// remote file the cache holds and does not validate, those it was cached at (the file is not opened).
fn file_version(path: &str) -> Option<(u64, Option<i64>)> {
    if let Some(cached) = crate::execution::file_system::cached_file_stats(path) {
        return Some(cached);
    }
    let stats = crate::execution::file_system::file_stats(path)?;
    Some((stats.size, stats.last_modified))
}

/// The file a path names, however it is spelled.
fn cache_key(path: &str) -> String {
    std::fs::canonicalize(path).map_or_else(|_| path.to_string(), |p| p.to_string_lossy().into_owned())
}

/// The footer kept of the file at `path`, if the file did not change since.
fn cached_metadata(path: &str) -> Option<Arc<ParquetMetaData>> {
    cached_footer(path).map(|(_, _, metadata)| metadata)
}

/// [`cached_metadata`], with the size and modification time of the file it is of.
fn cached_footer(path: &str) -> Option<(u64, Option<i64>, Arc<ParquetMetaData>)> {
    let (len, modified) = file_version(path)?;
    let cache = METADATA_CACHE.lock();
    let (cached_len, cached_modified, metadata) = cache.get(&cache_key(path))?;
    (*cached_len == len && *cached_modified == modified).then(|| (len, modified, Arc::clone(metadata)))
}

/// Keeps the footer of the file at `path`.
fn cache_metadata(path: &str, metadata: Arc<ParquetMetaData>) {
    if let Some((len, modified)) = file_version(path) {
        METADATA_CACHE.lock().insert(cache_key(path), (len, modified, metadata));
    }
}

/// `ParquetReader::ReadStatistics` over the files of a scan: what the footers say of each column from the
/// files, `None` where they don't say it.
pub fn scan_statistics(scan: &ParquetScanData) -> Vec<Option<crate::catalog::ColumnStatistics>> {
    scan_statistics_of(scan, None)
}

/// [`scan_statistics`] of the columns `wanted` says (all without it): the others are `None`, unknown.
pub fn scan_statistics_of(
    scan: &ParquetScanData,
    wanted: Option<&[bool]>,
) -> Vec<Option<crate::catalog::ColumnStatistics>> {
    let mut result = file_scan_statistics(scan, wanted);
    // `MultiFileOptions::GetColumnStatistics`: what is given is claimed, of the target domain, the rest unknown
    for (column, statistics) in &scan.explicit_statistics {
        if *column >= result.len() {
            result.resize(*column + 1, None);
        }
        result[*column] = Some(statistics.clone());
    }
    result
}

fn file_scan_statistics(
    scan: &ParquetScanData,
    wanted: Option<&[bool]>,
) -> Vec<Option<crate::catalog::ColumnStatistics>> {
    let columns = scan.names.len();
    if scan.initial_reader_pruned || !all_files_opened(scan) {
        return vec![None; columns];
    }
    let wants = |column: usize| wanted.is_none_or(|wanted| wanted.get(column).copied().unwrap_or(true));
    // the columns wanted that the memo does not have for these files, where something is to be worked out
    let missing: Option<Vec<bool>> = {
        let mut memo = scan.statistics.0.lock();
        let same = memo.files.as_ref().is_some_and(|files| files.same(&scan.files));
        if !same || memo.files_for_stats != scan.files_for_stats {
            *memo = MemoizedStatistics {
                files: Some(scan.files.clone()),
                files_for_stats: scan.files_for_stats,
                distinct: memo.distinct.take(),
                ..Default::default()
            };
        }
        let missing: Vec<bool> = (0..columns)
            .map(|column| wants(column) && !memo.columns.contains_key(&column))
            .collect();
        (memo.after.is_none() || missing.iter().any(|&missing| missing)).then_some(missing)
    };
    if let Some(missing) = missing {
        let mut computed = compute_file_scan_statistics(scan, &missing);
        let after = computed.split_off(columns.min(computed.len()));
        let mut memo = scan.statistics.0.lock();
        if memo.files.as_ref().is_some_and(|files| files.same(&scan.files)) {
            for (column, statistics) in computed.into_iter().enumerate().filter(|(column, _)| missing[*column]) {
                memo.columns.insert(column, statistics);
            }
            memo.after = Some(after);
        }
    }
    let memo = scan.statistics.0.lock();
    let mut result: Vec<_> = (0..columns)
        .map(|column| match wants(column) {
            true => memo.columns.get(&column).cloned().flatten(),
            false => None,
        })
        .collect();
    result.extend(memo.after.iter().flatten().cloned());
    result
}

/// About how many distinct values the columns `wanted` says (all without it) have in the files of a scan, from the
/// counts that writers store for row groups with a dictionary: `None` for a column without any, and the others.
/// Of several files of which the bind opened only the first, as many for each as that one has, like [`scan_cardinality`].
pub fn scan_distinct_counts(scan: &ParquetScanData, wanted: Option<&[bool]>) -> Vec<Option<u64>> {
    let columns = scan.names.len();
    let unknown = vec![None; columns];
    if scan.initial_reader_pruned {
        return unknown;
    }
    let wants = |column: usize| wanted.is_none_or(|wanted| wanted.get(column).copied().unwrap_or(true));
    let of_these = |distinct: &(crate::execution::multi_file::FileList, usize, _)| {
        distinct.0.same(&scan.files) && distinct.1 == scan.files_for_stats
    };
    let missing: Vec<usize> = {
        let mut memo = scan.statistics.0.lock();
        memo.distinct = memo.distinct.take().filter(|distinct| of_these(distinct));
        let has = |column: usize| {
            memo.distinct
                .as_ref()
                .is_some_and(|(_, _, counts)| counts.contains_key(&column))
        };
        (0..columns).filter(|&column| wants(column) && !has(column)).collect()
    };
    if !missing.is_empty() {
        let counts = compute_distinct_counts(scan, &missing);
        let mut memo = scan.statistics.0.lock();
        let (_, _, known) = memo
            .distinct
            .get_or_insert_with(|| (scan.files.clone(), scan.files_for_stats, HashMap::new()));
        known.extend(missing.into_iter().zip(counts));
    }
    let memo = scan.statistics.0.lock();
    let Some((_, _, counts)) = &memo.distinct else {
        return unknown;
    };
    (0..columns)
        .map(|column| counts.get(&column).copied().flatten().filter(|_| wants(column)))
        .collect()
}

/// [`scan_distinct_counts`] of `columns` worked out of the footers.
fn compute_distinct_counts(scan: &ParquetScanData, columns: &[usize]) -> Vec<Option<u64>> {
    let mut counts = vec![DistinctCounts::default(); columns.len()];
    let opened = match all_files_opened(scan) {
        true => scan.files.all().map(|files| (files, 1)),
        // (the number of files as `scan_cardinality` has it)
        false => scan.files.first().and_then(|first| {
            let (found, all) = scan.files.count(500)?;
            Ok((first.into_iter().collect(), if all { found } else { found * 2 }))
        }),
    };
    let Ok((files, times)) = opened else {
        return vec![None; columns.len()];
    };
    for path in &files {
        let Ok((metadata, _)) = scan.footers.metadata(path) else {
            return vec![None; columns.len()];
        };
        let top = TopLeaves::of(&metadata);
        for (counts, &column) in counts.iter_mut().zip(columns) {
            let leaf = statistics_leaf(scan, &metadata, &top, column, path);
            for group in metadata.row_groups() {
                let rows = group.num_rows().max(0) as u64;
                match leaf.and_then(|leaf| group.column(leaf).statistics()) {
                    Some(statistics) => {
                        let bounds = match (statistics.min_bytes_opt(), statistics.max_bytes_opt()) {
                            (Some(min), Some(max)) if statistics.min_is_exact() && statistics.max_is_exact() => {
                                Some((min, max))
                            }
                            _ => None,
                        };
                        let nulls = statistics.null_count_opt().unwrap_or(0);
                        counts.add(rows.saturating_sub(nulls), statistics.distinct_count_opt(), bounds);
                    }
                    None => counts.add(rows, None, None),
                }
            }
        }
    }
    counts
        .into_iter()
        .map(|counts| Some(counts.total()?.saturating_mul(times as u64)))
        .collect()
}

/// Whether the scan is likely to work out groups of its columns `groups` itself, by the entries of their dictionaries
/// ([`ScanAggregate`]): the counts of distinct values in the footer of its first file say that each row group has few
/// enough combinations of them. Not where a row group of it has no such count, as then nothing says that a column has a
/// dictionary.
pub(crate) fn groups_by_dictionaries(scan: &ParquetScanData, groups: &[usize]) -> bool {
    let Ok(Some(path)) = scan.files.first() else {
        return false;
    };
    let Ok((metadata, _)) = scan.footers.metadata(&path) else {
        return false;
    };
    let top = TopLeaves::of(&metadata);
    let leaves: Option<Vec<usize>> = groups
        .iter()
        .map(|&column| statistics_leaf(scan, &metadata, &top, column, &path))
        .collect();
    let Some(leaves) = leaves else {
        return false;
    };
    metadata.row_groups().iter().all(|group| {
        let combinations = leaves.iter().try_fold(1usize, |combinations, &leaf| {
            let statistics = group.column(leaf).statistics()?;
            // NULL is one more entry; a row group of only NULLs has a dictionary of none
            let entries = match statistics.distinct_count_opt() {
                Some(distinct) if distinct > 0 => usize::try_from(distinct).ok()?,
                _ if statistics.null_count_opt() == Some(group.num_rows().max(0) as u64) => 0,
                _ => return None,
            };
            combinations.checked_mul(entries.checked_add(1)?)
        });
        combinations.is_some_and(|combinations| combinations <= native::MAX_COMBINATIONS)
    })
}

/// The distinct values of a column over its row groups. Their sum is the most there can be. Row groups that begin and
/// end with the same values are taken to have the same ones: a column of a few values has all of them in each, while
/// those of one whose values change along the file differ in their bounds too.
#[derive(Debug, Default, Clone)]
struct DistinctCounts {
    /// whether a row group said how many it has
    counted: bool,
    /// of row groups without bounds
    apart: u64,
    /// by least and greatest value, the most that a row group with them has
    by_bounds: HashMap<(Vec<u8>, Vec<u8>), u64>,
}

impl DistinctCounts {
    /// Adds a row group of `values` values that are not NULL, `distinct` different ones if it says.
    fn add(&mut self, values: u64, distinct: Option<u64>, bounds: Option<(&[u8], &[u8])>) {
        if values == 0 {
            return;
        }
        // none in a row group that has values is no count
        let distinct = distinct.filter(|&distinct| distinct > 0);
        self.counted |= distinct.is_some();
        // without one, each value can be another
        let most = distinct.map_or(values, |distinct| distinct.min(values));
        match (distinct, bounds) {
            (Some(_), Some((min, max))) => {
                let same = self.by_bounds.entry((min.to_vec(), max.to_vec())).or_default();
                *same = most.max(*same);
            }
            _ => self.apart = self.apart.saturating_add(most),
        }
    }

    fn total(self) -> Option<u64> {
        let total = self
            .by_bounds
            .values()
            .fold(self.apart, |total, &most| total.saturating_add(most));
        self.counted.then_some(total)
    }
}

/// [`file_scan_statistics`] worked out of the footers, of the columns `wanted` says (the others `None`).
fn compute_file_scan_statistics(
    scan: &ParquetScanData,
    wanted: &[bool],
) -> Vec<Option<crate::catalog::ColumnStatistics>> {
    let wanted = Some(wanted);
    let unknown = vec![None; scan.names.len()];
    let mut result: Vec<Option<crate::catalog::ColumnStatistics>> = Vec::new();
    let mut first = true;
    let mut most_rows: i64 = 0;
    let Ok(files) = scan.files.all() else {
        return unknown;
    };
    for path in &files {
        let Ok((metadata, _)) = scan.footers.metadata(path) else {
            return unknown;
        };
        // an empty file of several has no statistics, and no values the merged bounds must cover
        let rows: i64 = metadata.row_groups().iter().map(|group| group.num_rows()).sum();
        most_rows = most_rows.max(rows);
        if files.len() > 1 && rows == 0 {
            continue;
        }
        let mut file_stats = Vec::with_capacity(scan.names.len());
        let top = TopLeaves::of(&metadata);
        for column in 0..scan.names.len() {
            if wanted.is_some_and(|wanted| !wanted.get(column).copied().unwrap_or(true)) {
                file_stats.push(None);
                continue;
            }
            if scan.types[column].id() == LogicalTypeId::Variant {
                file_stats.push(variant_stats::variant_statistics(&metadata, &scan.names[column], None));
                continue;
            }
            let Some(leaf) = statistics_leaf(scan, &metadata, &top, column, path) else {
                file_stats.push(None);
                continue;
            };
            let mut stats = crate::catalog::ColumnStatistics {
                lists: None,
                variant: None,
                min: None,
                max: None,
                can_be_null: false,
                can_be_valid: false,
                geometry: None,
                strings: None,
                distinct: None,
                children: Vec::new(),
            };
            // `TransformColumnStatistics` of a GEOMETRY: of each row group what its `geospatial_statistics` say, the
            // rest unknown, merged; parquet does not say whether there are empty geometries, so the flags say there
            // may be
            if scan.types[column].id() == LogicalTypeId::Geometry {
                let mut geometry: Option<pintaildb_common::geometry::GeometryStats> = None;
                for group in metadata.row_groups() {
                    let mut group_stats = pintaildb_common::geometry::GeometryStats::unknown();
                    if let Some(geo) = group.column(leaf).geo_statistics() {
                        if let Some(bbox) = geo.bounding_box() {
                            let extent = &mut group_stats.extent;
                            // xmin > xmax is allowed for a geometry across the antimeridian, which isn't handled
                            if bbox.get_xmin() <= bbox.get_xmax() {
                                (extent.x_min, extent.x_max) = (bbox.get_xmin(), bbox.get_xmax());
                            }
                            if bbox.get_ymin() <= bbox.get_ymax() {
                                (extent.y_min, extent.y_max) = (bbox.get_ymin(), bbox.get_ymax());
                            }
                            if let (Some(min), Some(max)) = (bbox.get_zmin(), bbox.get_zmax())
                                && min <= max
                            {
                                (extent.z_min, extent.z_max) = (min, max);
                            }
                            if let (Some(min), Some(max)) = (bbox.get_mmin(), bbox.get_mmax())
                                && min <= max
                            {
                                (extent.m_min, extent.m_max) = (min, max);
                            }
                        }
                        // types listed but none of them still means any type; C++ fails the query on a code that
                        // isn't a geometry type, statistics here can't, so they say any type then
                        if let Some(types) = geo.geospatial_types().filter(|types| !types.is_empty()) {
                            group_stats.types = [0; 4];
                            if !types.iter().all(|&code| group_stats.add_wkb_type(code)) {
                                group_stats.types = [0xFF; 4];
                            }
                        }
                    }
                    match &mut geometry {
                        Some(merged) => merged.merge(&group_stats),
                        None => geometry = Some(group_stats),
                    }
                }
                stats.geometry = geometry;
            }
            let mut bounds_known = true;
            let mut usable = true;
            // `StringStats` of each row group (`TransformParquetStatistics`), merged
            let string_column = matches!(scan.types[column].id(), LogicalTypeId::Varchar | LogicalTypeId::Blob);
            let mut strings: Option<crate::catalog::StringStatistics> = None;
            for group in metadata.row_groups() {
                let Some(zone) = group_zone(
                    &metadata,
                    group,
                    leaf,
                    &scan.types[column],
                    scan.page_pruning.can_have_nan,
                ) else {
                    usable = false;
                    break;
                };
                if string_column {
                    let group_strings = row_group_strings(&zone, scan.types[column].id() == LogicalTypeId::Varchar);
                    strings = Some(match strings {
                        Some(merged) => merged.merge(&group_strings, false),
                        None => group_strings,
                    });
                }
                stats.can_be_null |= zone.has_null;
                stats.can_be_valid |= zone.min.is_some() || zone.unknown;
                match (zone.min, zone.max) {
                    _ if zone.unknown => bounds_known = false,
                    (Some(min), Some(max)) if bounds_known => {
                        let less = |a: &Value, b: &Value| {
                            crate::optimizer::statistics::compare_values(
                                pintaildb_parser::ast::ComparisonOp::LessThan,
                                a,
                                b,
                            ) == Some(true)
                        };
                        if stats.min.as_ref().is_none_or(|current| less(&min, current)) {
                            stats.min = Some(min);
                        }
                        if stats.max.as_ref().is_none_or(|current| less(current, &max)) {
                            stats.max = Some(max);
                        }
                    }
                    // only NULLs
                    _ => {}
                }
            }
            if !bounds_known {
                stats.min = None;
                stats.max = None;
            }
            // `TransformParquetStatistics` of strings: the bounds as the file has them, nothing of their lengths or
            // characters
            let ty = scan.types.get(column).map(LogicalType::id);
            if matches!(ty, Some(LogicalTypeId::Varchar | LogicalTypeId::Blob)) {
                let varchar = ty == Some(LogicalTypeId::Varchar);
                let mut bounds: Option<(Vec<u8>, Vec<u8>)> = None;
                let mut known = true;
                for group in metadata.row_groups() {
                    let Some(statistics) = group.column(leaf).statistics() else {
                        known = false;
                        break;
                    };
                    if statistics
                        .null_count_opt()
                        .is_some_and(|nulls| nulls >= group.num_rows() as u64)
                    {
                        continue;
                    }
                    // `StringStatsAreValid`: exact bounds of a VARCHAR that are not UTF-8 are bogus; cut ones may be
                    let valid = |bytes: &[u8], exact: bool| !(varchar && exact && std::str::from_utf8(bytes).is_err());
                    match (statistics.min_bytes_opt(), statistics.max_bytes_opt()) {
                        (Some(min), Some(max))
                            if valid(min, statistics.min_is_exact()) && valid(max, statistics.max_is_exact()) =>
                        {
                            let (low, high) = bounds.get_or_insert_with(|| (min.to_vec(), max.to_vec()));
                            if min < low.as_slice() {
                                *low = min.to_vec();
                            }
                            if max > high.as_slice() {
                                *high = max.to_vec();
                            }
                        }
                        _ => {
                            known = false;
                            break;
                        }
                    }
                }
                stats.strings = Some(crate::catalog::StringStatistics {
                    bounds: bounds.filter(|_| known),
                    has_unicode: true,
                    min_length: None,
                    max_length: None,
                    total_length: None,
                });
            }
            file_stats.push(usable.then_some(stats));
        }
        if first {
            result = file_stats;
            first = false;
            continue;
        }
        // `MergeStatistics`
        for (merged, file) in result.iter_mut().zip(file_stats) {
            *merged = match (merged.take(), file) {
                (Some(mut a), Some(b)) => {
                    a.can_be_null |= b.can_be_null;
                    a.can_be_valid |= b.can_be_valid;
                    // `VariantStats::Merge`
                    a.variant = variant_stats::merge_catalog(a.variant.take(), b.variant.clone());
                    let less = |x: &Value, y: &Value| {
                        crate::optimizer::statistics::compare_values(
                            pintaildb_parser::ast::ComparisonOp::LessThan,
                            x,
                            y,
                        ) == Some(true)
                    };
                    a.min = match (a.min, b.min) {
                        (Some(x), Some(y)) => Some(if less(&y, &x) { y } else { x }),
                        (x, None) if !b.can_be_valid => x,
                        (None, y) if !a.can_be_valid => y,
                        _ => None,
                    };
                    a.max = match (a.max, b.max) {
                        (Some(x), Some(y)) => Some(if less(&x, &y) { y } else { x }),
                        (x, None) if !b.can_be_valid => x,
                        (None, y) if !a.can_be_valid => y,
                        _ => None,
                    };
                    // `StringStats::Merge`: the bounds of both, of files that have any values
                    a.strings = match (a.strings.take(), b.strings) {
                        (Some(mut x), Some(y)) => {
                            x.bounds = match (x.bounds, y.bounds) {
                                (Some((low, high)), Some((other_low, other_high))) => {
                                    Some((low.min(other_low), high.max(other_high)))
                                }
                                (bounds, None) if !b.can_be_valid => bounds,
                                (None, bounds) if !a.can_be_valid => bounds,
                                _ => None,
                            };
                            x.has_unicode |= y.has_unicode;
                            Some(x)
                        }
                        _ => None,
                    };
                    Some(a)
                }
                _ => None,
            };
        }
    }
    if result.len() != scan.names.len() {
        return unknown;
    }
    // `file_row_number`: the positions of the rows of the longest file
    if scan.file_row_number && most_rows > 0 {
        result.push(Some(crate::catalog::ColumnStatistics {
            lists: None,
            variant: None,
            min: Some(Value::bigint(0)),
            max: Some(Value::bigint(most_rows - 1)),
            can_be_null: false,
            can_be_valid: true,
            geometry: None,
            strings: None,
            distinct: None,
            children: Vec::new(),
        }));
    }
    result
}

/// `StringStats::CreateUnknown`: no bounds or lengths, and maybe unicode.
fn unknown_strings() -> crate::catalog::StringStatistics {
    crate::catalog::StringStatistics {
        bounds: None,
        has_unicode: true,
        min_length: None,
        max_length: None,
        total_length: None,
    }
}

/// The string statistics of a row group: its exact bounds, a constant where they are the same
/// (`StringStats::FromConstant`); none without exact bounds, or with only NULLs.
fn row_group_strings(zone: &crate::catalog::ColumnZone, varchar: bool) -> crate::catalog::StringStatistics {
    let bytes = |value: &Option<Value>| match value.as_ref().map(|v| v.data()) {
        Some(ValueData::Bytes(bytes)) => Some(bytes.clone()),
        _ => None,
    };
    match (bytes(&zone.min), bytes(&zone.max)) {
        (Some(min), Some(max)) if !zone.unknown => {
            if min == max {
                crate::catalog::StringStatistics::of_constant(&min, varchar)
            } else {
                crate::catalog::StringStatistics {
                    bounds: Some((min, max)),
                    ..unknown_strings()
                }
            }
        }
        _ => unknown_strings(),
    }
}

/// The leaves of a file that are top-level columns, by name, ignoring case: the first of a name. Found once per file
/// rather than per column, which a file of thousands of columns pays for in every query.
pub(super) struct TopLeaves(HashMap<String, usize>);

impl TopLeaves {
    pub(super) fn of(metadata: &ParquetMetaData) -> Self {
        let descriptor = metadata.file_metadata().schema_descr();
        let mut leaves = HashMap::with_capacity(descriptor.num_columns());
        for i in 0..descriptor.num_columns() {
            if let [name] = descriptor.column(i).path().parts() {
                leaves.entry(name.to_ascii_lowercase()).or_insert(i);
            }
        }
        Self(leaves)
    }

    fn get(&self, name: &str) -> Option<usize> {
        self.0.get(&name.to_ascii_lowercase()).copied()
    }
}

/// The leaf of the file that the scan's column `column` reads and whose statistics are its own: a top-level column
/// that is a leaf, not overridden by a hive partition, and not repaired as it is read.
/// With a `schema`, the column is the file's column of the name its key gives (`MatchesPhysicalColumn`): not
/// one found by field id, a nested one, or one the file stores as another type.
/// Of a scan with a `bound_schema`, whether the file has its column `column` as declared: at the same position, of
/// the same name and the complete type (collation and all). Only then are the file's statistics and readers its own.
pub fn bound_column_matches(scan: &ParquetScanData, path: &str, column: usize) -> bool {
    if !scan.bound {
        return true;
    }
    let (Some(name), Some(ty)) = (scan.names.get(column), scan.types.get(column)) else {
        return false;
    };
    let Ok(builder) = open_builder(path) else {
        return false;
    };
    let schema = builder.schema();
    // `EqualsIncludingCollation`
    schema
        .fields()
        .get(column)
        .is_some_and(|field| field.name().eq_ignore_ascii_case(name))
        && stored_type(scan, path, name).is_some_and(|stored| &stored == ty && stored.collation() == ty.collation())
}

fn statistics_leaf(
    scan: &ParquetScanData,
    metadata: &ParquetMetaData,
    leaves: &TopLeaves,
    column: usize,
    path: &str,
) -> Option<usize> {
    if !bound_column_matches(scan, path, column) {
        return None;
    }
    let (name, ty) = match &scan.schema {
        Some(schema) => {
            let defined = schema.get(column)?;
            let crate::execution::parquet_schema::SchemaKey::Name(name) = &defined.key else {
                return None;
            };
            if !defined.children.is_empty() || stored_type(scan, path, name).as_ref() != Some(&defined.ty) {
                return None;
            }
            (name, &defined.ty)
        }
        None => (scan.names.get(column)?, &scan.types[column]),
    };
    if scan
        .hive_overrides
        .iter()
        .any(|(_, key)| key.eq_ignore_ascii_case(name))
    {
        return None;
    }
    let descriptor = metadata.file_metadata().schema_descr();
    let leaf = leaves.get(name)?;
    // repaired strings no longer lie within the bounds of the stored bytes (`StringColumnType::VARCHAR`; JSON, which
    // the file marks as such, is validated but not repaired)
    let json = ty.alias() == Some("JSON")
        || descriptor.column(leaf).converted_type() == parquet::basic::ConvertedType::JSON
        || matches!(
            descriptor.column(leaf).logical_type_ref(),
            Some(parquet::basic::LogicalType::Json)
        );
    if scan.utf8_validation.repairs() && ty.id() == LogicalTypeId::Varchar && !json {
        return None;
    }
    Some(leaf)
}

/// The leaf that holds the elements of the LIST column `column`, or the values of the MAP column, with their type:
/// `None` for other columns, or elements that are nested themselves.
fn element_leaf(
    scan: &ParquetScanData,
    metadata: &ParquetMetaData,
    column: usize,
    path: &str,
) -> Option<(usize, LogicalType)> {
    let ty = scan.types.get(column)?;
    let element = match ty.id() {
        LogicalTypeId::List => ty.child_type()?.clone(),
        LogicalTypeId::Map => ty.child_type()?.struct_children().get(1)?.1.clone(),
        _ => return None,
    };
    if scan.schema.is_some() || element.is_nested() {
        return None;
    }
    let name = scan.names.get(column)?;
    if scan
        .hive_overrides
        .iter()
        .any(|(_, key)| key.eq_ignore_ascii_case(name))
    {
        return None;
    }
    if stored_type(scan, path, name).as_ref() != Some(ty) {
        return None;
    }
    let descriptor = metadata.file_metadata().schema_descr();
    let leaves: Vec<usize> = (0..descriptor.num_columns())
        .filter(|&i| {
            let column = descriptor.column(i);
            let parts = column.path().parts();
            parts.len() == 3 && parts[0].eq_ignore_ascii_case(name)
        })
        .collect();
    // a list has one leaf, a map its keys and then its values
    let leaf = match (ty.id(), leaves.as_slice()) {
        (LogicalTypeId::List, [leaf]) | (LogicalTypeId::Map, [_, leaf]) => *leaf,
        _ => return None,
    };
    if scan.utf8_validation.repairs() && element.id() == LogicalTypeId::Varchar {
        return None;
    }
    Some((leaf, element))
}

/// The C++ baseline type the file at `path` stores its top-level column `name` as.
fn stored_type(scan: &ParquetScanData, path: &str, name: &str) -> Option<LogicalType> {
    let builder = open_builder(path).ok()?;
    let special = special_columns(&builder, scan.geoparquet_conversion).ok()?;
    let schema = Arc::clone(builder.schema());
    let index = schema
        .fields()
        .iter()
        .position(|field| field.name().eq_ignore_ascii_case(name))?;
    column_type(
        schema.field(index),
        &special,
        index,
        scan.binary_as_string,
        scan.int96_as,
    )
    .ok()
}

/// What the statistics of row group `group` say of the scan's column `column`, stored in `leaf`: `None` where
/// there are none, `unknown` where they have no bounds the C++ baseline can use.
fn group_zone(
    metadata: &ParquetMetaData,
    group: &parquet::file::metadata::RowGroupMetaData,
    leaf: usize,
    ty: &LogicalType,
    can_have_nan: bool,
) -> Option<crate::catalog::ColumnZone> {
    group_zone_of(metadata, group, leaf, ty, can_have_nan, false)
}

/// `CheckParquetFloatFilter`: of a FLOAT or DOUBLE column chunk that may hold NaN beyond its bounds, the zone of the
/// values within them and that of NaN, which a filter has to rule out both of to rule out the row group.
fn float_domains(
    metadata: &ParquetMetaData,
    group: &parquet::file::metadata::RowGroupMetaData,
    leaf: usize,
    ty: &LogicalType,
    can_have_nan: bool,
) -> Option<(crate::catalog::ColumnZone, crate::catalog::ColumnZone)> {
    if !matches!(ty.id(), LogicalTypeId::Float | LogicalTypeId::Double) {
        return None;
    }
    let statistics = group.column(leaf).statistics()?;
    if !statistics.nan_count_opt().map_or(can_have_nan, |nans| nans != 0) {
        return None;
    }
    let bounds = group_zone_of(metadata, group, leaf, ty, can_have_nan, true)?;
    if bounds.unknown || bounds.min.is_none() {
        return None;
    }
    let nan = try_cast_value(&Value::varchar("nan"), ty)?;
    let nans = crate::catalog::ColumnZone {
        has_null: bounds.has_null,
        min: Some(nan.clone()),
        max: Some(nan),
        ..Default::default()
    };
    Some((bounds, nans))
}

fn group_zone_of(
    metadata: &ParquetMetaData,
    group: &parquet::file::metadata::RowGroupMetaData,
    leaf: usize,
    ty: &LogicalType,
    can_have_nan: bool,
    within_bounds: bool,
) -> Option<crate::catalog::ColumnZone> {
    use parquet::basic::Type as Physical;
    let descriptor = metadata.file_metadata().schema_descr().column(leaf);
    // (nothing is known then, and reading the column fails)
    if impossible_nulls(group.column(leaf)).is_some() {
        return None;
    }
    let statistics = group.column(leaf).statistics()?;
    // of a leaf in a list, its values rather than the rows: some NULLs in each list can be more than the rows
    let values = group.column(leaf).num_values() as u64;
    let nulls = statistics.null_count_opt()?;
    let mut zone = crate::catalog::ColumnZone {
        has_null: nulls > 0,
        ..crate::catalog::ColumnZone::default()
    };
    if nulls >= values {
        return Some(zone);
    }
    // INT96 bounds compare bytes
    let bounded = descriptor.physical_type() != Physical::INT96;
    // NaNs are left out of float bounds, but are the largest values to the C++ baseline: where the column chunk may hold one
    // (`CanHaveNaN`: its nan_count says, else the scan's option), the max is NaN (`CreateFloatingPointStats`)
    let nan_max = !within_bounds
        && matches!(ty.id(), LogicalTypeId::Float | LogicalTypeId::Double)
        && statistics.nan_count_opt().map_or(can_have_nan, |nans| nans != 0);
    // byte arrays with only the deprecated bounds may be ordered as signed bytes
    let deprecated = statistics.is_min_max_deprecated()
        && matches!(
            descriptor.physical_type(),
            Physical::BYTE_ARRAY | Physical::FIXED_LEN_BYTE_ARRAY
        );
    let bound = |bytes: Option<&[u8]>, exact: bool| -> Option<Value> {
        let bytes = bytes?;
        // `StringStatsAreValid`: exact bounds of a VARCHAR that are not UTF-8 are bogus
        if ty.id() == LogicalTypeId::Varchar && std::str::from_utf8(bytes).is_err() {
            return None;
        }
        let text = statistic_text(&descriptor, bytes)?;
        if !exact || deprecated {
            return None;
        }
        try_cast_value(&Value::varchar(text), ty)
    };
    let min = bound(statistics.min_bytes_opt(), statistics.min_is_exact());
    let max = bound(statistics.max_bytes_opt(), statistics.max_is_exact());
    // `StringStats` of equal exact bounds: every string of the row group is that one, of its length
    if matches!(ty.id(), LogicalTypeId::Varchar | LogicalTypeId::Blob)
        && !deprecated
        && statistics.min_is_exact()
        && statistics.max_is_exact()
        && let (Some(low), Some(high)) = (statistics.min_bytes_opt(), statistics.max_bytes_opt())
        && low == high
        && min.is_some()
    {
        zone.lengths = Some((low.len() as u64, low.len() as u64));
        zone.has_unicode = !low.is_ascii();
    }
    match (min, max) {
        (Some(min), Some(max)) if bounded => {
            zone.min = Some(min);
            zone.max = Some(if nan_max {
                try_cast_value(&Value::varchar("nan"), ty)?
            } else {
                max
            });
        }
        _ => zone.unknown = true,
    }
    Some(zone)
}

/// `ParquetStatisticsUtils::ConvertValueInternal`, as text: a statistic of a column, by the C++ baseline type that the
/// column reads as. `None` where C++ gives NULL: values that don't fit the type, or infinities.
fn statistic_text(column: &parquet::schema::types::ColumnDescriptor, bytes: &[u8]) -> Option<String> {
    use parquet::basic::{ConvertedType, LogicalType as Logical, TimeUnit as Unit, Type as Physical};
    const MICROS_PER_DAY: i64 = 86_400_000_000;
    let i32_of = |b: &[u8]| b.try_into().ok().map(i32::from_le_bytes);
    let i64_of = |b: &[u8]| b.try_into().ok().map(i64::from_le_bytes);
    let decimal = |unscaled: i128| -> Option<String> {
        let (precision, scale) = (column.type_precision(), column.type_scale());
        if !(1..=38).contains(&precision) {
            return None;
        }
        let limit = 10i128.checked_pow(precision as u32)?;
        if unscaled >= limit || unscaled <= -limit {
            return None;
        }
        Value::decimal(unscaled, precision as u8, scale.max(0) as u8)
            .ok()?
            .try_to_string()
            .ok()
    };
    // big-endian two's complement, as decimals in byte arrays are
    let big_endian = |b: &[u8]| -> Option<i128> {
        if b.is_empty() || b.len() > 16 {
            return None;
        }
        let mut value: i128 = if b[0] & 0x80 != 0 { -1 } else { 0 };
        for &byte in b {
            value = (value << 8) | i128::from(byte);
        }
        Some(value)
    };
    let blob = |b: &[u8]| Value::blob(b.to_vec()).try_to_string().ok();
    let logical = column.logical_type_ref();
    let converted = column.converted_type();
    // INTERVALs have no order, and a column of the NULL type no values
    if converted == ConvertedType::INTERVAL || matches!(logical, Some(Logical::Unknown)) {
        return None;
    }
    let is_decimal = matches!(logical, Some(Logical::Decimal(_))) || converted == ConvertedType::DECIMAL;
    let shown = |value: Value| value.try_to_string().ok();
    match column.physical_type() {
        Physical::BOOLEAN => Some((bytes.first()? != &0).to_string()),
        Physical::INT32 => {
            let value = i32_of(bytes)?;
            if is_decimal {
                return decimal(i128::from(value));
            }
            match (logical, converted) {
                (Some(Logical::Integer(int)), _) if !int.is_signed => Some((value as u32).to_string()),
                (_, ConvertedType::UINT_8 | ConvertedType::UINT_16 | ConvertedType::UINT_32) => {
                    Some((value as u32).to_string())
                }
                (Some(Logical::Date), _) | (_, ConvertedType::DATE) => shown(Value::date(Date(value))),
                (Some(Logical::Time(time)), _) => {
                    let micros = i64::from(value) * 1000;
                    if !(0..=MICROS_PER_DAY).contains(&micros) && !time.is_adjusted_to_u_t_c {
                        return None;
                    }
                    if time.is_adjusted_to_u_t_c {
                        shown(time_tz_value(micros))
                    } else {
                        shown(Value::time(Time(micros)))
                    }
                }
                (_, ConvertedType::TIME_MILLIS) => {
                    let micros = i64::from(value) * 1000;
                    (0..=MICROS_PER_DAY)
                        .contains(&micros)
                        .then(|| shown(Value::time(Time(micros))))?
                }
                _ => Some(value.to_string()),
            }
        }
        Physical::INT64 => {
            let value = i64_of(bytes)?;
            if is_decimal {
                return decimal(i128::from(value));
            }
            match (logical, converted) {
                (Some(Logical::Integer(int)), _) if !int.is_signed => Some((value as u64).to_string()),
                (_, ConvertedType::UINT_64) => Some((value as u64).to_string()),
                (Some(Logical::Timestamp(ts)), _) => {
                    let utc = ts.is_adjusted_to_u_t_c;
                    let value = match ts.unit {
                        Unit::MILLIS => Value::timestamp(Timestamp(value.checked_mul(1000)?)),
                        Unit::MICROS => Value::timestamp(Timestamp(value)),
                        Unit::NANOS => {
                            // `TIMESTAMP_TZ_NS` statistics show their offset, as the TIMESTAMP_TZ_NS value does
                            let id = if utc {
                                LogicalTypeId::TimestampTzNs
                            } else {
                                LogicalTypeId::TimestampNs
                            };
                            return Value::new(LogicalType::new(id), ValueData::Int64(value))
                                .ok()
                                .and_then(shown);
                        }
                    };
                    let value = if utc {
                        value.reinterpret(&LogicalType::new(LogicalTypeId::TimestampTz)).ok()?
                    } else {
                        value
                    };
                    shown(value)
                }
                (_, ConvertedType::TIMESTAMP_MILLIS) => shown(Value::timestamp(Timestamp(value.checked_mul(1000)?))),
                (_, ConvertedType::TIMESTAMP_MICROS) => shown(Value::timestamp(Timestamp(value))),
                (Some(Logical::Time(time)), _) if time.unit == Unit::NANOS && !time.is_adjusted_to_u_t_c => {
                    (0..=1000 * MICROS_PER_DAY).contains(&value).then(|| {
                        shown(Value::new(LogicalType::new(LogicalTypeId::TimeNs), ValueData::Int64(value)).ok()?)
                    })?
                }
                (Some(Logical::Time(time)), _) => {
                    let micros = match time.unit {
                        Unit::NANOS if time.is_adjusted_to_u_t_c => value.rem_euclid(1000 * MICROS_PER_DAY) / 1000,
                        Unit::NANOS => value / 1000,
                        _ => value,
                    };
                    if time.is_adjusted_to_u_t_c {
                        shown(time_tz_value(micros))
                    } else if (0..=MICROS_PER_DAY).contains(&micros) {
                        shown(Value::time(Time(micros)))
                    } else {
                        None
                    }
                }
                (_, ConvertedType::TIME_MICROS) => (0..=MICROS_PER_DAY)
                    .contains(&value)
                    .then(|| shown(Value::time(Time(value))))?,
                _ => Some(value.to_string()),
            }
        }
        Physical::INT96 => {
            // `ImpalaTimestampToTimestamp`: nanoseconds of the day, then the Julian day
            if bytes.len() != 12 {
                return None;
            }
            let nanos = i64::from_le_bytes(bytes[..8].try_into().ok()?);
            let julian = i64::from(u32::from_le_bytes(bytes[8..].try_into().ok()?));
            const JULIAN_TO_UNIX_EPOCH_DAYS: i64 = 2_440_588;
            let micros = (julian - JULIAN_TO_UNIX_EPOCH_DAYS)
                .checked_mul(MICROS_PER_DAY)?
                .checked_add(nanos / 1000)?;
            shown(Value::timestamp(Timestamp(micros)))
        }
        Physical::FLOAT => {
            let value = f32::from_le_bytes(bytes.try_into().ok()?);
            value.is_finite().then(|| shown(Value::float(value)))?
        }
        Physical::DOUBLE => {
            let value = f64::from_le_bytes(bytes.try_into().ok()?);
            value.is_finite().then(|| shown(Value::double(value)))?
        }
        Physical::BYTE_ARRAY => {
            if is_decimal {
                return decimal(big_endian(bytes)?);
            }
            let text = matches!(logical, Some(Logical::String | Logical::Enum | Logical::Json))
                || matches!(
                    converted,
                    ConvertedType::UTF8 | ConvertedType::ENUM | ConvertedType::JSON
                );
            match std::str::from_utf8(bytes) {
                Ok(text_value) if text => Some(text_value.to_string()),
                _ => blob(bytes),
            }
        }
        Physical::FIXED_LEN_BYTE_ARRAY => {
            if is_decimal {
                return decimal(big_endian(bytes)?);
            }
            match logical {
                Some(Logical::Uuid) if bytes.len() == 16 => {
                    let stored = i128::from_be_bytes(bytes.try_into().ok()?) ^ (1 << 127);
                    shown(Value::uuid(stored))
                }
                Some(Logical::Float16) if bytes.len() == 2 => {
                    let value = half_to_f32(u16::from_le_bytes([bytes[0], bytes[1]]));
                    value.is_finite().then(|| shown(Value::float(value)))?
                }
                _ => blob(bytes),
            }
        }
    }
}

/// `Float16ToFloat32`.
fn half_to_f32(bits: u16) -> f32 {
    let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exponent = i32::from((bits >> 10) & 0x1f);
    let fraction = f32::from(bits & 0x3ff);
    match exponent {
        0 => sign * fraction * 2f32.powi(-24),
        31 if fraction == 0.0 => sign * f32::INFINITY,
        31 => f32::NAN,
        _ => sign * (1.0 + fraction / 1024.0) * 2f32.powi(exponent - 15),
    }
}

/// `parquet_metadata`: a row of SQL per column of a row group.
pub fn metadata_rows(path: &str) -> Result<Vec<String>> {
    let (metadata, _) = read_metadata(path)?;
    let raw = raw_chunks(path);
    let mut rows = Vec::new();
    for (group, row_group) in metadata.row_groups().iter().enumerate() {
        for (column, chunk) in row_group.columns().iter().enumerate() {
            let (_, _, nulls, distinct) = chunk.statistics().map_or((None, None, None, None), statistics_text);
            let descriptor = chunk.column_descr();
            let stat = |bytes: Option<&[u8]>| bytes.and_then(|b| statistic_text(descriptor, b));
            let raw_chunk = raw.as_ref().and_then(|raw| raw.get(group)?.get(column).cloned());
            let (min, max, min_value, max_value) = match &raw_chunk {
                // `stats_min` / `stats_max` are the deprecated bounds, `stats_min_value` / ... the others
                Some(raw) => (
                    stat(raw.min.as_deref()),
                    stat(raw.max.as_deref()),
                    stat(raw.min_value.as_deref()),
                    stat(raw.max_value.as_deref()),
                ),
                None => {
                    let min = stat(chunk.statistics().and_then(Statistics::min_bytes_opt));
                    let max = stat(chunk.statistics().and_then(Statistics::max_bytes_opt));
                    (min.clone(), max.clone(), min, max)
                }
            };
            let encodings: Vec<String> = raw_chunk
                .and_then(|raw| raw.encodings)
                .unwrap_or_else(|| chunk.encodings().map(|e| e.to_string()).collect());
            let encoding_stats = match chunk.page_encoding_stats() {
                Some(all) => {
                    let items: Vec<String> = all
                        .iter()
                        .map(|stat| {
                            format!(
                                "{{'page_type': {}, 'encoding': {}, 'count': {}}}",
                                sql_text(&format!("{:?}", stat.page_type)),
                                sql_text(&stat.encoding.to_string()),
                                stat.count
                            )
                        })
                        .collect();
                    format!("[{}]::{ENCODING_STATS_TYPE}", items.join(", "))
                }
                None => format!("NULL::{ENCODING_STATS_TYPE}"),
            };
            let nan_count = chunk.statistics().and_then(Statistics::nan_count_opt).map(|n| n as i64);
            let (geo_bbox, geo_types) = geo_statistics_text(chunk.geo_statistics())?;
            rows.push(format!(
                "({}, {group}, {}, {}, {}, {column}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, NULL::BIGINT, {}, {}, \
                 {}, {}, NULL::MAP(BLOB, BLOB), {}, {}, {}, {}, {}, {geo_bbox}, {geo_types}, {}, {}, {}, \
                 {}, {}, {})",
                sql_text(path),
                row_group.num_rows(),
                row_group.num_columns(),
                row_group.total_byte_size(),
                chunk.file_offset(),
                chunk.num_values(),
                sql_text(&chunk.column_path().parts().join(", ")),
                sql_text(&chunk.column_type().to_string()),
                sql_or_null(min),
                sql_or_null(max),
                sql_number(nulls),
                sql_number(distinct),
                sql_or_null(min_value),
                sql_or_null(max_value),
                sql_text(chunk.compression().to_string().split('(').next().unwrap_or_default()),
                sql_text(&encodings.join(", ")),
                sql_number(chunk.dictionary_page_offset()),
                chunk.data_page_offset(),
                chunk.compressed_size(),
                chunk.uncompressed_size(),
                sql_number(chunk.bloom_filter_offset()),
                sql_number(chunk.bloom_filter_length().map(i64::from)),
                exact_or_null(chunk.statistics(), true),
                exact_or_null(chunk.statistics(), false),
                row_group.compressed_size(),
                encoding_stats,
                sql_number(nan_count),
                sql_number(chunk.column_index_offset()),
                sql_number(chunk.column_index_length().map(i64::from)),
                sql_number(chunk.offset_index_offset()),
                sql_number(chunk.offset_index_length().map(i64::from)),
            ));
        }
    }
    Ok(rows)
}

// Ported from cpp-baseline/extension/parquet/parquet_metadata.cpp (ConvertParquetGeoStatsBBOX and
// ConvertParquetGeoStatsTypes) @ rust-port-baseline
/// `geo_bbox` and `geo_types` of a column chunk, as SQL.
fn geo_statistics_text(
    stats: Option<&parquet::geospatial::statistics::GeospatialStatistics>,
) -> Result<(String, String)> {
    let double = |value: Option<f64>| match value {
        Some(value) => format!("{}::DOUBLE", sql_text(&format!("{value:?}"))),
        None => "NULL::DOUBLE".to_string(),
    };
    let bbox = match stats.and_then(|stats| stats.bounding_box()) {
        Some(bbox) => format!(
            "{{'xmin': {}, 'xmax': {}, 'ymin': {}, 'ymax': {}, 'zmin': {}, 'zmax': {}, 'mmin': {}, 'mmax': {}}}::\
             {GEO_BBOX_TYPE}",
            double(Some(bbox.get_xmin())),
            double(Some(bbox.get_xmax())),
            double(Some(bbox.get_ymin())),
            double(Some(bbox.get_ymax())),
            double(bbox.get_zmin()),
            double(bbox.get_zmax()),
            double(bbox.get_mmin()),
            double(bbox.get_mmax()),
        ),
        None => format!("NULL::{GEO_BBOX_TYPE}"),
    };
    let types = match stats.and_then(|stats| stats.geospatial_types()) {
        Some(codes) => {
            let mut set = pintaildb_common::geometry::GeometryStats::empty();
            for &code in codes {
                if !(1..=7).contains(&(code % 1000)) {
                    return Err(invalid("Unsupported geometry type in Parquet geo metadata"));
                }
                if !(0..=3).contains(&(code / 1000)) {
                    return Err(invalid("Unsupported geometry vertex type in Parquet geo metadata"));
                }
                set.add_wkb_type(code);
            }
            let names: Vec<String> = set.type_names(true).iter().map(|name| sql_text(name)).collect();
            format!("[{}]::VARCHAR[]", names.join(", "))
        }
        None => "NULL::VARCHAR[]".to_string(),
    };
    Ok((bbox, types))
}

/// `ParquetLogicalTypeToString`: the Thrift `printTo` of the member of the union that is set.
fn logical_type_text(logical: &parquet::basic::LogicalType) -> Option<String> {
    use parquet::basic::{LogicalType as L, TimeUnit as U};
    let unit = |unit: &U| {
        let (millis, micros, nanos) = match unit {
            U::MILLIS => ("MilliSeconds()", "<null>", "<null>"),
            U::MICROS => ("<null>", "MicroSeconds()", "<null>"),
            U::NANOS => ("<null>", "<null>", "NanoSeconds()"),
        };
        format!("TimeUnit(MILLIS={millis}, MICROS={micros}, NANOS={nanos})")
    };
    Some(match logical {
        L::String => "StringType()".to_string(),
        L::Map => "MapType()".to_string(),
        L::List => "ListType()".to_string(),
        L::Enum => "EnumType()".to_string(),
        L::Decimal(decimal) => format!("DecimalType(scale={}, precision={})", decimal.scale, decimal.precision),
        L::Date => "DateType()".to_string(),
        L::Time(time) => format!(
            "TimeType(isAdjustedToUTC={}, unit={})",
            u8::from(time.is_adjusted_to_u_t_c),
            unit(&time.unit)
        ),
        L::Timestamp(ts) => format!(
            "TimestampType(isAdjustedToUTC={}, unit={})",
            u8::from(ts.is_adjusted_to_u_t_c),
            unit(&ts.unit)
        ),
        L::Integer(int) => format!(
            "IntType(bitWidth={}, isSigned={})",
            int.bit_width,
            u8::from(int.is_signed)
        ),
        L::Unknown => "NullType()".to_string(),
        L::Json => "JsonType()".to_string(),
        L::Bson => "BsonType()".to_string(),
        L::Uuid => "UUIDType()".to_string(),
        L::Float16 => "Float16Type()".to_string(),
        L::Geometry(geometry) => format!("GeometryType(crs={})", geometry.crs.as_deref().unwrap_or("<null>")),
        // C++ has no text for the others
        _ => return None,
    })
}

/// The footer of a file as Thrift values, for what the crate leaves out.
pub(super) fn raw_footer(path: &str) -> Option<ThriftValue> {
    raw_footer_on(&PrefetchFile::open_unlogged(path).ok()?)
}

/// [`raw_footer`] through `input`.
fn raw_footer_on(input: &PrefetchFile) -> Option<ThriftValue> {
    let bytes = footer_bytes(input)?;
    ThriftReader { bytes: &bytes, at: 0 }.structure()
}

/// The footer that `input`'s file ends with, as it is stored; `None` where the file is not one that ends in `PAR1`.
/// A scan's `input` has read the end of the file already: its read heads or the external file cache hold the footer, so
/// that a remote file is sent no request for it.
fn footer_bytes(input: &PrefetchFile) -> Option<bytes::Bytes> {
    use parquet::file::reader::Length;
    let length = footer_length(input)?;
    input.bytes((input.len() - 8).checked_sub(length)?, length)
}

/// The length of the footer of a Parquet file: the little-endian `u32` before the closing `PAR1`.
fn footer_length(input: &PrefetchFile) -> Option<u64> {
    use parquet::file::reader::Length;
    let tail = input.bytes(input.len().checked_sub(8)?, 8)?;
    let (length, magic) = tail.split_first_chunk::<4>()?;
    (magic == b"PAR1").then(|| u64::from(u32::from_le_bytes(*length)))
}

/// What C++ refuses in the footer of the file that `input` reads, at `path`, as it says it, in the order it looks: while
/// `ParquetReader::ParseSchema` walks the schema (the leaves of a VARIANT, then the elements outside the tree), and
/// as `ColumnReader::InitializeRead` starts a column chunk. `None` if the footer is fine, or isn't one to read.
fn footer_error(input: &PrefetchFile, path: &str) -> Option<Error> {
    let footer = raw_footer_on(input)?;
    let schema = footer.field(2)?.items();
    let text = |value: Option<&ThriftValue>| match value {
        Some(ThriftValue::Binary(bytes)) => String::from_utf8_lossy(bytes).into_owned(),
        _ => String::new(),
    };
    let children = |element: &ThriftValue| element.field(5).and_then(ThriftValue::int).unwrap_or(0).max(0) as usize;
    // `ParseSchemaRecursive`, without recursion: each element and the next index after its subtree
    let mut pending = vec![0usize];
    let mut consumed = 0usize;
    while let Some(index) = pending.pop() {
        let element = schema.get(index)?;
        consumed += 1;
        let count = children(element);
        // the children's indexes: each starts after the subtree of the one before
        let mut child = index + 1;
        let mut starts = Vec::with_capacity(count);
        for _ in 0..count {
            if child >= schema.len() {
                return None;
            }
            starts.push(child);
            child = subtree_end(schema, child, &children)?;
        }
        // `LogicalType::VARIANT` (field 16)
        let is_variant = element.field(10).and_then(|logical| logical.field(16)).is_some();
        if is_variant {
            for &start in &starts {
                let child = &schema[start];
                let name = text(child.field(4));
                if name != "metadata" && name != "value" {
                    continue;
                }
                // BYTE_ARRAY (6), read as BLOB or VARCHAR: no logical type other than STRING (field 1)
                let byte_array = child.field(1).and_then(ThriftValue::int) == Some(6);
                let binary = child.field(10).is_none_or(|logical| logical.field(1).is_some());
                if children(child) != 0 || !byte_array || !binary {
                    return Some(Error::new(
                        ErrorKind::DataCorruption,
                        format!(
                            "Failed to read Parquet file \"{path}\": the '{name}' column of VARIANT column \"{}\" \
                             must be a binary BYTE_ARRAY column",
                            text(element.field(4))
                        ),
                    ));
                }
            }
        }
        pending.extend(starts.into_iter().rev());
    }
    if consumed != schema.len() {
        return Some(invalid(format!(
            "Failed to read Parquet file \"{path}\": schema has elements that are not part of the schema tree"
        )));
    }
    let groups = footer.field(4).map(ThriftValue::items).unwrap_or(&[]);
    // `ParquetStatisticsUtils::TransformColumnStatistics` of GEOMETRY chunks (`GeometryStats::TryAddWKBType`): the
    // geospatial types (`ColumnMetaData` field 17, its field 2) are WKB codes of 4 vertex types and 7 geometry types
    for chunk in groups
        .iter()
        .flat_map(|group| group.field(1).map(ThriftValue::items).unwrap_or(&[]))
    {
        let types = chunk
            .field(3)
            .and_then(|meta| meta.field(17))
            .and_then(|geo| geo.field(2));
        for code in types
            .map(ThriftValue::items)
            .unwrap_or(&[])
            .iter()
            .filter_map(ThriftValue::int)
        {
            let (vertex, geometry) = (code / 1000, code % 1000);
            if !(0..4).contains(&vertex) || !(1..8).contains(&geometry) {
                return Some(Error::new(
                    ErrorKind::DataCorruption,
                    "Invalid geometry type in Parquet file",
                ));
            }
        }
    }
    // a footer of `PAR1` is not encrypted itself, so a chunk's crypto metadata has no file crypto metadata to go with
    for group in groups {
        for chunk in group.field(1).map(ThriftValue::items).unwrap_or(&[]) {
            if chunk.field(8).is_some() {
                return Some(invalid("File is encrypted but no file crypto metadata is set"));
            }
            if chunk.field(3).is_none() {
                return Some(invalid(format!(
                    "Failed to read file \"{path}\": column chunk is missing its metadata"
                )));
            }
        }
    }
    None
}

/// The index after the subtree of schema element `index`; `None` if the schema ends inside it.
fn subtree_end(schema: &[ThriftValue], index: usize, children: &dyn Fn(&ThriftValue) -> usize) -> Option<usize> {
    let mut remaining = 1usize;
    let mut at = index;
    while remaining > 0 {
        let element = schema.get(at)?;
        remaining = remaining - 1 + children(element);
        at += 1;
    }
    Some(at)
}

/// What the crate leaves out of a column chunk's metadata: its encodings in the order the file lists them (the
/// crate keeps a set), and its deprecated and current bounds apart (the crate keeps one of them).
#[derive(Default, Clone)]
struct RawChunk {
    encodings: Option<Vec<String>>,
    min: Option<Vec<u8>>,
    max: Option<Vec<u8>>,
    min_value: Option<Vec<u8>>,
    max_value: Option<Vec<u8>>,
}

fn raw_chunks(path: &str) -> Option<Vec<Vec<RawChunk>>> {
    let footer = raw_footer(path)?;
    let name = |code: i64| {
        match code {
            0 => "PLAIN",
            2 => "PLAIN_DICTIONARY",
            3 => "RLE",
            4 => "BIT_PACKED",
            5 => "DELTA_BINARY_PACKED",
            6 => "DELTA_LENGTH_BYTE_ARRAY",
            7 => "DELTA_BYTE_ARRAY",
            8 => "RLE_DICTIONARY",
            9 => "BYTE_STREAM_SPLIT",
            _ => return None,
        }
        .to_string()
        .into()
    };
    let bytes = |value: Option<&ThriftValue>| match value {
        Some(ThriftValue::Binary(bytes)) => Some(bytes.clone()),
        _ => None,
    };
    footer
        .field(4)?
        .items()
        .iter()
        .map(|group| {
            Some(
                group
                    .field(1)?
                    .items()
                    .iter()
                    .map(|chunk| {
                        let Some(meta) = chunk.field(3) else {
                            return RawChunk::default();
                        };
                        let encodings = meta
                            .field(2)
                            .and_then(|codes| codes.items().iter().map(|code| name(code.int()?)).collect());
                        let stats = meta.field(12);
                        let stat = |id: i16| bytes(stats.and_then(|stats| stats.field(id)));
                        RawChunk {
                            encodings,
                            max: stat(1),
                            min: stat(2),
                            max_value: stat(5),
                            min_value: stat(6),
                        }
                    })
                    .collect(),
            )
        })
        .collect()
}

/// The precision and scale of the first DECIMAL of the schema that C++ refuses, which the crate's errors leave out.
fn invalid_decimal(path: &str) -> Option<(i64, i64)> {
    let footer = raw_footer(path)?;
    footer.field(2)?.items().iter().find_map(|element| {
        let (precision, scale) = match element.field(10).and_then(|logical| logical.field(5)) {
            Some(decimal) => (decimal.field(2)?.int()?, decimal.field(1)?.int()?),
            None if element.field(6).and_then(ThriftValue::int) == Some(5) => {
                (element.field(8)?.int()?, element.field(7)?.int()?)
            }
            None => return None,
        };
        (precision < 1 || scale < 0 || scale > precision).then_some((precision, scale))
    })
}

/// The repetition of the root of the schema, which the crate leaves out.
fn root_repetition(path: &str) -> Option<String> {
    let footer = raw_footer(path)?;
    let root = footer.field(2)?.items().first()?;
    Some(
        match root.field(3)?.int()? {
            0 => "REQUIRED",
            1 => "OPTIONAL",
            _ => "REPEATED",
        }
        .to_string(),
    )
}

/// `CollectElementTypes`: the C++ baseline type of each element of the schema, in its order, a group collapsed into
/// its only child having the type of that child.
fn element_types(root: &Type, types: &[LogicalType], fields: &[Field]) -> Vec<Option<String>> {
    fn children(ty: &Type) -> &[parquet::schema::types::TypePtr] {
        if ty.is_group() { ty.get_fields() } else { &[] }
    }
    fn count(ty: &Type) -> usize {
        1 + children(ty).iter().map(|field| count(field)).sum::<usize>()
    }
    fn set(out: &mut [Option<String>], at: usize, ty: &LogicalType) {
        if out[at].is_none() {
            out[at] = Some(ty.to_string());
        }
    }
    /// `at` is the index of `node`, which has the type `ty` (and the Arrow field `arrow`, where known).
    fn assign(node: &Type, at: usize, ty: &LogicalType, arrow: Option<&Field>, out: &mut [Option<String>]) {
        set(out, at, ty);
        let fields = children(node);
        if fields.is_empty() {
            return;
        }
        match ty.id() {
            // `CollectElementTypes`: a LIST and its repeated group are one column schema, of the LIST
            LogicalTypeId::List | LogicalTypeId::Array => {
                let Some(element) = ty.child_type() else { return };
                let child = &fields[0];
                let grand = children(child);
                let collapsed = !child.is_primitive()
                    && child.get_basic_info().repetition() == parquet::basic::Repetition::REPEATED
                    && grand.len() == 1
                    && child.name() != "array"
                    && !child.name().ends_with("_tuple");
                set(out, at + 1, ty);
                if collapsed {
                    assign(&grand[0], at + 2, element, None, out);
                } else {
                    assign(child, at + 1, element, None, out);
                }
            }
            // a MAP and its `key_value` group as well
            LogicalTypeId::Map => {
                let Some(entry) = ty.child_type() else { return };
                let entries = entry.struct_children();
                let child = &fields[0];
                set(out, at + 1, ty);
                let mut next = at + 2;
                for (field, (_, field_ty)) in children(child).iter().zip(entries) {
                    assign(field, next, field_ty, None, out);
                    next += count(field);
                }
            }
            LogicalTypeId::Struct => {
                let arrow_children = match arrow.map(Field::data_type) {
                    Some(DataType::Struct(arrow_children)) => Some(arrow_children),
                    _ => None,
                };
                let mut next = at + 1;
                for (i, (field, (_, field_ty))) in fields.iter().zip(ty.struct_children()).enumerate() {
                    let arrow_child = arrow_children.and_then(|c| c.get(i)).map(|f| f.as_ref());
                    assign(field, next, field_ty, arrow_child, out);
                    next += count(field);
                }
            }
            // the `metadata`, `value` and `typed_value` of a VARIANT are read as the columns they are
            LogicalTypeId::Variant => {
                let Some(DataType::Struct(arrow_children)) = arrow.map(Field::data_type) else {
                    return;
                };
                let mut next = at + 1;
                for field in fields {
                    let arrow_child = arrow_children.iter().find(|f| f.name() == field.name());
                    if let Some(child_ty) = arrow_child.and_then(|f| logical_type(f, false).ok()) {
                        assign(field, next, &child_ty, arrow_child.map(|f| f.as_ref()), out);
                    }
                    next += count(field);
                }
            }
            _ => {}
        }
    }
    let mut out = vec![None; count(root)];
    let mut next = 1;
    for (i, (field, ty)) in root.get_fields().iter().zip(types).enumerate() {
        assign(field, next, ty, fields.get(i), &mut out);
        next += count(field);
    }
    out
}

fn schema_rows(ty: &Type, path: &str, column: &mut i64, rows: &mut Vec<String>, types: &[Option<String>]) {
    let info = ty.get_basic_info();
    let repetition = if *column == 0 {
        root_repetition(path)
    } else {
        info.has_repetition().then(|| info.repetition().to_string())
    };
    let converted = info.converted_type();
    let converted = (converted != parquet::basic::ConvertedType::NONE).then(|| converted.to_string());
    let logical = info.logical_type_ref().and_then(logical_type_text);
    let id = info.has_id().then(|| i64::from(info.id()));
    let (physical, length, scale, precision, children, id_of_column) = match ty {
        Type::PrimitiveType {
            physical_type,
            type_length,
            scale,
            precision,
            ..
        } => (
            Some(physical_type.to_string()),
            (*type_length > 0).then(|| type_length.to_string()),
            Some(i64::from(*scale)),
            Some(i64::from(*precision)),
            None,
            Some(*column),
        ),
        Type::GroupType { fields, .. } => (None, None, None, None, Some(fields.len() as i64), Some(*column)),
    };
    // `column_id`: the index of the element in the schema
    *column += 1;
    rows.push(format!(
        "({}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {})",
        sql_text(path),
        sql_text(info.name()),
        sql_or_null(physical),
        sql_or_null(length),
        sql_or_null(repetition),
        sql_number(children),
        sql_or_null(converted),
        sql_number(scale.filter(|s| *s >= 0)),
        sql_number(precision.filter(|p| *p >= 0)),
        sql_number(id),
        sql_or_null(logical),
        sql_or_null(types.get(*column as usize - 1).cloned().flatten()),
        sql_number(id_of_column),
    ));
    if let Type::GroupType { fields, .. } = ty {
        for field in fields {
            schema_rows(field, path, column, rows, types);
        }
    }
}

/// `parquet_schema`: a row of SQL per element of the schema.
pub fn schema_table_rows(path: &str) -> Result<Vec<String>> {
    let (metadata, _) = read_metadata(path)?;
    let mut rows = Vec::new();
    let root = metadata.file_metadata().schema();
    let fields: Vec<Field> = open_builder(path)
        .map(|builder| builder.schema().fields().iter().map(|f| f.as_ref().clone()).collect())
        .unwrap_or_default();
    let types = file_schema(path, false, Int96As::default(), true)
        .map(|(_, types)| element_types(root, &types, &fields))
        .unwrap_or_default();
    schema_rows(root, path, &mut 0, &mut rows, &types);
    Ok(rows)
}

/// `parquet_kv_metadata`: a row of SQL per key.
pub fn key_value_rows(path: &str) -> Result<Vec<String>> {
    let (metadata, _) = read_metadata(path)?;
    let blob = |text: &str| {
        let bytes: String = text.bytes().map(|b| format!("\\x{b:02X}")).collect();
        format!("'{bytes}'::BLOB")
    };
    Ok(metadata
        .file_metadata()
        .key_value_metadata()
        .map(|pairs| {
            pairs
                .iter()
                .filter(|pair| pair.key != "ARROW:schema")
                .map(|pair| {
                    format!(
                        "({}, {}, {})",
                        sql_text(path),
                        blob(&pair.key),
                        pair.value.as_deref().map_or("NULL".to_string(), blob)
                    )
                })
                .collect()
        })
        .unwrap_or_default())
}

/// The type of `encoding_stats` in `parquet_metadata`.
pub const ENCODING_STATS_TYPE: &str = "STRUCT(page_type VARCHAR, encoding VARCHAR, count INTEGER)[]";
/// The type of `geo_bbox` in `parquet_metadata`.
pub const GEO_BBOX_TYPE: &str = "STRUCT(xmin DOUBLE, xmax DOUBLE, ymin DOUBLE, ymax DOUBLE, zmin DOUBLE, zmax DOUBLE, \
                                 mmin DOUBLE, mmax DOUBLE)";

/// A value of Thrift's compact protocol, as far as the page index needs.
#[derive(Debug)]
pub(super) enum ThriftValue {
    Int(i64),
    Bool(bool),
    Binary(Vec<u8>),
    List(Vec<ThriftValue>),
    Struct(Vec<(i16, ThriftValue)>),
}

impl ThriftValue {
    pub(super) fn field(&self, id: i16) -> Option<&ThriftValue> {
        match self {
            ThriftValue::Struct(fields) => fields.iter().find(|(i, _)| *i == id).map(|(_, v)| v),
            _ => None,
        }
    }

    pub(super) fn int(&self) -> Option<i64> {
        match self {
            ThriftValue::Int(v) => Some(*v),
            _ => None,
        }
    }

    pub(super) fn items(&self) -> &[ThriftValue] {
        match self {
            ThriftValue::List(items) => items,
            _ => &[],
        }
    }
}

pub(super) struct ThriftReader<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) at: usize,
}

impl ThriftReader<'_> {
    fn byte(&mut self) -> Option<u8> {
        let byte = *self.bytes.get(self.at)?;
        self.at += 1;
        Some(byte)
    }

    fn varint(&mut self) -> Option<u64> {
        let mut result = 0u64;
        let mut shift = 0;
        loop {
            let byte = self.byte()?;
            result |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(result);
            }
            shift += 7;
            if shift > 63 {
                return None;
            }
        }
    }

    fn zigzag(&mut self) -> Option<i64> {
        let z = self.varint()?;
        Some(((z >> 1) as i64) ^ -((z & 1) as i64))
    }

    fn value(&mut self, kind: u8) -> Option<ThriftValue> {
        Some(match kind {
            1 => ThriftValue::Bool(true),
            2 => ThriftValue::Bool(false),
            3 => ThriftValue::Int(i64::from(self.byte()? as i8)),
            4..=6 => ThriftValue::Int(self.zigzag()?),
            7 => {
                let bytes = self.bytes.get(self.at..self.at + 8)?;
                self.at += 8;
                ThriftValue::Int(i64::from_le_bytes(bytes.try_into().ok()?))
            }
            8 => {
                let length = self.varint()? as usize;
                let bytes = self.bytes.get(self.at..self.at + length)?.to_vec();
                self.at += length;
                ThriftValue::Binary(bytes)
            }
            9 | 10 => {
                let header = self.byte()?;
                let size = if header >> 4 == 15 {
                    self.varint()? as usize
                } else {
                    (header >> 4) as usize
                };
                let element = header & 0x0f;
                let mut items = Vec::with_capacity(size.min(1 << 16));
                for _ in 0..size {
                    items.push(if element == 1 || element == 2 {
                        ThriftValue::Bool(self.byte()? == 1)
                    } else {
                        self.value(element)?
                    });
                }
                ThriftValue::List(items)
            }
            12 => self.structure()?,
            _ => return None,
        })
    }

    pub(super) fn structure(&mut self) -> Option<ThriftValue> {
        let mut fields = Vec::new();
        let mut last = 0i16;
        loop {
            let header = self.byte()?;
            if header == 0 {
                return Some(ThriftValue::Struct(fields));
            }
            let id = if header >> 4 == 0 {
                self.zigzag()? as i16
            } else {
                last + i16::from(header >> 4)
            };
            last = id;
            fields.push((id, self.value(header & 0x0f)?));
        }
    }
}

/// A Thrift struct of the page index of a file, at `offset` and `length` bytes long.
fn read_thrift_struct(input: &PrefetchFile, offset: i64, length: i32) -> Option<ThriftValue> {
    let bytes = input.page_index_bytes(u64::try_from(offset).ok()?, u64::try_from(length).ok()?)?;
    ThriftReader { bytes: &bytes, at: 0 }.structure()
}

/// The metadata of a footer the crate refuses because a field has another wire type than the Parquet spec gives it
/// (a writer's own field 15 of `ColumnMetaData`, a `column_orders` written as a string): the code Thrift generates
/// for C++ skips such a field (`iprot->skip(ftype)`), and the crate is given the footer without it.
fn lenient_metadata(
    input: &PrefetchFile,
    options: Option<&parquet::file::metadata::ParquetMetaDataOptions>,
) -> Option<ParquetMetaData> {
    let footer = footer_bytes(input)?;
    let mut copier = ThriftCopier {
        reader: ThriftReader { bytes: &footer, at: 0 },
        out: Vec::with_capacity(footer.len()),
        skipped: false,
    };
    copier.copy_struct(Spec::FileMetaData)?;
    if !copier.skipped {
        return None;
    }
    ParquetMetaDataReader::decode_metadata_with_options(&copier.out, options).ok()
}

/// The structs of the footer whose fields [`ThriftCopier`] checks.
#[derive(Clone, Copy)]
enum Spec {
    FileMetaData,
    RowGroup,
    ColumnChunk,
    ColumnMetaData,
}

impl Spec {
    /// The compact type of a field of the spec, and the struct its value (or its list's elements) is.
    fn field(self, id: i16) -> Option<(u8, Option<Spec>)> {
        const BINARY: u8 = 8;
        const LIST: u8 = 9;
        const STRUCT: u8 = 12;
        let (i16_, i32_, i64_) = (4, 5, 6);
        Some(match (self, id) {
            (Spec::FileMetaData, 1) => (i32_, None),
            (Spec::FileMetaData, 2 | 5 | 7) => (LIST, None),
            (Spec::FileMetaData, 3) => (i64_, None),
            (Spec::FileMetaData, 4) => (LIST, Some(Spec::RowGroup)),
            (Spec::FileMetaData, 6 | 9) => (BINARY, None),
            (Spec::FileMetaData, 8) => (STRUCT, None),
            (Spec::RowGroup, 1) => (LIST, Some(Spec::ColumnChunk)),
            (Spec::RowGroup, 2 | 3 | 5 | 6) => (i64_, None),
            (Spec::RowGroup, 4) => (LIST, None),
            (Spec::RowGroup, 7) => (i16_, None),
            (Spec::ColumnChunk, 1 | 9) => (BINARY, None),
            (Spec::ColumnChunk, 2 | 4 | 6) => (i64_, None),
            (Spec::ColumnChunk, 3) => (STRUCT, Some(Spec::ColumnMetaData)),
            (Spec::ColumnChunk, 5 | 7) => (i32_, None),
            (Spec::ColumnChunk, 8) => (STRUCT, None),
            (Spec::ColumnMetaData, 1 | 4 | 15) => (i32_, None),
            (Spec::ColumnMetaData, 2 | 3 | 8 | 13) => (LIST, None),
            (Spec::ColumnMetaData, 5..=7 | 9..=11 | 14) => (i64_, None),
            (Spec::ColumnMetaData, 12 | 16 | 17) => (STRUCT, None),
            _ => return None,
        })
    }
}

/// Copies a Thrift struct without the fields of another wire type than [`Spec`] says. Every field it keeps gets a
/// header with its full id, so that leaving one out doesn't change the ids of the ones after it.
struct ThriftCopier<'a> {
    reader: ThriftReader<'a>,
    out: Vec<u8>,
    skipped: bool,
}

impl ThriftCopier<'_> {
    fn copy_struct(&mut self, spec: Spec) -> Option<()> {
        let mut last = 0i16;
        loop {
            let header = self.reader.byte()?;
            if header == 0 {
                self.out.push(0);
                return Some(());
            }
            let id = if header >> 4 == 0 {
                self.reader.zigzag()? as i16
            } else {
                last + i16::from(header >> 4)
            };
            last = id;
            let kind = header & 0x0f;
            // TRUE and FALSE are the two kinds of a BOOL
            let expected = spec.field(id);
            if expected.is_some_and(|(want, _)| want != kind && !(want == 1 && kind == 2)) {
                self.reader.value(kind)?;
                self.skipped = true;
                continue;
            }
            self.out.push(kind);
            let zigzag = ((i64::from(id) << 1) ^ (i64::from(id) >> 63)) as u64;
            push_varint(&mut self.out, zigzag);
            match expected {
                Some((12, Some(child))) => self.copy_struct(child)?,
                Some((9, Some(child))) => self.copy_list(child)?,
                _ => self.copy_raw(kind)?,
            }
        }
    }

    fn copy_list(&mut self, element: Spec) -> Option<()> {
        let start = self.reader.at;
        let header = self.reader.byte()?;
        let size = if header >> 4 == 15 {
            self.reader.varint()? as usize
        } else {
            (header >> 4) as usize
        };
        if header & 0x0f != 12 {
            self.reader.at = start;
            return self.copy_raw(9);
        }
        self.out.extend_from_slice(&self.reader.bytes[start..self.reader.at]);
        for _ in 0..size {
            self.copy_struct(element)?;
        }
        Some(())
    }

    fn copy_raw(&mut self, kind: u8) -> Option<()> {
        let start = self.reader.at;
        self.reader.value(kind)?;
        self.out.extend_from_slice(&self.reader.bytes[start..self.reader.at]);
        Some(())
    }
}

fn push_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// `parquet_page_index`: a row of SQL for each page of the column chunks with a page index
/// (`ParquetPageIndexProcessor`).
pub fn page_index_rows(path: &str) -> Result<Vec<String>> {
    let input = PrefetchFile::open(path)?;
    let metadata = match cached_metadata(path) {
        Some(metadata) => metadata,
        None => Arc::new(parse_metadata_on(&input, path)?.0),
    };
    // the indexes of a row group are stored next to each other, and are read in one go; those of all row groups, where
    // they are no longer than a coalesced read
    let span = |row_group: &parquet::file::metadata::RowGroupMetaData| {
        row_group
            .columns()
            .iter()
            .flat_map(|chunk| {
                [
                    (chunk.offset_index_offset(), chunk.offset_index_length()),
                    (chunk.column_index_offset(), chunk.column_index_length()),
                ]
            })
            .filter_map(|(offset, length)| {
                let (begin, len) = (u64::try_from(offset?).ok()?, u64::try_from(length?).ok()?);
                (len > 0).then_some((begin, begin.checked_add(len)?))
            })
            .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)))
    };
    let whole = metadata
        .row_groups()
        .iter()
        .filter_map(span)
        .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)));
    if let Some((begin, end)) = whole.filter(|(begin, end)| end - begin <= prefetch::DEFAULT_ACCEPTED_COLUMN_GAP) {
        input.attach_page_index(begin, end - begin);
    }
    let mut rows = Vec::new();
    for (group, row_group) in metadata.row_groups().iter().enumerate() {
        if !input.page_index_attached()
            && let Some((begin, end)) = span(row_group)
        {
            input.prefetch_page_index(begin, end - begin);
        }
        for (column, chunk) in row_group.columns().iter().enumerate() {
            let offset_index = match (chunk.offset_index_offset(), chunk.offset_index_length()) {
                (Some(offset), Some(length)) => read_thrift_struct(&input, offset, length),
                _ => None,
            };
            let column_index = match (chunk.column_index_offset(), chunk.column_index_length()) {
                (Some(offset), Some(length)) => read_thrift_struct(&input, offset, length),
                _ => None,
            };
            let locations = offset_index
                .as_ref()
                .and_then(|o| o.field(1))
                .map(ThriftValue::items)
                .unwrap_or(&[]);
            let null_pages = column_index
                .as_ref()
                .and_then(|c| c.field(1))
                .map(ThriftValue::items)
                .unwrap_or(&[]);
            let min_values = column_index
                .as_ref()
                .and_then(|c| c.field(2))
                .map(ThriftValue::items)
                .unwrap_or(&[]);
            let max_values = column_index
                .as_ref()
                .and_then(|c| c.field(3))
                .map(ThriftValue::items)
                .unwrap_or(&[]);
            let null_counts = column_index.as_ref().and_then(|c| c.field(5)).map(ThriftValue::items);
            let boundary = column_index
                .as_ref()
                .and_then(|c| c.field(4))
                .and_then(ThriftValue::int);
            let pages = locations.len().max(null_pages.len());
            for page in 0..pages {
                let (mut offset, mut size, mut first, mut count) = (None, None, None, None);
                if let Some(location) = locations.get(page) {
                    offset = location.field(1).and_then(ThriftValue::int);
                    size = location.field(2).and_then(ThriftValue::int);
                    first = location.field(3).and_then(ThriftValue::int);
                    let next = locations
                        .get(page + 1)
                        .and_then(|l| l.field(3))
                        .and_then(ThriftValue::int)
                        .unwrap_or(row_group.num_rows());
                    count = match first {
                        Some(first) => Some(next.checked_sub(first).ok_or_else(|| {
                            Error::new(
                                ErrorKind::DataCorruption,
                                format!(
                                    "Failed to read file \"{path}\": metadata is corrupt. Page row count overflows"
                                ),
                            )
                        })?),
                        None => None,
                    };
                }
                let has_bounds = column_index.is_some()
                    && page < null_pages.len()
                    && page < min_values.len()
                    && page < max_values.len();
                let (mut null_page, mut min, mut max, mut nulls, mut order) = (None, None, None, None, None);
                if has_bounds {
                    let is_null = matches!(null_pages[page], ThriftValue::Bool(true));
                    null_page = Some(is_null);
                    let bound = |value: &ThriftValue| match value {
                        ThriftValue::Binary(bytes) if !is_null => statistic_text(chunk.column_descr(), bytes),
                        _ => None,
                    };
                    min = bound(&min_values[page]);
                    max = bound(&max_values[page]);
                    nulls = null_counts.and_then(|n| n.get(page)).and_then(ThriftValue::int);
                    order = boundary.map(|b| match b {
                        1 => "ASCENDING",
                        2 => "DESCENDING",
                        _ => "UNORDERED",
                    });
                }
                rows.push(format!(
                    "({}, {group}, {column}, {}, {page}, {}, {}, {}, {}, {}, {}, {}, {}, {})",
                    sql_text(path),
                    sql_text(&chunk.column_path().parts().join(", ")),
                    sql_number(offset),
                    sql_number(size),
                    sql_number(first),
                    sql_number(count),
                    null_page.map_or("NULL".to_string(), |b| b.to_string()),
                    sql_or_null(min),
                    sql_or_null(max),
                    sql_number(nulls),
                    sql_or_null(order.map(str::to_string)),
                ));
            }
        }
    }
    Ok(rows)
}

/// Whether the file says its interval bloom filters hash normalized intervals.
fn normalized_interval_blooms(metadata: &ParquetMetaData) -> bool {
    metadata.file_metadata().key_value_metadata().is_some_and(|kvs| {
        kvs.iter()
            .any(|kv| kv.key == "pintaildb.interval_bloom_filter" && kv.value.as_deref() == Some("normalized-v1"))
    })
}

/// Whether the bloom filter of the column chunk rules out every one of `values`, of the type `ty` the column is read as
/// (`ParquetStatisticsUtils::BloomFilterExcludes`). The filter is read once, through `input`.
fn bloom_excludes(
    input: &PrefetchFile,
    chunk: &parquet::file::metadata::ColumnChunkMetaData,
    ty: &LogicalType,
    values: &[Value],
    normalized: bool,
) -> Result<bool> {
    let Some((hashes, offset)) = bloom_probe(chunk, ty, values, normalized)? else {
        return Ok(false);
    };
    let length = chunk.bloom_filter_length().map(i64::from);
    Ok(hashes.is_empty()
        || read_bloom_filter(input, offset, length)
            .is_some_and(|filter| hashes.iter().all(|hash| !filter.contains(*hash))))
}

/// The hashes that the bloom filter of the column chunk is asked for, for `values`, and where the filter is; `None`
/// where there is none, or it says nothing of one of them.
fn bloom_probe(
    chunk: &parquet::file::metadata::ColumnChunkMetaData,
    ty: &LogicalType,
    values: &[Value],
    normalized: bool,
) -> Result<Option<(Vec<u64>, u64)>> {
    let offset = chunk.bloom_filter_offset().filter(|offset| *offset > 0);
    if values.is_empty() {
        return Ok(Some((Vec::new(), 0)));
    }
    let Some(offset) = offset else {
        return Ok(None);
    };
    let mut hashes = Vec::with_capacity(values.len());
    for value in values {
        let Some(of_value) = bloom_hashes(chunk, ty, value, normalized)? else {
            return Ok(None);
        };
        hashes.extend(of_value);
    }
    Ok(Some((hashes, offset as u64)))
}

/// The hashes a bloom filter of the column chunk has of `value`, or of what equals it; `None` where the filter says
/// nothing of it.
fn bloom_hashes(
    chunk: &parquet::file::metadata::ColumnChunkMetaData,
    ty: &LogicalType,
    value: &Value,
    normalized: bool,
) -> Result<Option<Vec<u64>>> {
    let (mut probe, mut probe_type) = (value.clone(), ty.clone());
    // the unit the file stores timestamps in
    if ty.id() == LogicalTypeId::Timestamp
        && let Some(parquet::basic::LogicalType::Timestamp(ts)) = chunk.column_descr().logical_type_ref()
    {
        let micros = probe.as_i128().unwrap_or(0) as i64;
        match ts.unit {
            parquet::basic::TimeUnit::MILLIS => {
                probe_type = LogicalType::new(LogicalTypeId::TimestampMs);
                // `TryHashTimestamp`: the infinities are stored as they are
                let finite = micros != i64::MAX && micros != -i64::MAX;
                let stored = if finite { micros.div_euclid(1000) } else { micros };
                probe = Value::new(probe_type.clone(), ValueData::Int64(stored))?;
            }
            parquet::basic::TimeUnit::NANOS => {
                probe_type = LogicalType::new(LogicalTypeId::TimestampNs);
                probe = Value::new(probe_type.clone(), ValueData::Int64(micros.saturating_mul(1000)))?;
            }
            _ => {}
        }
    }
    // `BloomFilterExcludes`: equal floats are 0 and -0, and all NaNs, which hash apart
    let mut hashes = Vec::with_capacity(2);
    match value.data() {
        ValueData::Float(f) if f.is_nan() => return Ok(None),
        ValueData::Double(d) if d.is_nan() => return Ok(None),
        ValueData::Float(f) if *f == 0.0 => {
            hashes.push(crate::execution::parquet_writer::encoding::xxhash64(
                &0.0f32.to_le_bytes(),
            ));
            hashes.push(crate::execution::parquet_writer::encoding::xxhash64(
                &(-0.0f32).to_le_bytes(),
            ));
        }
        ValueData::Double(d) if *d == 0.0 => {
            hashes.push(crate::execution::parquet_writer::encoding::xxhash64(
                &0.0f64.to_le_bytes(),
            ));
            hashes.push(crate::execution::parquet_writer::encoding::xxhash64(
                &(-0.0f64).to_le_bytes(),
            ));
        }
        // `ValueXXH64` of an INTERVAL: only files that hash normalized intervals, and not an interval whose
        // normalization saturates and keeps whole days in its microseconds, which files of other versions hash apart
        ValueData::Interval(interval) => {
            if !normalized || interval.normalize_saturating().micros >= Interval::MICROS_PER_DAY {
                return Ok(None);
            }
            let Some(hash) = crate::execution::parquet_writer::interval_hash_normalized(*interval) else {
                return Ok(None);
            };
            hashes.push(hash);
        }
        _ => {
            let Some(hash) = crate::execution::parquet_writer::bloom_probe_hash(&probe_type, &probe, normalized)?
            else {
                return Ok(None);
            };
            hashes.push(hash);
        }
    }
    Ok(Some(hashes))
}

/// `parquet_bloom_probe`: for each row group of a file, whether the bloom filter of `column` rules `value` out
/// (`ParquetBloomProbeProcessor`), as rows of SQL.
pub fn bloom_probe_rows(path: &str, column: &str, value: &Value) -> Result<Vec<String>> {
    let (metadata, _) = read_metadata(path)?;
    let (names, types) = file_schema(path, false, Int96As::Timestamp, true)?;
    let Some(index) = names.iter().position(|n| n == column) else {
        return Err(invalid(format!("Column {column} not found in {path}")));
    };
    let ty = &types[index];
    // `Value::CastAs`
    let probe = cast_value(value, ty).map_err(|error| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("Failed to cast value: {}", error.message),
        )
    })?;
    let normalized = normalized_interval_blooms(&metadata);
    let input = PrefetchFile::open_unlogged(path)?;
    let mut rows = Vec::new();
    for (group, row_group) in metadata.row_groups().iter().enumerate() {
        let Some(chunk) = row_group
            .columns()
            .iter()
            .find(|c| c.column_path().parts().len() == 1 && c.column_path().parts()[0] == column)
        else {
            continue;
        };
        let excludes = bloom_excludes(&input, chunk, ty, std::slice::from_ref(&probe), normalized)?;
        rows.push(format!("({}, {group}::BIGINT, {excludes})", sql_text(path)));
    }
    Ok(rows)
}

/// A bloom filter of a file: its `BloomFilterHeader`, then `numBytes` of bits.
/// The bloom filter at `offset`, of `length` bytes with its header where the column says so; `None` where it is
/// not one the C++ baseline can use or doesn't fit in the file (the checks of `ParquetStatisticsUtils::BloomFilterExcludes`).
fn read_bloom_filter(
    input: &PrefetchFile,
    offset: u64,
    length: Option<i64>,
) -> Option<crate::execution::parquet_writer::BloomFilter> {
    use parquet::file::reader::Length;
    let file_size = input.len();
    if offset == 0 || offset >= file_size {
        return None;
    }
    let length = match length {
        Some(length) if length <= 0 => return None,
        Some(length) => {
            let length = length as u64;
            if length > file_size || offset > file_size - length {
                return None;
            }
            Some(length)
        }
        None => None,
    };
    // the header and the bits in one read, or where the length isn't known, the bits after the header
    let header = input.bytes_apart(offset, length.unwrap_or(64).min(file_size - offset))?;
    let mut at = 0usize;
    let mut num_bytes = None;
    // Thrift's compact protocol: field headers, then the values; only `numBytes` (1) matters
    fn varint(bytes: &[u8], at: &mut usize) -> Option<u64> {
        let mut result = 0u64;
        let mut shift = 0;
        loop {
            let byte = *bytes.get(*at)?;
            *at += 1;
            result |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(result);
            }
            shift += 7;
        }
    }
    fn skip_struct(bytes: &[u8], at: &mut usize) -> Option<()> {
        loop {
            let byte = *bytes.get(*at)?;
            *at += 1;
            if byte == 0 {
                return Some(());
            }
            if byte >> 4 == 0 {
                varint(bytes, at)?;
            }
            match byte & 0x0f {
                1 | 2 => {}
                3 => *at += 1,
                4..=6 => {
                    varint(bytes, at)?;
                }
                8 => {
                    let length = varint(bytes, at)? as usize;
                    *at += length;
                }
                12 => skip_struct(bytes, at)?,
                _ => return None,
            }
        }
    }
    let mut last = 0i64;
    loop {
        let byte = *header.get(at)?;
        at += 1;
        if byte == 0 {
            break;
        }
        let id = if byte >> 4 == 0 {
            let z = varint(&header, &mut at)?;
            ((z >> 1) as i64) ^ -((z & 1) as i64)
        } else {
            last + i64::from(byte >> 4)
        };
        last = id;
        match byte & 0x0f {
            5 if id == 1 => {
                let z = varint(&header, &mut at)?;
                num_bytes = Some((((z >> 1) as i64) ^ -((z & 1) as i64)) as usize);
            }
            5 | 6 => {
                varint(&header, &mut at)?;
            }
            12 => skip_struct(&header, &mut at)?,
            _ => return None,
        }
    }
    let size = num_bytes?;
    // `ParquetBloomBlock`s of 32 bytes
    let data_start = offset + at as u64;
    if size == 0 || size % 32 != 0 || size as u64 > file_size || data_start > file_size - size as u64 {
        return None;
    }
    if let Some(length) = length
        && (at as u64 > length || size as u64 != length - at as u64)
    {
        return None;
    }
    let data = match header.get(at..at + size) {
        Some(data) => data.to_vec(),
        None => input.bytes_apart(data_start, size as u64)?.to_vec(),
    };
    Some(crate::execution::parquet_writer::BloomFilter { data })
}

/// `parquet_file_metadata`: the row of SQL of a file.
pub fn file_metadata_row(path: &str) -> Result<String> {
    let (metadata, size) = read_metadata(path)?;
    let file = metadata.file_metadata();
    // `ParquetFileMetadataCache::footer_size`: the length the file's last 8 bytes give the footer
    let footer_size = PrefetchFile::open_unlogged(path)
        .ok()
        .and_then(|input| footer_length(&input))
        .unwrap_or(0);
    // `ConvertParquetElementToString` of each `ColumnOrder`, as Thrift prints it
    let column_orders = match file.column_orders() {
        Some(orders) => format!(
            "[{}]::VARCHAR[]",
            orders
                .iter()
                .map(|order| match order {
                    parquet::basic::ColumnOrder::TYPE_DEFINED_ORDER(_) => {
                        "'ColumnOrder(TYPE_ORDER=TypeDefinedOrder())'"
                    }
                    // the orders the C++ Thrift schema has no field for
                    _ => "'ColumnOrder(TYPE_ORDER=<null>)'",
                })
                .collect::<Vec<_>>()
                .join(", ")
        ),
        None => "NULL::VARCHAR[]".to_string(),
    };
    Ok(format!(
        "({}, {}, {}, {}, {}, NULL, NULL, {size}::UBIGINT, {footer_size}::UBIGINT, {column_orders})",
        sql_text(path),
        sql_or_null(file.created_by().map(str::to_string)),
        file.num_rows(),
        metadata.num_row_groups(),
        file.version(),
    ))
}

/// The part of `ParquetScanFunction::ProjectionExpressionPushdown` that reads the file: whether the column of the
/// scan's (only) file at `column` can be read as the byte lengths of its values. Its values are stored without
/// `DELTA_LENGTH_BYTE_ARRAY` in every row group.
pub fn reads_byte_length(scan: &ParquetScanData, column: usize) -> bool {
    let (Some(path), Some(name)) = (scan.files.first().ok().flatten(), scan.names.get(column)) else {
        return false;
    };
    // the footer the bind parsed
    let Ok((metadata, _)) = scan.footers.metadata(&path) else {
        return false;
    };
    let schema = metadata.file_metadata().schema_descr();
    let fields = schema.root_schema().get_fields();
    let Some(root) = fields.iter().position(|field| field.name().eq_ignore_ascii_case(name)) else {
        return false;
    };
    if !fields[root].is_primitive() {
        return false;
    }
    let Some(leaf) = (0..schema.num_columns()).find(|leaf| schema.get_column_root_idx(*leaf) == root) else {
        return false;
    };
    metadata.row_groups().iter().all(|group| {
        group
            .column(leaf)
            .encodings()
            .all(|encoding| encoding != parquet::basic::Encoding::DELTA_LENGTH_BYTE_ARRAY)
    })
}

/// The statistics of a VARIANT column of a Parquet file (Stage 4's port of `TransformColumnStatistics`), worked out
/// in the form of `VariantStatsShreddingState`, merged by `MergeShredding` and given to the catalog as its
/// [`crate::catalog::VariantStatistics`].
mod variant_stats {
    /// Of the `value` leaf of a shredding: whether it has NULLs, whether it has values, and its smallest and
    /// largest bytes.
    type LeafValues = (bool, bool, Option<(Vec<u8>, Vec<u8>)>);

    use super::*;
    use crate::optimizer::statistics::union;

    type Stats = crate::catalog::ColumnStatistics;

    fn unknown() -> Stats {
        Stats::unknown()
    }

    const VARIANT_INCONSISTENT: u8 = 3;

    /// `VariantStatsShreddingState` as the catalog keeps it.
    pub(super) fn to_catalog(state: Option<u8>, shredded: Shredding) -> Option<Box<crate::catalog::VariantStatistics>> {
        use crate::catalog::VariantStatistics as V;
        Some(Box::new(match (state?, shredded) {
            (0, _) => V::Uninitialized,
            (1, _) => V::NotShredded,
            (VARIANT_SHREDDED, Some(shredded)) => V::Shredded(shredded.0, shredded.1),
            _ => V::Inconsistent,
        }))
    }

    /// What [`to_catalog`] made of it, back as a state and a shredding.
    fn from_catalog(variant: Option<Box<crate::catalog::VariantStatistics>>) -> (Option<u8>, Shredding) {
        use crate::catalog::VariantStatistics as V;
        match variant.map(|variant| *variant) {
            None => (None, None),
            Some(V::Uninitialized) => (Some(0), None),
            Some(V::NotShredded) => (Some(1), None),
            Some(V::Shredded(ty, stats)) => (Some(VARIANT_SHREDDED), Some(Box::new((ty, stats)))),
            Some(V::Inconsistent) => (Some(VARIANT_INCONSISTENT), None),
        }
    }

    /// `VariantStats::Merge` of the statistics of two files.
    pub(super) fn merge_catalog(
        a: Option<Box<crate::catalog::VariantStatistics>>,
        b: Option<Box<crate::catalog::VariantStatistics>>,
    ) -> Option<Box<crate::catalog::VariantStatistics>> {
        let (a_state, a_shredded) = from_catalog(a);
        let (b_state, b_shredded) = from_catalog(b);
        let (state, shredded) = merge_variant_state(a_state, a_shredded, b_state, b_shredded);
        to_catalog(state, shredded)
    }

    /// A shredding: the type of a VARIANT's shredded part and its statistics.
    type Shredding = Option<Box<(LogicalType, Stats)>>;

    /// `VariantStats::Merge` of the shredding states and the shredded parts: UNINITIALIZED takes the other,
    /// two shredded alike are merged, and any others that differ are INCONSISTENT.
    fn merge_variant_state(
        a: Option<u8>,
        a_shredded: Shredding,
        b: Option<u8>,
        b_shredded: Shredding,
    ) -> (Option<u8>, Shredding) {
        const UNINITIALIZED: u8 = 0;
        const NOT_SHREDDED: u8 = 1;
        const SHREDDED: u8 = 2;
        const INCONSISTENT: u8 = 3;
        let (Some(a), Some(b)) = (a, b) else {
            return (None, None);
        };
        match (a, b) {
            (_, UNINITIALIZED) => (Some(a), a_shredded),
            (INCONSISTENT, _) => (Some(INCONSISTENT), None),
            (UNINITIALIZED, _) => (Some(b), b_shredded),
            (NOT_SHREDDED, NOT_SHREDDED) => (Some(NOT_SHREDDED), None),
            (SHREDDED, SHREDDED) => match (a_shredded, b_shredded) {
                (Some(x), Some(y)) => match merge_shredding(&x.0, &x.1, &y.0, &y.1) {
                    Some(merged) => (Some(SHREDDED), Some(Box::new(merged))),
                    None => (Some(INCONSISTENT), None),
                },
                _ => (Some(INCONSISTENT), None),
            },
            _ => (Some(INCONSISTENT), None),
        }
    }

    /// `VariantStats::GetTypedStats`: of `STRUCT(typed_value, ...)` its `typed_value`, else itself.
    fn typed_stats<'a>(ty: &'a LogicalType, stats: &'a Stats) -> Option<(&'a LogicalType, &'a Stats)> {
        if ty.id() != LogicalTypeId::Struct {
            return Some((ty, stats));
        }
        Some((&ty.struct_children().first()?.1, stats.children.first()?))
    }

    /// `VariantStats::GetUntypedStats`
    fn untyped_stats(ty: &LogicalType, stats: &Stats) -> Option<Stats> {
        (ty.id() == LogicalTypeId::Struct && ty.struct_children().len() == 2)
            .then(|| stats.children.get(1).cloned().unwrap_or_else(unknown))
    }

    /// `WrapTypedValue`: the shredding of these typed value statistics, with an `untyped_value_index`.
    fn wrap_typed_value(typed_type: LogicalType, typed: Stats, untyped: Option<Stats>) -> (LogicalType, Stats) {
        let nested = matches!(
            typed_type.id(),
            LogicalTypeId::Struct | LogicalTypeId::List | LogicalTypeId::Array
        );
        if untyped.is_none() && !nested {
            return (typed_type, typed);
        }
        let mut fields = vec![("typed_value".to_string(), typed_type)];
        let mut children = vec![typed];
        if let Some(untyped) = untyped {
            fields.push(("untyped_value_index".to_string(), LogicalType::UINTEGER));
            children.push(untyped);
        }
        // `BaseStatistics::CreateEmpty`
        let stats = Stats {
            can_be_null: false,
            can_be_valid: false,
            children,
            ..unknown()
        };
        (LogicalType::struct_type(fields), stats)
    }

    /// `VariantStats::MergeShredding`: of two shreddings the fields they share as alike, `None` if nothing is.
    fn merge_shredding(a_ty: &LogicalType, a: &Stats, b_ty: &LogicalType, b: &Stats) -> Option<(LogicalType, Stats)> {
        let (a_type, a_typed) = typed_stats(a_ty, a)?;
        let (b_type, b_typed) = typed_stats(b_ty, b)?;
        let untyped = match (untyped_stats(a_ty, a), untyped_stats(b_ty, b)) {
            (Some(x), Some(y)) => Some(union(x, y)),
            (x, y) => x.or(y),
        };
        // `CombineValidity`
        let validity = |children: Vec<Stats>| Stats {
            can_be_null: a_typed.can_be_null || b_typed.can_be_null,
            can_be_valid: a_typed.can_be_valid || b_typed.can_be_valid,
            children,
            ..unknown()
        };
        match a_type.id() {
            LogicalTypeId::Struct => {
                if b_type.id() != LogicalTypeId::Struct {
                    return None;
                }
                let b_fields = b_type.struct_children();
                let mut fields = Vec::new();
                let mut children = Vec::new();
                for (at, (name, field)) in a_type.struct_children().iter().enumerate() {
                    let Some(other_at) = b_fields.iter().position(|(other, _)| other == name) else {
                        continue;
                    };
                    let other = &b_fields[other_at].1;
                    if other.id() != field.id() {
                        continue;
                    }
                    let (Some(x), Some(y)) = (a_typed.children.get(at), b_typed.children.get(other_at)) else {
                        continue;
                    };
                    if let Some((ty, stats)) = merge_shredding(field, x, other, y) {
                        fields.push((name.clone(), ty));
                        children.push(stats);
                    }
                }
                if fields.is_empty() {
                    return None;
                }
                Some(wrap_typed_value(
                    LogicalType::struct_type(fields),
                    validity(children),
                    untyped,
                ))
            }
            LogicalTypeId::List => {
                if b_type.id() != LogicalTypeId::List {
                    return None;
                }
                let (x, y) = (a_typed.children.first()?, b_typed.children.first()?);
                let (child_type, child) = merge_shredding(a_type.child_type()?, x, b_type.child_type()?, y)?;
                Some(wrap_typed_value(
                    LogicalType::list(child_type),
                    validity(vec![child]),
                    untyped,
                ))
            }
            _ => {
                if a_type != b_type {
                    return None;
                }
                Some(wrap_typed_value(
                    a_type.clone(),
                    union(a_typed.clone(), b_typed.clone()),
                    untyped,
                ))
            }
        }
    }

    const VARIANT_SHREDDED: u8 = 2;

    /// `TransformColumnStatistics` of a VARIANT group (`metadata`, `value`, `typed_value`): per row group, the shredding
    /// of its `typed_value` with the statistics of its parts, merged across the row groups (`MergeShredding`). Parts
    /// whose statistics can't be told are left unknown, which makes them not fully shredded, rather than the whole
    /// column's statistics going. With `only`, those of that row group alone (`ColumnReader::Stats`).
    pub(super) fn variant_statistics(
        metadata: &ParquetMetaData,
        name: &str,
        only: Option<usize>,
    ) -> Option<crate::catalog::ColumnStatistics> {
        let descriptor = metadata.file_metadata().schema_descr();
        let field = descriptor
            .root_schema()
            .get_fields()
            .iter()
            .find(|field| field.name().eq_ignore_ascii_case(name))?;
        let path = vec![field.name().to_string()];
        let fields = (!field.is_primitive()).then(|| field.get_fields())?;
        if fields.len() != 3
            || fields[0].name() != "metadata"
            || fields[1].name() != "value"
            || fields[2].name() != "typed_value"
        {
            return None;
        }
        // the types the leaves read as
        let arrow = parquet::arrow::parquet_to_arrow_schema(descriptor, None).ok()?;
        let arrow_field = arrow.fields().iter().find(|f| f.name() == field.name())?;
        let DataType::Struct(arrow_parts) = arrow_field.data_type() else {
            return None;
        };
        let arrow_typed = arrow_parts.iter().find(|f| f.name() == "typed_value")?;
        let leaves: Vec<Vec<String>> = (0..descriptor.num_columns())
            .map(|i| descriptor.column(i).path().parts().to_vec())
            .collect();
        let mut merged: Option<(Option<u8>, Shredding)> = None;
        for (at, group) in metadata.row_groups().iter().enumerate() {
            if only.is_some_and(|only| only != at) {
                continue;
            }
            let leaf_stats = |path: &[String], ty: &LogicalType| -> Option<crate::catalog::ColumnStatistics> {
                let leaf = leaves.iter().position(|leaf| leaf == path)?;
                let zone = leaf_zone(metadata, group, leaf, ty, true)?;
                let statistics = group.column(leaf).statistics()?;
                let all_null = statistics.null_count_opt()? >= group.column(leaf).num_values() as u64;
                // `TransformParquetStatistics` of strings: their bounds as the file has them
                let strings = matches!(ty.id(), LogicalTypeId::Varchar | LogicalTypeId::Blob).then(|| {
                    let exact = statistics.min_is_exact() && statistics.max_is_exact();
                    let bounds = statistics
                        .min_bytes_opt()
                        .zip(statistics.max_bytes_opt())
                        .filter(|_| exact && !all_null)
                        .filter(|(min, max)| {
                            ty.id() == LogicalTypeId::Blob
                                || (std::str::from_utf8(min).is_ok() && std::str::from_utf8(max).is_ok())
                        })
                        .map(|(min, max)| (min.to_vec(), max.to_vec()));
                    crate::catalog::StringStatistics {
                        bounds,
                        has_unicode: true,
                        min_length: None,
                        max_length: None,
                        total_length: None,
                    }
                });
                Some(crate::catalog::ColumnStatistics {
                    can_be_null: zone.has_null,
                    can_be_valid: !all_null,
                    min: zone.min.filter(|_| !zone.unknown),
                    max: zone.max.filter(|_| !zone.unknown),
                    strings,
                    ..unknown()
                })
            };
            let value_leaf = |path: &[String]| -> Option<LeafValues> {
                let leaf = leaves.iter().position(|leaf| leaf == path)?;
                let statistics = group.column(leaf).statistics()?;
                let nulls = statistics.null_count_opt()?;
                let bounds = statistics
                    .min_bytes_opt()
                    .zip(statistics.max_bytes_opt())
                    .map(|(min, max)| (min.to_vec(), max.to_vec()));
                Some((nulls > 0, nulls < group.column(leaf).num_values() as u64, bounds))
            };
            let shredding = variant_node_stats(&path, &fields[1], &fields[2], arrow_typed, &leaf_stats, &value_leaf)?;
            let state = (Some(VARIANT_SHREDDED), Some(Box::new(shredding)));
            merged = Some(match merged {
                None => state,
                Some((state_a, shredded_a)) => merge_variant_state(state_a, shredded_a, state.0, state.1),
            });
        }
        let (variant_state, variant_shredded) = merged?;
        Some(crate::catalog::ColumnStatistics {
            variant: to_catalog(variant_state, variant_shredded),
            // `SetHasNoNull` and `SetHasNull`: the validity of the column is not known
            can_be_null: true,
            can_be_valid: true,
            ..unknown()
        })
    }

    /// `ConvertShreddedStatsItem`: the shredding of a part of a VARIANT, `STRUCT(typed_value, untyped_value_index)`,
    /// and its statistics, of its `value` and `typed_value` at `path`.
    fn variant_node_stats(
        path: &[String],
        value: &parquet::schema::types::Type,
        typed_value: &parquet::schema::types::Type,
        arrow: &Field,
        leaf_stats: &dyn Fn(&[String], &LogicalType) -> Option<crate::catalog::ColumnStatistics>,
        value_leaf: &dyn Fn(&[String]) -> Option<LeafValues>,
    ) -> Option<(LogicalType, crate::catalog::ColumnStatistics)> {
        let child = |name: &str| {
            let mut path = path.to_vec();
            path.push(name.to_string());
            path
        };
        // `ConvertUnshreddedStats`: of the values that are not shredded, NULLs or VARIANT NULLs (a lone 0 byte) alone
        // leave the part fully shredded
        let untyped = match value_leaf(&child(value.name())) {
            None => unknown(),
            Some((has_null, has_value, bounds)) => {
                let mut stats = crate::catalog::ColumnStatistics {
                    can_be_null: has_null,
                    can_be_valid: has_value,
                    ..unknown()
                };
                if has_value {
                    match bounds {
                        Some((min, max)) if min == [0] && max == [0] => {
                            stats.min = Some(Value::uinteger(0));
                            stats.max = Some(Value::uinteger(0));
                        }
                        Some(_) => {}
                        None => stats = unknown(),
                    }
                }
                stats
            }
        };
        let (typed_type, typed) =
            variant_typed_stats(&child(typed_value.name()), typed_value, arrow, leaf_stats, value_leaf)?;
        let ty = LogicalType::struct_type(vec![
            ("typed_value".to_string(), typed_type),
            ("untyped_value_index".to_string(), LogicalType::UINTEGER),
        ]);
        // `BaseStatistics::CreateEmpty` of the part itself
        let stats = crate::catalog::ColumnStatistics {
            can_be_null: false,
            can_be_valid: false,
            children: vec![typed, untyped],
            ..unknown()
        };
        Some((ty, stats))
    }

    /// `ConvertShreddedStats` of a `typed_value` at `path`: of a leaf its statistics, of a LIST those of its elements,
    /// of a group those of its fields (`VariantColumnReader::TypedValueLayoutToType` for the type).
    fn variant_typed_stats(
        path: &[String],
        typed_value: &parquet::schema::types::Type,
        arrow: &Field,
        leaf_stats: &dyn Fn(&[String], &LogicalType) -> Option<crate::catalog::ColumnStatistics>,
        value_leaf: &dyn Fn(&[String]) -> Option<LeafValues>,
    ) -> Option<(LogicalType, crate::catalog::ColumnStatistics)> {
        let child = |name: &str| {
            let mut path = path.to_vec();
            path.push(name.to_string());
            path
        };
        // the `typed_value` and `value` of a part, as the file and as Arrow have them
        let parts = |group: &parquet::schema::types::Type, arrow: &Field| -> Option<(_, _, Field)> {
            let parts = group.get_fields();
            let value = parts.iter().find(|part| part.name() == "value")?.clone();
            let typed = parts.iter().find(|part| part.name() == "typed_value")?.clone();
            let DataType::Struct(arrow_parts) = arrow.data_type() else {
                return None;
            };
            let arrow_typed = arrow_parts.iter().find(|f| f.name() == "typed_value")?.as_ref().clone();
            Some((value, typed, arrow_typed))
        };
        if typed_value.is_primitive() {
            let ty = field_type(arrow).ok()?;
            let stats = leaf_stats(path, &ty).unwrap_or_else(unknown);
            return Some((ty, stats));
        }
        let fields = typed_value.get_fields();
        let is_list = matches!(
            typed_value.get_basic_info().logical_type_ref(),
            Some(parquet::basic::LogicalType::List)
        ) || typed_value.get_basic_info().converted_type() == parquet::basic::ConvertedType::LIST;
        if is_list {
            // three levels: the LIST, its repeated group, and the element with its `value` and `typed_value`
            let repeated = fields.first()?;
            let element = repeated.get_fields().first()?;
            let element_path = {
                let mut path = child(repeated.name());
                path.push(element.name().to_string());
                path
            };
            let (DataType::List(arrow_element) | DataType::LargeList(arrow_element)) = arrow.data_type() else {
                return None;
            };
            let (value, typed, arrow_typed) = parts(element, arrow_element)?;
            let (element_type, element_stats) =
                variant_node_stats(&element_path, &value, &typed, &arrow_typed, leaf_stats, value_leaf)?;
            let stats = crate::catalog::ColumnStatistics {
                children: vec![element_stats],
                ..unknown()
            };
            return Some((LogicalType::list(element_type), stats));
        }
        // an object: a group of fields, each with its `value` and `typed_value`
        let mut types = Vec::with_capacity(fields.len());
        let mut children = Vec::with_capacity(fields.len());
        let DataType::Struct(arrow_fields) = arrow.data_type() else {
            return None;
        };
        for field in fields {
            let arrow_field = arrow_fields.iter().find(|f| f.name() == field.name())?;
            let (value, typed, arrow_typed) = parts(field, arrow_field)?;
            let (field_type, field_stats) = variant_node_stats(
                &child(field.name()),
                &value,
                &typed,
                &arrow_typed,
                leaf_stats,
                value_leaf,
            )?;
            types.push((field.name().to_string(), field_type));
            children.push(field_stats);
        }
        let stats = crate::catalog::ColumnStatistics { children, ..unknown() };
        Some((LogicalType::struct_type(types), stats))
    }

    /// What the statistics of row group `group` say of the leaf `leaf`, read as a `ty`. With `float_bounds`, the bounds
    /// of floats are taken as `TransformParquetStatistics` takes them: as they are, but for a maximum of NaN where the
    /// file says there are NaNs (`CreateFloatingPointStats`).
    fn leaf_zone(
        metadata: &ParquetMetaData,
        group: &parquet::file::metadata::RowGroupMetaData,
        leaf: usize,
        ty: &LogicalType,
        float_bounds: bool,
    ) -> Option<crate::catalog::ColumnZone> {
        use parquet::basic::Type as Physical;
        let descriptor = metadata.file_metadata().schema_descr().column(leaf);
        // (nothing is known then, and reading the column fails)
        if impossible_nulls(group.column(leaf)).is_some() {
            return None;
        }
        let statistics = group.column(leaf).statistics()?;
        // (of a leaf in a list, its values rather than the rows)
        let rows = group.column(leaf).num_values() as u64;
        let nulls = statistics.null_count_opt()?;
        let mut zone = crate::catalog::ColumnZone {
            has_null: nulls > 0,
            ..crate::catalog::ColumnZone::default()
        };
        if nulls >= rows {
            return Some(zone);
        }
        // NaNs are left out of float bounds, but are the largest values to the C++ baseline; INT96 bounds compare bytes
        let float = matches!(descriptor.physical_type(), Physical::FLOAT | Physical::DOUBLE)
            || matches!(ty.id(), LogicalTypeId::Float | LogicalTypeId::Double);
        let bounded = descriptor.physical_type() != Physical::INT96 && (!float || float_bounds);
        // byte arrays with only the deprecated bounds may be ordered as signed bytes
        let deprecated = statistics.is_min_max_deprecated()
            && matches!(
                descriptor.physical_type(),
                Physical::BYTE_ARRAY | Physical::FIXED_LEN_BYTE_ARRAY
            );
        let bound = |bytes: Option<&[u8]>, exact: bool| -> Option<Value> {
            let bytes = bytes?;
            // `StringStatsAreValid`: exact bounds of a VARCHAR that are not UTF-8 are bogus
            if ty.id() == LogicalTypeId::Varchar && std::str::from_utf8(bytes).is_err() {
                return None;
            }
            let text = statistic_text(&descriptor, bytes)?;
            if !exact || deprecated {
                return None;
            }
            try_cast_value(&Value::varchar(text), ty)
        };
        let min = bound(statistics.min_bytes_opt(), statistics.min_is_exact());
        let max = bound(statistics.max_bytes_opt(), statistics.max_is_exact());
        let max = match max {
            Some(_) if float && statistics.nan_count_opt().is_some_and(|nans| nans > 0) => {
                try_cast_value(&Value::varchar("nan"), ty)
            }
            max => max,
        };
        match (min, max) {
            (Some(min), Some(max)) if bounded => {
                zone.min = Some(min);
                zone.max = Some(max);
            }
            _ => zone.unknown = true,
        }
        Some(zone)
    }
}

#[cfg(test)]
mod footer_check_tests {
    use super::{footer_checked, mark_footer_checked};

    /// A footer found fine is not checked again while the file stays as it is, and is once it changes.
    #[test]
    fn a_checked_footer_is_kept_for_the_file_as_it_is() {
        let directory = std::env::temp_dir().join(format!("pintail-footer-checked-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("t.parquet");
        let file = path.to_str().unwrap();
        std::fs::write(&path, b"PAR1 first PAR1").unwrap();
        assert!(!footer_checked(file));
        mark_footer_checked(file);
        assert!(footer_checked(file));
        // spelled another way, the same file
        let other = format!("{}/./t.parquet", directory.to_str().unwrap());
        assert!(footer_checked(&other));
        // rewritten: another size
        std::fs::write(&path, b"PAR1 the second PAR1").unwrap();
        assert!(!footer_checked(file));
        mark_footer_checked(file);
        // rewritten at the same size, later
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&path, b"PAR1 the thirds PAR1").unwrap();
        assert!(!footer_checked(file));
        assert!(!footer_checked(directory.join("missing.parquet").to_str().unwrap()));
        std::fs::remove_dir_all(&directory).ok();
    }
}
