// Ported from cpp-baseline/src/catalog/{catalog,catalog_set}.cpp,
// cpp-baseline/src/catalog/catalog_entry/{duck_schema_entry,macro_catalog_entry,sequence_catalog_entry,
// table_catalog_entry,view_catalog_entry}.cpp and
// cpp-baseline/src/common/exception/catalog_exception.cpp @ rust-port-baseline
//
//! The catalog: schemas with their tables and views, in memory. Names are case-insensitive and keep the
//! case they were created with. A transaction works on a copy of all of it: see `fork`.

use crate::planner::expression::{BoundExpr, BoundExprKind};
use parking_lot::{Mutex, RwLock};
use pintaildb_common::STANDARD_VECTOR_SIZE;
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::string_util::similarity_rating;
use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::vector::{DataChunk, SelectionVector, Vector};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_gpu::scan::{DOUBLE_ROWS, decimal, double_key};
use pintaildb_parser::ast::{Expr, MacroFunction, SelectStatement, sql_identifier, sql_quoted_identifier};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, OnceLock, Weak};

pub mod default_types;
pub mod defaults;
mod defaults_table;
mod fork;
mod macro_calls;
pub use fork::failed_commit;
mod row_ids;
pub mod trigger;
mod used_types;
pub use fork::{CatalogVersions, Fork, RowVersions, TableOrigin, tick};
pub use macro_calls::{IsBuiltIn, TableDependent, table_dependents};
pub use row_ids::{IdSet, MAX_ROW_ID, RowIds};
pub use trigger::{TriggerCatalogEntry, TriggerEvent, TriggerForEach, TriggerTiming};
pub use used_types::UsedType;
pub(crate) use used_types::{types_after_used, used_first};

/// The name of the in-memory database's catalog.
pub const DEFAULT_CATALOG: &str = "memory";
/// The catalog of the built-in entries (`SYSTEM_CATALOG`): the views of `pg_catalog`,
/// `information_schema` and the `pintaildb_*` views of `main`.
pub const SYSTEM_CATALOG: &str = "system";
/// The schema used when a name is not qualified (`DEFAULT_SCHEMA`).
pub const DEFAULT_SCHEMA: &str = "main";

/// `QualifiedName::ParseComponents`: the parts of a dotted name, of which a part with a `.` is in double quotes (a
/// doubled one standing for itself); anything else is taken as it is, keywords and spaces included.
pub fn parse_qualified_name(input: &str) -> Result<Vec<String>> {
    let fail = |what: &str| Err(Error::new(ErrorKind::Parser, format!("{what} (input: {input})")));
    let chars: Vec<char> = input.chars().collect();
    let mut result = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let mut entry = String::new();
        if chars[index] == '"' {
            // `StringUtil::TryParseQuotedString`
            index += 1;
            let mut closed = false;
            while index < chars.len() {
                if chars[index] == '"' {
                    if chars.get(index + 1) == Some(&'"') {
                        entry.push('"');
                        index += 2;
                        continue;
                    }
                    index += 1;
                    closed = true;
                    break;
                }
                entry.push(chars[index]);
                index += 1;
            }
            if !closed {
                return fail("Unterminated quote in qualified name!");
            }
            if entry.is_empty() {
                return fail("Zero-length delimited identifier in qualified name!");
            }
            if index < chars.len() && chars[index] != '.' {
                return fail("Unexpected character after a quoted identifier in a qualified name!");
            }
        } else {
            while index < chars.len() && chars[index] != '.' {
                if chars[index] == '"' {
                    return fail("Unexpected quote in the middle of a qualified name component!");
                }
                entry.push(chars[index]);
                index += 1;
            }
        }
        result.push(entry);
        if index < chars.len() {
            index += 1;
        }
    }
    Ok(result)
}

/// The part of a connection's `CatalogSearchPath` that is about the catalog a statement runs in: the schema
/// what is created without a schema goes into (`GetDefaultSchema`), and the schemas a name without one is looked
/// up in, after the temporary one (`GetSchemasForCatalog`). The client sets it while it runs a statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchPath {
    pub default: String,
    pub schemas: Vec<String>,
}

impl Default for SearchPath {
    fn default() -> Self {
        Self {
            default: DEFAULT_SCHEMA.to_string(),
            schemas: vec![DEFAULT_SCHEMA.to_string()],
        }
    }
}

thread_local! {
    static SEARCH_PATH: std::cell::RefCell<SearchPath> = std::cell::RefCell::new(SearchPath::default());
}

/// Sets the search path of this thread until it is dropped, when the one before comes back.
pub struct SearchPathGuard(Option<SearchPath>);

impl SearchPathGuard {
    pub fn set(path: SearchPath) -> Self {
        Self(Some(SEARCH_PATH.with(|current| current.replace(path))))
    }
}

impl Drop for SearchPathGuard {
    fn drop(&mut self) {
        if let Some(previous) = self.0.take() {
            SEARCH_PATH.with(|current| *current.borrow_mut() = previous);
        }
    }
}

/// The schema of what is named without one (`CatalogSearchPath::GetDefaultSchema`).
pub fn default_schema() -> String {
    SEARCH_PATH.with(|path| path.borrow().default.clone())
}

/// The schemas a name without one is looked up in, after the temporary one.
pub fn search_schemas() -> Vec<String> {
    SEARCH_PATH.with(|path| path.borrow().schemas.clone())
}
/// Where temporary objects live, ahead of the other schemas on the search path. The C++ baseline has a
/// `temp` catalog per connection; here it is one schema, which connections share.
pub const TEMP_SCHEMA: &str = "temp";
/// `DEFAULT_ROW_GROUP_SIZE`.
const ROW_GROUP_ROWS: usize = 122_880;

/// A column of a table (`ColumnDefinition`).
#[derive(Debug, Clone)]
pub struct ColumnDefinition {
    pub name: String,
    pub ty: LogicalType,
    /// The value of the column when an INSERT leaves it out; NULL without one.
    pub default_value: Option<BoundExpr>,
    /// A `NOT NULL` constraint.
    pub not_null: bool,
    /// The default as it was written.
    pub default_text: Option<String>,
    /// What `COMMENT ON COLUMN` said.
    pub comment: Option<String>,
    /// The `CompressionType` of `USING COMPRESSION`, if it says one: a checkpoint stores the column with only
    /// that method, or UNCOMPRESSED where it can't.
    pub compression: Option<u8>,
}

/// A generated column: not stored, only an expression over the other columns.
#[derive(Debug, Clone)]
pub struct GeneratedColumn {
    pub name: String,
    pub ty: LogicalType,
    /// Reads columns by bare name.
    pub expr: Expr,
    /// The expression over the stored columns, by index.
    pub bound: BoundExpr,
    /// Among all the columns of the table.
    pub position: usize,
}

/// A column of a table as a query sees it (`ColumnList::Logical`).
pub struct LogicalColumn<'a> {
    pub name: &'a str,
    pub ty: &'a LogicalType,
    pub definition: Option<&'a ColumnDefinition>,
    pub generated: Option<&'a Expr>,
}

impl ColumnDefinition {
    pub fn new(name: impl Into<String>, ty: LogicalType) -> Self {
        Self {
            name: name.into(),
            ty,
            default_value: None,
            not_null: false,
            default_text: None,
            comment: None,
            compression: None,
        }
    }
}

/// The rows of a table that stay in a database file: row groups that can be read one at a time,
/// and only the columns that are needed.
/// The rows of a row group a vector of each column at a time (`ColumnData::Scan` with a `ColumnScanState`), for a
/// source that can decode them that way instead of the whole group at once.
pub trait GroupVectors: Send + Sync {
    /// The next vector of rows, `None` past the last.
    fn next_chunk(&mut self) -> Result<Option<DataChunk>>;
    /// The rows of the group.
    fn rows(&self) -> usize;
    /// Before the first chunk: only rows `rows` are read, a part of those [`TableSource::part_starts`] gave, and the
    /// rows before them not decoded (`ColumnScanState::Skip`).
    fn read_part(&mut self, rows: std::ops::Range<usize>) -> Result<()>;
}

/// A column of a row group as it is in its blocks, for what decodes it itself (a GPU, `execution/gpu_scan.rs`): the
/// blocks, and for each vector of [`pintaildb_common::STANDARD_VECTOR_SIZE`] rows where its values are packed.
#[derive(Debug, Default)]
pub struct PackedColumn {
    /// the blocks, held for as long as this is
    pub blocks: Vec<Arc<Vec<u8>>>,
    pub vectors: Vec<PackedVector>,
    /// of a string column, the entries of each dictionary, which the packed values are places in
    pub dictionaries: Vec<DataChunk>,
    /// whether a row can be NULL. Its packed value then says nothing ([`TableSource::packed_validity`] tells which rows
    /// are), but for strings, whose NULLs are entry 0 of a dictionary
    pub nulls: bool,
    /// values no block has as they are here, which the vectors of block [`PackedVector::MADE`] are in
    pub made: Vec<i64>,
    /// of a `DOUBLE` column, whether a value can be -0.0, which its keys do not tell from 0.0
    pub negative_zero: bool,
}

/// Where the blocks of a column of a row group are ([`TableSource::column_place`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ColumnPlace {
    Memory,
    Disk,
    /// some are to be fetched over a network
    Remote,
}

/// Value `row` of a vector of a [`PackedColumn`]: `base + row * delta` and the `bits` bits of it packed from byte
/// `byte` of block `block` on, lowest bit first; added up in 64 bits, wrapping. If it is `running`, the bits of all rows
/// of the vector up to `row` are added, as each is the difference to the value before.
///
/// Of a `DOUBLE` column, there is one for every [`pintaildb_gpu::scan::DOUBLE_ROWS`] rows, half a vector, and that sum is a
/// number as `form` says, which is read as its [`pintaildb_gpu::scan::double_key`].
#[derive(Debug, Clone, Copy, Default)]
pub struct PackedVector {
    pub block: usize,
    pub byte: usize,
    pub bits: u32,
    pub base: i64,
    pub delta: i64,
    pub running: bool,
    /// which of the dictionaries its values are places in
    pub dictionary: usize,
    /// of values stored once for a run of rows: where each run starts. Then what is packed are the runs' values, and the
    /// value of a row is that of its run
    pub runs: Option<PackedRuns>,
    pub form: PackedForm,
}

/// What the integers of a [`PackedVector`] are.
#[derive(Debug, Clone, Copy, Default)]
pub enum PackedForm {
    /// the values, or keys of `DOUBLE`s
    #[default]
    Values,
    /// `DOUBLE`s by their bits
    Bits,
    /// `DOUBLE`s as ALP has them: times 10^`factor`, then times 10^-`exponent`
    Decimals {
        factor: u8,
        exponent: u8,
        exceptions: Option<PackedExceptions>,
    },
}

/// The rows of a [`PackedVector`] whose value is another than the packed one. From byte `byte` of [`PackedColumn::made`] on, a
/// word for every 32 rows as [`PackedRuns`] has them, with a bit for each such row; after the words of all
/// [`pintaildb_gpu::scan::DOUBLE_ROWS`] rows, the keys of those `values` rows.
#[derive(Debug, Clone, Copy)]
pub struct PackedExceptions {
    pub byte: usize,
    pub values: usize,
}

/// Which run each row of a vector is in: for every 32 rows, from byte `byte` of [`PackedColumn::made`] on, a word whose
/// low 32 bits have one set for each row that starts a run, and whose high 32 say how many runs start before them, from
/// the first run whose value is packed on.
#[derive(Debug, Clone, Copy)]
pub struct PackedRuns {
    pub byte: usize,
    /// how many runs have a value there
    pub values: u32,
}

impl PackedVector {
    /// The `block` of vectors in [`PackedColumn::made`].
    pub const MADE: usize = usize::MAX;
}

impl PackedColumn {
    /// The first `rows` values of vector `vector`, as what the column is made for reads them; `None` where they are not in its
    /// blocks. For a sample: it reads a value at a time.
    pub fn values(&self, vector: usize, rows: usize) -> Option<Vec<i64>> {
        let at = self.vectors.get(vector)?;
        let word = |byte: usize| Some(*self.made.get(byte / 8)? as u64);
        let byte = |byte: usize| match at.block {
            PackedVector::MADE => Some((word(byte)? >> (8 * (byte % 8))) as u8),
            block => self.blocks.get(block)?.get(byte).copied(),
        };
        let packed = |place: usize| {
            let first = place * at.bits as usize;
            let last = first + at.bits as usize;
            // up to 64 bits from any bit on are in 9 bytes
            let mut bytes = (first / 8..last.div_ceil(8)).enumerate();
            let bits = bytes.try_fold(0u128, |bits, (i, b)| {
                Some(bits | u128::from(byte(at.byte + b)?) << (8 * i))
            })?;
            Some((bits >> (first % 8)) as u64 & u64::MAX.checked_shr(64 - at.bits).unwrap_or(0))
        };
        let mut sum = 0u64;
        let value = |row: usize| {
            let place = match at.runs {
                None => row,
                Some(runs) => {
                    let word = word(runs.byte + row / 32 * 8)?;
                    let starts = ((word as u32) << (31 - row % 32)).count_ones() as usize;
                    ((word >> 32) as usize + starts)
                        .checked_sub(1)?
                        .min((runs.values as usize).saturating_sub(1))
                }
            };
            let mut value = packed(place)?;
            if at.running {
                sum = sum.wrapping_add(value);
                value = sum;
            }
            let line = at.base.wrapping_add(at.delta.wrapping_mul(row as i64));
            let value = line.wrapping_add(value as i64);
            match at.form {
                PackedForm::Values => Some(value),
                PackedForm::Bits => Some(double_key(f64::from_bits(value as u64))),
                PackedForm::Decimals {
                    factor,
                    exponent,
                    exceptions,
                } => {
                    if let Some(exceptions) = exceptions {
                        let word = word(exceptions.byte + row / 32 * 8)?;
                        if word >> (row % 32) & 1 == 1 {
                            let before =
                                (word >> 32) as usize + ((word as u32) << (31 - row % 32)).count_ones() as usize;
                            let at = exceptions.byte / 8 + DOUBLE_ROWS / 32 + before - 1;
                            return self.made.get(at).copied();
                        }
                    }
                    Some(double_key(decimal(value, factor, exponent)))
                }
            }
        };
        (0..rows).map(value).collect()
    }
}

/// A column of a row group read a vector at a time (`ColumnData::Select` with a `ColumnScanState`): what a filtered
/// scan reads, a vector after another.
pub trait ColumnVectors: Send {
    /// Before the first read: only rows of `rows` are read, others by readers of their own, so that what is decoded for
    /// all rows of a segment may not be worth it.
    fn read_part(&mut self, rows: std::ops::Range<usize>);
    /// Rows `rows` (ascending, of the group) of the rows `window` of the group, which come after those read before.
    fn select(&mut self, window: std::ops::Range<usize>, rows: &[u32]) -> Result<Vector>;
}

impl std::fmt::Debug for dyn GroupVectors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GroupVectors")
            .field("rows", &self.rows())
            .finish_non_exhaustive()
    }
}

/// What a scan reads of a column of a table: all of it, or only a field of a STRUCT column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanColumn {
    pub column: usize,
    /// the place of the field in the STRUCT, then of the field in that one, and so on; empty for the whole column
    pub field: Vec<usize>,
}

impl From<usize> for ScanColumn {
    fn from(column: usize) -> Self {
        Self {
            column,
            field: Vec::new(),
        }
    }
}

pub trait TableSource: std::fmt::Debug + Send + Sync {
    /// The source as what it is, for the checkpoint that wrote it.
    fn as_any(&self) -> &dyn std::any::Any;
    /// Its rows that aren't deleted.
    fn row_count(&self) -> usize;
    /// Their ids.
    fn row_ids(&self) -> RowIds;
    fn group_count(&self) -> usize;
    /// The rows of a group that aren't deleted.
    fn group_rows(&self, group: usize) -> usize;
    /// The rows of a group, with `columns` of the table in that order.
    fn read_group(&self, group: usize, columns: &[usize]) -> Result<DataChunk>;
    /// The rows of a group with `columns` of the table in that order, a vector at a time, where the source can read
    /// them so; `None` where it reads the group with [`Self::read_group`], which gives whole columns. A field of a NULL
    /// STRUCT is NULL.
    fn group_vectors(&self, _group: usize, _columns: &[ScanColumn]) -> Result<Option<Box<dyn GroupVectors>>> {
        Ok(None)
    }
    /// Where each of `parts` parts of a group starts, and the group's end, when threads can each read a part of it on
    /// their own with [`Self::group_vectors`] or [`Self::column_vectors`] of `columns`, reading hardly anything
    /// twice; `None` where they would, or where a column is only read whole. The starts are of whole vectors.
    fn part_starts(&self, _group: usize, _columns: &[ScanColumn], _parts: usize) -> Result<Option<Vec<usize>>> {
        Ok(None)
    }
    /// A reader of `column` of a group a vector at a time, where the source can read it so; `None` where it reads
    /// rows with [`Self::fetch_rows`], of whole columns.
    fn column_vectors(&self, _group: usize, _column: &ScanColumn) -> Result<Option<Box<dyn ColumnVectors>>> {
        Ok(None)
    }
    /// Rows `rows` (ascending) of `column` of a group (`ColumnData::Select`): what a scan reads once a
    /// filter has left only some rows. Unless the source can read rows on their own, the group's column
    /// is read and the rows taken from it.
    fn fetch_rows(&self, group: usize, column: usize, rows: &[u32]) -> Result<Vector> {
        let chunk = self.read_group(group, &[column])?;
        let mut vector = chunk.column(0).clone();
        // all the rows, in order: the column as it is
        let all = rows.len() == chunk.len() && rows.iter().enumerate().all(|(i, &row)| row as usize == i);
        if !all {
            vector.slice(&SelectionVector::from_vec(rows.to_vec()), rows.len());
        }
        Ok(vector)
    }
    /// [`Self::fetch_rows`] of rows of only a part of the group, which one of the threads that share it reads: on its
    /// own where the source can, so that the threads don't each read the whole group.
    fn fetch_rows_of_part(&self, group: usize, column: usize, rows: &[u32]) -> Result<Vector> {
        self.fetch_rows(group, column, rows)
    }
    /// `column` of a group as it is in its blocks, where it has no deleted rows and is stored so that
    /// [`PackedVector`]s say where its values are; `None` otherwise. Dictionaries of more than `max_entries` strings
    /// are not given.
    fn packed_column(&self, _group: usize, _column: usize, _max_entries: usize) -> Result<Option<PackedColumn>> {
        Ok(None)
    }
    /// Which rows of `column` of a group are not NULL, as a packed column of 1 and 0; `None` where it has deleted rows or
    /// is not in a file. Not for strings, whose NULLs [`Self::packed_column`] has.
    fn packed_validity(&self, _group: usize, _column: usize) -> Result<Option<PackedColumn>> {
        Ok(None)
    }
    /// Where `column` of a group is, for what [`Self::packed_column`] would read.
    fn column_place(&self, _group: usize, _column: usize) -> Result<ColumnPlace> {
        Ok(ColumnPlace::Memory)
    }
    /// All of it.
    fn read_all(&self) -> Result<ColumnDataCollection>;
    /// What the file says about the values of the table's columns, without reading them.
    fn column_statistics(&self) -> Option<Vec<ColumnStatistics>>;
    /// The `DistinctStatistics` of each column that the file has, without reading the rows: `None` if there is
    /// a column of a type that has them and they are not known.
    fn distinct_states(&self) -> Option<Vec<Option<crate::optimizer::distinct_statistics::DistinctState>>> {
        None
    }
    /// What the file says about a column per group, without reading its values.
    fn zones(&self, column: usize) -> Result<Vec<ColumnZone>>;
    /// `ColumnSegment` statistics: per segment of a column, or of the field at `path` of a STRUCT column, the id of
    /// the row it starts at ([`Self::row_ids`], which leave gaps where row groups were dropped), its rows as they are
    /// stored and what is known of its values. None where the source keeps none.
    fn segment_zones(&self, _column: usize, _path: &[usize]) -> Result<Vec<(usize, usize, ColumnZone)>> {
        Ok(Vec::new())
    }
    /// Of the row group from `row_start` with `rows` rows as it is stored, how a VARIANT column of it is shredded:
    /// the type of its typed part, or `None` when it is not; `None` when there is no such row group.
    fn variant_shredding(&self, _row_start: u64, _rows: usize, _column: usize) -> Option<Option<LogicalType>> {
        None
    }
    /// Of a row group, the field at `keys` of the VARIANT `column`, as `variant_extract` gives it, read from the
    /// typed part where every value of it is there (`PushdownShreddedFieldExtract`); `None` where it is not.
    fn variant_field(&self, _group: usize, _column: usize, _keys: &[String]) -> Result<Option<Vector>> {
        Ok(None)
    }
    /// Whether row group `group` stores the VARIANT `column` shredded.
    fn variant_group_shredded(&self, _group: usize, _column: usize) -> bool {
        false
    }
    /// [`Self::variant_shredding`] of each row group and each of `columns`.
    fn all_variant_shredding(&self, _columns: &[usize]) -> HashMap<(u64, usize, usize), Option<LogicalType>> {
        HashMap::new()
    }
    /// `pragma_storage_info`: the segments, in the order that C++ lists them. Reading what fills
    /// `segment_info` takes their blocks, so that is only done on request. Listing a column loads it, unless
    /// `loaded_only` leaves out the columns that aren't (`loaded_segments_only`).
    fn segments(&self, include_info: bool, loaded_only: bool) -> Result<Vec<SegmentInfo>>;
}

/// What writes the row groups of an append to blocks of their own ahead of a checkpoint (`OptimisticDataWriter`): of
/// a table, rows, the position among them of the first to write and its id. Nothing where the database doesn't.
pub trait AheadWriter: Send + Sync + std::fmt::Debug {
    fn write(
        &self,
        table: &TableCatalogEntry,
        rows: &ColumnDataCollection,
        first: usize,
        first_id: u64,
        final_flush: bool,
    ) -> Result<Vec<crate::storage::writer::WrittenGroup>>;
    /// [`Self::write`] in two: the encoding, which threads do at once (`run`), and the placing, in order after; `None`
    /// where nothing is written ahead.
    fn encode(
        &self,
        table: &TableCatalogEntry,
        rows: ColumnDataCollection,
    ) -> Result<Option<crate::storage::writer::EncodingJob>>;
    /// The tasks of `job` that nobody took, on this thread, or on `threads` threads until all of it is done.
    fn run(&self, table: &TableCatalogEntry, job: &crate::storage::writer::EncodingJob, threads: usize) -> Result<()>;
    fn place(
        &self,
        table: &TableCatalogEntry,
        encoded: crate::storage::writer::EncodedAhead,
        first_id: u64,
    ) -> Result<Vec<crate::storage::writer::WrittenGroup>>;
}

/// How many chunks of the rows of an append tell what a row takes in memory ([`TableCatalogEntry::measure_rows`]).
const MEASURED_CHUNKS: usize = 16;

/// `OptimisticDataWriter` of each thread of an append: the row groups that threads claimed to write ahead, up to
/// where, and the turns that place them in the order of their rows, each after the one before it.
#[derive(Debug, Default)]
struct AheadClaims {
    state: Mutex<ClaimState>,
    /// a turn is over, or there is a job, or the tasks of one are done
    changed: parking_lot::Condvar,
}

/// A claim's turn to place its row groups, which is over when this goes: also where its thread panics, as the threads of
/// the claims after it would wait forever. Its rows then stay in memory.
struct Turn<'a> {
    claims: &'a AheadClaims,
    turn: u64,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut state = self.claims.state.lock();
        while state.placing != self.turn {
            self.claims.changed.wait(&mut state);
        }
        state.placing += 1;
        self.claims.changed.notify_all();
    }
}

#[derive(Debug, Default)]
struct ClaimState {
    /// the rows up to here are claimed
    claimed: usize,
    next_turn: u64,
    /// the turn that places now
    placing: u64,
    /// what the claims have to encode, the first first, whose tasks any thread of the append takes
    jobs: Vec<Arc<crate::storage::writer::EncodingJob>>,
}

/// Where the [`AheadWriter`] of a database is, which its schemas and tables share, and the copies that a transaction has
/// of them, with the tables it makes; empty in memory.
pub type AheadSlot = Arc<RwLock<Option<Arc<dyn AheadWriter>>>>;

/// A row of `pragma_storage_info`.
#[derive(Debug, Clone)]
pub struct SegmentInfo {
    pub row_group: u64,
    pub column: usize,
    pub path: String,
    pub segment: u64,
    pub segment_type: String,
    pub start: u64,
    pub count: u64,
    pub compression: &'static str,
    pub block_id: i64,
    pub block_offset: u64,
    /// `get_segment_info`, for the codecs that have one and if it was asked for.
    pub info: Option<String>,
    /// `visit_block_ids` of a segment in the file: the blocks its state owns (overflow strings, ZSTD pages);
    /// `None` of one in memory
    pub additional_blocks: Option<Vec<i64>>,
}

/// A database as `pintaildb_databases()` and `pragma_database_size()` list it.
#[derive(Debug, Clone)]
pub struct DatabaseListing {
    pub name: String,
    pub path: Option<String>,
    pub read_only: bool,
    pub block_size: u64,
    pub total_blocks: u64,
    pub free_blocks: u64,
    pub wal_size: u64,
    /// `tags['storage_version']`, of a database in a file
    pub storage_version: Option<String>,
    /// `AttachedDatabase::GetAttachOptions`: the options of its ATTACH that went to its storage, by name, as given
    pub options: Vec<(String, String)>,
    /// `Catalog::GetEncryptionCipher`, of an encrypted file
    pub cipher: Option<String>,
    /// `MetadataManager::GetMetadataInfo`: each metadata block, with the mask of its free sub-blocks
    pub metadata_blocks: Vec<(u64, u64)>,
    /// of a database in a file, the blocks its buffer manager caches now and how many it ever cached
    pub cached_blocks: Option<(u64, u64)>,
}

/// `TypeVisitor`: `visit` for a type and all types in it.
pub(crate) fn each_type(ty: &LogicalType, visit: &mut dyn FnMut(&LogicalType)) {
    visit(ty);
    match ty.id() {
        LogicalTypeId::Struct | LogicalTypeId::Tuple | LogicalTypeId::Union => {
            for (_, child) in ty.struct_children() {
                each_type(child, visit);
            }
        }
        _ => {
            if let Some(child) = ty.child_type() {
                each_type(child, visit);
            }
        }
    }
}

/// What knows of all databases of a connection, as a catalog only knows of itself.
pub trait DatabaseList: Send + Sync + std::fmt::Debug {
    fn databases(&self) -> Vec<DatabaseListing>;
    /// Hands over the catalog of the database of that name, if there is one.
    fn with_catalog(&self, name: &str, use_it: &mut dyn FnMut(&Catalog));
}

/// Reads a `TableSource` chunk by chunk, numbered as those of a table in memory: all but the last
/// are full. That isn't how a file has them when groups are small or rows deleted, so groups go
/// through a buffer that holds what the next chunk needs and no more.
#[derive(Debug)]
pub struct TableCursor {
    source: Arc<dyn TableSource>,
    columns: Vec<ScanColumn>,
    /// the types of the whole columns
    types: Vec<LogicalType>,
    next_group: usize,
    /// Whether groups and chunks line up, which lets a scan skip the groups it needn't read.
    aligned: bool,
    buffer: ColumnDataCollection,
    /// The number of the first chunk of `buffer`.
    first_chunk: usize,
    /// The rows of a row group of the table.
    group_rows: usize,
    /// Of aligned groups that the source reads a vector at a time: the group being read, the chunk of it that
    /// comes next, and its reader
    vectors: Option<(usize, usize, Box<dyn GroupVectors>)>,
}

impl TableCursor {
    pub fn new(source: Arc<dyn TableSource>, columns: Vec<usize>, types: Vec<LogicalType>, group_rows: usize) -> Self {
        Self::of_fields(
            source,
            columns.into_iter().map(ScanColumn::from).collect(),
            types,
            group_rows,
        )
    }

    /// A cursor that reads only the fields that `columns` ask for, where the source can
    /// ([`Self::gave_fields`]). `types` are those of the whole columns.
    pub fn of_fields(
        source: Arc<dyn TableSource>,
        columns: Vec<ScanColumn>,
        types: Vec<LogicalType>,
        group_rows: usize,
    ) -> Self {
        let aligned = Self::is_aligned(&*source, group_rows);
        let buffer = ColumnDataCollection::new(types.clone());
        Self {
            group_rows,
            source,
            columns,
            types,
            next_group: 0,
            aligned,
            buffer,
            first_chunk: 0,
            vectors: None,
        }
    }

    /// Whether the groups of a source are the groups of a table in memory.
    pub fn is_aligned(source: &dyn TableSource, group_rows: usize) -> bool {
        let groups = source.group_count();
        (0..groups).all(|g| {
            let rows = source.group_rows(g);
            rows == group_rows || (g + 1 == groups && rows <= group_rows)
        })
    }

    /// Whether the chunk read last has the fields that the columns ask for, not the whole columns.
    pub fn gave_fields(&self) -> bool {
        self.vectors.is_some()
    }

    /// Chunk `index`, of chunks asked for in order.
    pub fn chunk(&mut self, index: usize) -> Result<DataChunk> {
        let chunks_per_group = (self.group_rows / STANDARD_VECTOR_SIZE).max(1);
        let group = index / chunks_per_group;
        if self.aligned && !self.columns.is_empty() {
            let local = index % chunks_per_group;
            if self
                .vectors
                .as_ref()
                .is_none_or(|(at, next, _)| *at != group || *next > local)
            {
                self.vectors = self
                    .source
                    .group_vectors(group, &self.columns)?
                    .map(|reader| (group, 0, reader));
            }
            if let Some((_, next, reader)) = &mut self.vectors {
                // the chunks of the group before this one that a scan skips are read and dropped
                loop {
                    let chunk = reader
                        .next_chunk()?
                        .ok_or_else(|| Error::new(ErrorKind::Internal, "a table scan ran past its rows"))?;
                    *next += 1;
                    if *next > local {
                        return Ok(chunk);
                    }
                }
            }
        }
        if self.aligned && group >= self.next_group {
            self.buffer = ColumnDataCollection::new(self.types.clone());
            self.next_group = group;
            self.first_chunk = group * chunks_per_group;
        }
        loop {
            let local = index - self.first_chunk;
            let chunks = self.buffer.chunk_count();
            let complete =
                local + 1 < chunks || (local < chunks && self.buffer.chunk(local).len() == STANDARD_VECTOR_SIZE);
            if complete || (self.next_group == self.source.group_count() && local < chunks) {
                return Ok(self.buffer.chunk(local).clone());
            }
            if self.next_group == self.source.group_count() {
                return Err(Error::new(ErrorKind::Internal, "a table scan ran past its rows"));
            }
            // what the chunks before this one held isn't needed any more, but a chunk that isn't
            // full goes on in the next group, even if a scan skips that one
            let full = chunks - usize::from(chunks > 0 && self.buffer.chunk(chunks - 1).len() < STANDARD_VECTOR_SIZE);
            let skipped = local.min(full);
            let mut kept = ColumnDataCollection::new(self.types.clone());
            for chunk in self.buffer.chunks().skip(skipped) {
                kept.append_shared(chunk);
            }
            self.first_chunk += skipped;
            let columns: Vec<usize> = self.columns.iter().map(|column| column.column).collect();
            kept.append_shared(&self.source.read_group(self.next_group, &columns)?);
            self.buffer = kept;
            self.next_group += 1;
        }
    }
}

/// What is durable of the rows of a table, for the next commit to log the difference. Records name
/// rows by the ids that they get when the log is replayed, which are the ids that they have here
/// unless the table had to go into the log again, as replaying that leaves no gaps.
#[derive(Debug, Default)]
pub struct TableLog {
    /// The rows that are durable.
    pub logged: Arc<RowIds>,
    /// The same rows, as a replay numbers them.
    pub replayed: Arc<RowIds>,
    /// Those that changed in place since, by id here, and which columns did.
    pub updated: IdSet,
    pub updated_columns: BTreeSet<usize>,
}

/// An ALTER of a table, as the log says it, and the entry it was made of.
#[derive(Debug, Clone)]
pub struct LoggedAlter {
    pub from: std::sync::Weak<TableCatalogEntry>,
    pub info: crate::storage::serialization::generated::AlterInfo,
}

/// A table (`TableCatalogEntry`) and its rows.
pub struct TableCatalogEntry {
    pub schema: String,
    /// the name of the catalog (database) of its schema
    pub catalog: String,
    pub name: String,
    /// The columns that are stored.
    pub columns: Vec<ColumnDefinition>,
    /// The columns that are not, in order of `position`.
    pub generated: Vec<GeneratedColumn>,
    /// Empty while the rows are still in `source`: go through `rows` and `write_storage`.
    storage: RwLock<ColumnDataCollection>,
    /// Where the rows are if they are in a database file and nothing needed all of them so far.
    source: RwLock<Option<Arc<dyn TableSource>>>,
    /// Where they still are too if they were only read from there, for what looks at the file.
    read_from: RwLock<Option<Arc<dyn TableSource>>>,
    /// How the last checkpoint shredded the VARIANT columns of the row groups it wrote, by the row group's first
    /// row id, its rows and the column: the type of the typed part, or `None` when not shredded.
    pub variant_shredding: Mutex<HashMap<(u64, usize, usize), Option<LogicalType>>>,
    /// What the file has of the table as of its last checkpoint, whatever happened to the rows since: a
    /// checkpoint keeps the row groups of it whose rows are still the same (`REUSE_EXISTING_ROW_GROUP_METADATA`).
    checkpointed: RwLock<Option<Arc<dyn TableSource>>>,
    /// Of each column, which of `checkpointed` it is the same as, if any: an ALTER keeps the columns it doesn't
    /// change (`RowGroup::AddColumn`, `RemoveColumn`, `AlterType`). `None` while they are those of the file.
    checkpointed_columns: RwLock<Option<Vec<Option<usize>>>>,
    /// Beyond the NOT NULLs, which are in `columns`.
    pub constraints: Vec<TableConstraint>,
    /// What the write-ahead log knows of the rows.
    pub log: Mutex<TableLog>,
    /// The tables with a foreign key to this one.
    pub referenced_by: Mutex<Vec<Weak<TableCatalogEntry>>>,
    /// The rows of each of its row groups (`ROW_GROUP_SIZE` of its database).
    pub row_group_rows: std::sync::atomic::AtomicUsize,
    /// The keys of each `TableConstraint::Unique`, in order, when somebody needed them since
    /// the rows last moved. Whoever rewrites `storage` must reset this.
    pub unique_keys: Mutex<Option<Vec<UniqueKeys>>>,
    pub indexes: RwLock<Vec<Arc<IndexCatalogEntry>>>,
    /// Of `columns`, when somebody needed them since the rows last changed.
    pub statistics: Mutex<TableStatistics>,
    /// The tree of each key that a scan used, as `index_trees` left it.
    pub index_trees: Mutex<HashMap<String, IndexTree>>,
    /// How often rows changed places in a way that a tree can't follow.
    rewrites: std::sync::atomic::AtomicU64,
    /// What this is a copy of, for a transaction.
    origin: Option<TableOrigin>,
    /// Of an entry that an ALTER of a transaction made: where it has its rows from.
    pub(crate) rows_from: Option<fork::RowsFrom>,
    /// The committed rows that a transaction deleted before it added a DEFERRED key, whose keys its
    /// commit still sees: C++ has them in no delete index of that key (a FIXME of its tests)
    pub deleted_before_key: Mutex<Option<ColumnDataCollection>>,
    /// The first of `constraints` that this transaction added while the table had rows of its own: C++ builds the
    /// index of a key from the committed rows, so those keys are checked against the transaction's rows at its
    /// commit (`LocalStorage::Commit`), as a DEFERRED key is.
    pub local_keys_from: Mutex<Option<usize>>,
    /// Which table this is: an ALTER, and the copy of a transaction, keep it (C++'s `DataTable` it shares, or that an
    /// ALTER made from it). A transaction that wrote to a table finds it `ALTERED` at its commit where the entry of that
    /// name is of its lineage, and else `DROPPED`.
    pub lineage: u64,
    /// The user types of this catalog its columns name, by column and type name (the `LogicalDependencyList` of its
    /// `CreateInfo` names the types): a type that is an alias of VARCHAR leaves no trace in the column's type. A type
    /// read from a file that no column shows is the table's, column "".
    pub type_dependencies: Mutex<Vec<(String, UsedType)>>,
    /// Which row is which. Rows added at the end are in here once somebody asks.
    row_ids: Mutex<Arc<RowIds>>,
    versions: Arc<Mutex<RowVersions>>,
    /// What `COMMENT ON TABLE` said.
    pub comment: Mutex<Option<String>>,
    /// The ALTERs that made this entry of one the log knows, oldest first, which the log says as such
    /// (`WriteAlter`): empty when it has to make the table again.
    pub alters: Mutex<Vec<LoggedAlter>>,
    /// that of its database, set where the schema it is in has one
    ahead: RwLock<Option<AheadSlot>>,
    /// the blocks an append is filling, open until its commit (`PartialBlockManager` of `APPEND_TO_TABLE`)
    /// and shared with the entries that ALTERs make of this one until then
    pub append_blocks: Arc<Mutex<crate::storage::writer::AppendBlocks>>,
    /// the row groups that threads of an append write ahead at once
    ahead_claims: AheadClaims,
    /// what a row of the append under way takes in memory, or 0 until that is known ([`Self::measure_rows`])
    measured_row_bytes: std::sync::atomic::AtomicUsize,
    /// made by CREATE TABLE AS, whose columns depend on no type (`BindCreateTableInfo` registers
    /// the types of the columns only when there is no query)
    pub from_query: std::sync::atomic::AtomicBool,
    /// `HasUnloadedDeletes`: the file had deleted rows when the database was opened, which nothing of this
    /// process has loaded since (by deleting rows or checkpointing)
    pub unloaded_deletes: std::sync::atomic::AtomicBool,
}

/// The statistics of a table's columns, if they are up to date. Working them out takes a scan, and
/// `version` tells whether the rows changed in the meantime, as then they must not end up here.
#[derive(Debug, Default)]
pub struct TableStatistics {
    pub version: u64,
    /// How many of `version` were a checkpoint, which put the rows elsewhere but changed none.
    pub moved: u64,
    /// How many were undone again, with the statement that made them: the rows are as they were before.
    pub undone: u64,
    pub columns: Option<Arc<Vec<ColumnStatistics>>>,
    /// The rows and each column's distinct values, for the join order.
    pub distinct: Option<Arc<TableDistinctCounts>>,
    /// Per column that a filter asked about, a zone per row group, as far as rows stayed the same.
    pub zones: std::collections::HashMap<usize, Arc<Vec<ColumnZone>>>,
    /// Per column that VACUUM or ANALYZE counted, its `DistinctStatistics` of all rows, and how many rows there
    /// were. Rows appended since are added to it, as C++ samples them into the table's statistics.
    pub analyzed: std::collections::HashMap<usize, (crate::optimizer::distinct_statistics::DistinctState, usize)>,
    /// Per column that the optimizer asked about, whether no two rows have the same value in it, and the
    /// [`Self::state`] of the rows that is about.
    pub(crate) unique: std::collections::HashMap<usize, ((u64, u64), bool)>,
    /// Per column, or field of a STRUCT column by its path, a zone per vector (`ColumnSegment` statistics), as
    /// far as rows stayed the same.
    pub vector_zones: std::collections::HashMap<(usize, String), Arc<Vec<ColumnZone>>>,
    /// How many rows at the start `columns` covers. As in C++ rows that go leave it as it is, and
    /// it only says what values can be.
    pub covered: usize,
    /// Rows that changed in place since, which it doesn't cover, in no particular order.
    pub updated: Vec<usize>,
    /// The columns whose values changed in them.
    pub updated_columns: std::collections::BTreeSet<usize>,
    /// The LIST, ARRAY, MAP and STRUCT columns of which `columns` says nothing yet: they are read when a query asks
    /// about them.
    pub nested_left: Vec<usize>,
    /// Held by the query that reads a column of `nested_left`, for others that want to know the same to wait.
    pub nested_work: Arc<parking_lot::Mutex<()>>,
    /// Rows were written, and nobody said which yet. If nobody does that was all of them.
    pub unreported: bool,
    /// How often [`Self::forget`] was called: rows can go back to what they were without a new `version`.
    forgotten: u64,
}

impl TableStatistics {
    /// How often the rows became others.
    pub(crate) fn changes(&self) -> u64 {
        self.version - self.moved - self.undone
    }

    /// What was read of the rows belongs here only if this is still what it was before.
    pub(crate) fn state(&self) -> (u64, u64) {
        (self.version, self.forgotten)
    }

    /// Nothing that was known holds any more.
    pub fn forget(&mut self) {
        self.columns = None;
        self.covered = 0;
        self.updated.clear();
        self.updated_columns.clear();
        self.nested_left.clear();
        self.forgotten += 1;
        self.zones.clear();
        self.vector_zones.clear();
        self.unreported = false;
    }

    /// Rows from this one on aren't what zones were made of.
    fn rows_changed_from(&mut self, position: usize, group_rows: usize) {
        self.distinct = None;
        let groups = position / group_rows.max(1);
        for zones in self.zones.values_mut() {
            if zones.len() > groups {
                Arc::make_mut(zones).truncate(groups);
            }
        }
        let vectors = position / pintaildb_common::STANDARD_VECTOR_SIZE;
        for zones in self.vector_zones.values_mut() {
            if zones.len() > vectors {
                Arc::make_mut(zones).truncate(vectors);
            }
        }
    }

    /// `removed`, in order, are gone.
    fn rows_removed(&mut self, removed: &[usize], group_rows: usize) {
        self.unreported = false;
        let Some(first) = removed.first() else { return };
        self.rows_changed_from(*first, group_rows);
        self.covered -= removed.partition_point(|position| *position < self.covered);
        self.updated
            .retain_mut(|position| match removed.binary_search(position) {
                Ok(_) => false,
                Err(before) => {
                    *position -= before;
                    true
                }
            });
    }
}

/// What a row group holds of a column (the zone map of `SegmentStatistics`).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ColumnZone {
    /// the bounds of its values that are not NULL; `None` without any
    pub min: Option<pintaildb_common::value::Value>,
    pub max: Option<pintaildb_common::value::Value>,
    pub has_null: bool,
    /// the bounds could not be worked out
    pub unknown: bool,
    /// of strings, the bounds may not be values: those of a file are cut to 8 or 12 bytes (`TRUNCATED_STATS`)
    pub cut: bool,
    /// of strings, the fewest and most bytes of the values that are not NULL, if known
    pub lengths: Option<(u64, u64)>,
    /// of strings, whether a value has a character beyond ASCII (then its length in characters is
    /// less than in bytes)
    pub has_unicode: bool,
    /// of a LIST or ARRAY, the zone of its elements, and of a MAP of its values (`ListStats` /
    /// `ArrayStats` child statistics)
    pub elements: Option<Box<ColumnZone>>,
}

/// How many rows a table has and how many distinct values each column holds, approximately.
#[derive(Debug)]
pub struct TableDistinctCounts {
    pub rows: u64,
    /// `None` for a column of a type that has no count
    pub columns: Vec<Option<u64>>,
}

/// What is known about the values of a column (`BaseStatistics`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ColumnStatistics {
    /// the bounds of its values that are not NULL, if known
    pub min: Option<pintaildb_common::value::Value>,
    pub max: Option<pintaildb_common::value::Value>,
    pub can_be_null: bool,
    /// whether there can be values that are not NULL
    pub can_be_valid: bool,
    /// of a GEOMETRY, its `GeometryStats`, if known
    pub geometry: Option<pintaildb_common::geometry::GeometryStats>,
    /// of a VARCHAR or BLOB, its `StringStats`, if known
    pub strings: Option<StringStatistics>,
    /// of a LIST, the lengths of its lists (`ListStatsData`), if known
    pub lists: Option<ListLengths>,
    /// `distinct_count`: the approximate number of distinct values of a table's column, if known
    pub distinct: Option<u64>,
    /// of a LIST or ARRAY its element's (`ListStats` / `ArrayStats`), of a STRUCT each field's
    /// (`StructStats`); empty when not known
    pub children: Vec<ColumnStatistics>,
    /// of a VARIANT, how it is shredded (`VariantStats`); `None` when not known (`INCONSISTENT`)
    pub variant: Option<Box<VariantStatistics>>,
}

/// `ListStatsData`: the shortest, longest and total length of the lists that are not NULL, each `None` when not
/// known. Of no lists yet (`ResetLengthData`), the shortest is `u64::MAX`, which merges as none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ListLengths {
    pub min: Option<u64>,
    pub max: Option<u64>,
    pub total: Option<u64>,
}

impl ListLengths {
    /// `ResetLengthData`: of no lists at all.
    pub fn empty() -> Self {
        Self {
            min: Some(u64::MAX),
            max: Some(0),
            total: Some(0),
        }
    }

    /// Of a list of `length` elements.
    pub fn of_length(length: u64) -> Self {
        Self {
            min: Some(length),
            max: Some(length),
            total: Some(length),
        }
    }

    /// `SetLengthBounds`: lists of `min` to `max` elements, with no total.
    pub fn bounds(min: Option<u64>, max: Option<u64>) -> Self {
        Self { min, max, total: None }
    }

    /// `ListStatsData::MinLength`: the shortest length, if known and there are lists.
    pub fn known_min(&self) -> Option<u64> {
        self.min.filter(|&min| min != u64::MAX)
    }

    /// `ListStats::Merge`, of two sets of lists; their totals add unless the sets may overlap
    /// (`EXPAND_BOUNDS`).
    pub fn merge(&self, other: &Self, add_totals: bool) -> Self {
        let both = |a: Option<u64>, b: Option<u64>, f: fn(u64, u64) -> u64| a.zip(b).map(|(a, b)| f(a, b));
        Self {
            min: both(self.min, other.min, u64::min),
            max: both(self.max, other.max, u64::max),
            total: if add_totals {
                self.total.zip(other.total).and_then(|(a, b)| a.checked_add(b))
            } else {
                None
            },
        }
    }
}

/// `VariantStatsShreddingState`, with the type of the typed part of a shredded VARIANT and its statistics.
#[derive(Debug, Clone)]
#[allow(
    clippy::large_enum_variant,
    reason = "always behind the `Box` of `ColumnStatistics::variant`"
)]
#[derive(serde::Serialize, serde::Deserialize)]
pub enum VariantStatistics {
    /// what a checkpoint that shredded nothing leaves
    Uninitialized,
    NotShredded,
    Shredded(LogicalType, ColumnStatistics),
    Inconsistent,
}

impl ColumnStatistics {
    /// `BaseStatistics::CreateUnknown`: nothing is known.
    pub fn unknown() -> Self {
        Self {
            min: None,
            max: None,
            can_be_null: true,
            can_be_valid: true,
            geometry: None,
            strings: None,
            distinct: None,
            children: Vec::new(),
            variant: None,
            lists: None,
        }
    }
}

impl ListLengths {
    /// Of one list of `length` elements.
    pub fn of(length: u64) -> Self {
        Self {
            min: Some(length),
            max: Some(length),
            total: Some(length),
        }
    }

    /// `StatsMergeType::EXPAND_BOUNDS` and `ResetTotalListLength`: lists that may be counted twice have no total.
    pub fn without_total(self) -> Self {
        Self { total: None, ..self }
    }

    /// `ListStats::MinListLength`: the shortest, if there is one.
    pub fn min_length(&self) -> Option<u64> {
        self.min.filter(|min| *min != u64::MAX)
    }
}

/// `StringStatsData`: what is known of the strings of a column besides their bounds.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StringStatistics {
    /// the bounds as `StatsWriter<string_t>` keeps them, cut to 12 bytes (`CURRENT_MAX_STRING_MINMAX_SIZE`), or
    /// exact for a constant; `None` without any (`NO_STATS`)
    pub bounds: Option<(Vec<u8>, Vec<u8>)>,
    pub has_unicode: bool,
    pub min_length: Option<u64>,
    pub max_length: Option<u64>,
    pub total_length: Option<u64>,
}

impl StringStatistics {
    /// `CURRENT_MAX_STRING_MINMAX_SIZE`: what `StatsWriter<string_t>` keeps of a bound.
    pub const PREFIX_SIZE: usize = 12;

    /// `StringStats::FromConstant`: the value itself, with its length, but no total.
    pub fn of_constant(bytes: &[u8], varchar: bool) -> Self {
        Self {
            bounds: Some((bytes.to_vec(), bytes.to_vec())),
            has_unicode: varchar && !bytes.is_ascii(),
            min_length: Some(bytes.len() as u64),
            max_length: Some(bytes.len() as u64),
            total_length: None,
        }
    }

    /// `StringStats::Merge`, of the statistics of two sets of rows.
    pub fn merge(&self, other: &Self, add_totals: bool) -> Self {
        let bounds = match (&self.bounds, &other.bounds) {
            (Some((a_min, a_max)), Some((b_min, b_max))) => Some((a_min.min(b_min).clone(), a_max.max(b_max).clone())),
            _ => None,
        };
        let both = |a: Option<u64>, b: Option<u64>, f: fn(u64, u64) -> u64| a.zip(b).map(|(a, b)| f(a, b));
        Self {
            bounds,
            has_unicode: self.has_unicode || other.has_unicode,
            min_length: both(self.min_length, other.min_length, u64::min),
            max_length: both(self.max_length, other.max_length, u64::max),
            total_length: if add_totals {
                self.total_length
                    .zip(other.total_length)
                    .and_then(|(a, b)| a.checked_add(b))
            } else {
                None
            },
        }
    }
}

/// `DuckIndexEntry`. Scans read a table through one with `constraints::index_tree`, and the UNIQUE
/// ones are checked through `TableCatalogEntry::unique_keys`.
#[derive(Debug, Clone)]
pub struct IndexCatalogEntry {
    pub name: String,
    pub unique: bool,
    /// They read the columns of the table by index.
    pub expressions: Vec<BoundExpr>,
    /// How errors name the expressions.
    pub names: Vec<String>,
    /// The columns the expressions read.
    pub columns: Vec<usize>,
    /// The expressions as they were written, which is what a file holds.
    pub parsed: Vec<Expr>,
    /// `ART`, or what an extension added, which only a file can bring along.
    pub index_type: String,
    pub sql: String,
    /// `COMMENT ON INDEX`, which makes a new entry, for a transaction that rolls back to lose it.
    pub comment: Option<String>,
    /// `ART::storage_version` of an index a file had: `Some(None)` where the file says none
    /// (`StorageVersion::INVALID`, of before v1.5.0). `None` for a new index, which has the version of its file.
    pub storage_version: Option<Option<u64>>,
    /// Of an index of a file whose key could not be bound as the file was opened
    pub unbound: Option<Arc<UnboundKey>>,
}

/// The key of an index of a file, which could not be bound as the file was opened: it names a macro that only the
/// connection that made it had, or that is gone. The rows of its table stay as they are until a connection binds it.
#[derive(Debug, Default)]
pub struct UnboundKey {
    /// Why it can't be bound.
    reason: Mutex<String>,
    bound: OnceLock<Vec<BoundExpr>>,
    /// The tree the file or its log has of the rows of the table, for a checkpoint to write as it is. `None` once the
    /// log changed rows after it.
    pub tree: Mutex<Option<Arc<crate::storage::index_data::SavedTree>>>,
}

impl UnboundKey {
    pub fn new(reason: String) -> Self {
        Self {
            reason: Mutex::new(reason),
            ..Self::default()
        }
    }

    pub fn reason(&self) -> String {
        self.reason.lock().clone()
    }

    pub fn set_reason(&self, reason: String) {
        *self.reason.lock() = reason;
    }
}

impl IndexCatalogEntry {
    /// The expressions of the key, also where they were bound after the file was opened.
    pub fn key_expressions(&self) -> &[BoundExpr] {
        let bound = self.unbound.as_ref().and_then(|unbound| unbound.bound.get());
        bound.map_or(&self.expressions, Vec::as_slice)
    }

    /// The key, if it still can't be evaluated.
    pub fn unbound_key(&self) -> Option<&UnboundKey> {
        self.unbound.as_deref().filter(|unbound| unbound.bound.get().is_none())
    }

    /// Its key can be evaluated from now on, as `expressions`.
    pub fn bind_key(&self, expressions: Vec<BoundExpr>) {
        if let Some(unbound) = &self.unbound {
            let _ = unbound.bound.set(expressions);
            *unbound.tree.lock() = None;
        }
    }
}

/// The tree of a key, for scans.
#[derive(Debug, Clone)]
pub struct IndexTree {
    /// `TableCatalogEntry::rewrite_count` when it was built.
    pub rewrites: u64,
    /// All rows with a lower id are in the tree, or were.
    pub frontier: u64,
    /// How many rows it has, of which `gone` have left the table since.
    pub rows: usize,
    pub gone: usize,
    pub tree: Arc<crate::execution::art::tree::Art>,
}

impl IndexTree {
    /// Rows go by here so that a tree needn't be built again for each DELETE.
    const MOST_GONE: usize = 4;

    /// Rows that it may have went: `false` if the tree has too many that are no more.
    fn rows_gone(&mut self, ids: &RowIds, removed: &[usize]) -> bool {
        self.gone += removed
            .iter()
            .filter(|position| ids.id(**position) < self.frontier)
            .count();
        self.gone * Self::MOST_GONE <= self.rows
    }
}

/// A key that has to be unique: of a PRIMARY KEY, a UNIQUE or a UNIQUE index.
#[derive(Debug, Clone)]
pub struct TableKey {
    pub columns: Vec<usize>,
    /// Of an index; a constraint's key is its columns.
    pub expressions: Option<Vec<BoundExpr>>,
    pub names: Vec<String>,
    pub primary_key: bool,
    /// checked when committing (`ConstraintCheckMode::DEFERRED`)
    pub deferred: bool,
}

pub use crate::execution::art::tree::UniqueKeys;

/// A bound constraint of a table (`BoundConstraint`).
#[derive(Debug, Clone)]
pub enum TableConstraint {
    /// The expression reads the columns of the table by index.
    Check {
        expression: BoundExpr,
        parsed: Box<Expr>,
        text: String,
    },
    Unique {
        columns: Vec<usize>,
        primary_key: bool,
        /// written on the column (`UniqueConstraint::HasIndex`), which is how its SQL shows it
        column_level: bool,
        /// a DEFERRED key holds at commit, not after each statement
        check_mode: pintaildb_parser::ast::ConstraintCheckMode,
    },
    ForeignKey(ForeignKey),
    /// `NotNullConstraint` of the column at this index, at its place among the others: the
    /// column's `not_null` says the same
    NotNull(usize),
}

/// A foreign key, on the table that has it. `columns` match `referenced_columns` one by one,
/// which are the columns of a UNIQUE or PRIMARY KEY of the referenced table in its order.
#[derive(Debug, Clone)]
pub struct ForeignKey {
    pub columns: Vec<usize>,
    /// `None` for a table that references itself.
    pub referenced: Option<ReferencedTable>,
    pub referenced_columns: Vec<usize>,
}

/// The table of a foreign key, by name: ALTER replaces entries. A referenced table can't go away.
#[derive(Debug, Clone)]
pub struct ReferencedTable {
    pub schema: Weak<SchemaCatalogEntry>,
    pub name: String,
}

impl ReferencedTable {
    pub fn table(&self) -> Arc<TableCatalogEntry> {
        let schema = self.schema.upgrade().expect("a table's schema outlives it");
        match schema.get_entry(&self.name) {
            Some(TableOrView::Table(table)) => table,
            _ => unreachable!("a referenced table can't be dropped"),
        }
    }
}

/// Its name and which entry it is, not its rows: the planner compares expressions by this text, and a subquery in one
/// has the tables it reads in it.
impl std::fmt::Debug for TableCatalogEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "TableCatalogEntry({:?}.{:?}.{:?} at {:p})",
            self.catalog, self.schema, self.name, self
        )
    }
}

impl TableCatalogEntry {
    /// `GetQualifiedName(...).ToString()`: the catalog, the schema and the name; a temporary table
    /// is in the schema `main` of the catalog `temp`.
    pub fn qualified_name(&self) -> String {
        if self.schema == TEMP_SCHEMA {
            return format!("{TEMP_SCHEMA}.main.{}", self.name);
        }
        format!("{}.{}.{}", self.catalog, self.schema, self.name)
    }

    pub fn new(
        schema: String,
        name: String,
        columns: Vec<ColumnDefinition>,
        rows: ColumnDataCollection,
        constraints: Vec<TableConstraint>,
    ) -> Self {
        Self {
            schema,
            catalog: DEFAULT_CATALOG.to_string(),
            name,
            columns,
            generated: Vec::new(),
            storage: RwLock::new(rows),
            source: RwLock::default(),
            read_from: RwLock::default(),
            variant_shredding: Mutex::default(),
            checkpointed: RwLock::default(),
            checkpointed_columns: RwLock::default(),
            log: Mutex::default(),
            constraints,
            referenced_by: Mutex::default(),
            unique_keys: Mutex::default(),
            indexes: RwLock::default(),
            statistics: Mutex::default(),
            index_trees: Mutex::default(),
            rewrites: Default::default(),
            origin: None,
            rows_from: None,
            deleted_before_key: Mutex::default(),
            local_keys_from: Mutex::default(),
            lineage: next_lineage(),
            type_dependencies: Mutex::default(),
            row_ids: Mutex::default(),
            versions: Arc::default(),
            row_group_rows: std::sync::atomic::AtomicUsize::new(ROW_GROUP_ROWS),
            from_query: std::sync::atomic::AtomicBool::new(false),
            unloaded_deletes: std::sync::atomic::AtomicBool::new(false),
            comment: Mutex::new(None),
            alters: Mutex::default(),
            ahead: RwLock::default(),
            append_blocks: Arc::default(),
            ahead_claims: AheadClaims::default(),
            measured_row_bytes: Default::default(),
        }
    }

    /// The rows, to change them. A scan that starts after this sees the change, as it waits for
    /// the lock, and one that started before it has an old `version`.
    /// How many rows there are, which takes no reading.
    pub fn row_count(&self) -> usize {
        match &*self.source.read() {
            Some(source) => source.row_count() + self.storage.read().len(),
            None => self.storage.read().len(),
        }
    }

    /// What it has in a file and, after that, in memory. Both are from one moment: a query that needs all rows in memory
    /// moves them there ([`Self::load_rows`]) while others read the table.
    fn parts(
        &self,
    ) -> (
        Option<Arc<dyn TableSource>>,
        parking_lot::RwLockReadGuard<'_, ColumnDataCollection>,
    ) {
        let source = self.source.read();
        let storage = self.storage.read();
        (source.clone(), storage)
    }

    /// [`Self::parts`], with no lock left.
    fn copied_parts(&self) -> (Option<Arc<dyn TableSource>>, ColumnDataCollection) {
        let (source, storage) = self.parts();
        (source, storage.clone())
    }

    /// Where the rows are, if they are still in a file: then `storage` holds those appended after them, if any,
    /// which are the last part of the source this gives.
    pub fn source(&self) -> Option<Arc<dyn TableSource>> {
        let (source, storage) = self.parts();
        Some(self.with_appended(source?, &storage))
    }

    /// The rows: [`Self::source`], or those in memory if none are in a file. Both from one moment: asked for one after
    /// the other, the rows could go from memory to a file in between, and be in neither.
    pub(crate) fn source_or_rows(&self) -> std::result::Result<Arc<dyn TableSource>, ColumnDataCollection> {
        match self.parts() {
            (Some(source), storage) => Ok(self.with_appended(source, &storage)),
            (None, storage) => Err(storage.clone()),
        }
    }

    fn with_appended(&self, source: Arc<dyn TableSource>, storage: &ColumnDataCollection) -> Arc<dyn TableSource> {
        if storage.is_empty() {
            return source;
        }
        let mut parts = crate::storage::appended::AppendedTable::parts_of(&source);
        parts.push(crate::storage::appended::AppendedPart::Memory(Arc::new(
            storage.clone(),
        )));
        let ids = self.row_ids(source.row_count() + storage.len());
        let ids = (*ids).clone();
        let appended = crate::storage::appended::AppendedTable::new(parts, ids, self.types(), self.row_group_size());
        Arc::new(appended)
    }

    /// The `DistinctStatistics` of each column, as C++ keeps them while rows are appended: those of the file and
    /// of the row groups written ahead, merged with those of the rows in memory. `None` if those of a part are not
    /// known (a file that does not have them), and then they come from the rows.
    pub fn distinct_states(&self) -> Option<Vec<Option<crate::optimizer::distinct_statistics::DistinctState>>> {
        use crate::optimizer::distinct_statistics::{DistinctState, rows_distinct};
        let analyzed = self.statistics.lock().analyzed.clone();
        if let Some(source) = self.source() {
            let mut states = source.distinct_states()?;
            // what ANALYZE counted stands while the rows it counted are all there are
            let rows = self.row_count();
            for (column, (state, counted)) in analyzed {
                if counted == rows {
                    states[column] = Some(state);
                }
            }
            return Some(states);
        }
        let storage = self.storage.read();
        Some(
            self.columns
                .iter()
                .enumerate()
                .map(|(column, definition)| match analyzed.get(&column) {
                    // what ANALYZE counted, and a sample of each chunk appended since
                    Some((state, counted)) => {
                        let mut state = state.clone();
                        let mut start = 0;
                        for chunk in storage.chunks() {
                            if start >= *counted {
                                let mut appended = DistinctState::default();
                                if !appended.update(&definition.ty, chunk.column(column), chunk.len()) {
                                    return None;
                                }
                                state.merge(&appended);
                            }
                            start += chunk.len();
                        }
                        Some(state)
                    }
                    None => rows_distinct(&storage, column, &definition.ty),
                })
                .collect(),
        )
    }

    /// `DataTable::SetDistinct`: VACUUM or ANALYZE counted all rows of `column`.
    pub fn set_analyzed(&self, column: usize, state: crate::optimizer::distinct_statistics::DistinctState) {
        let rows = self.row_count();
        let mut statistics = self.statistics.lock();
        statistics.analyzed.insert(column, (state, rows));
        statistics.distinct = None;
    }

    /// How many of its rows are in memory.
    pub fn rows_in_memory(&self) -> usize {
        self.storage.read().len()
    }

    /// Whether its rows go to a database file, whose statistics of them a query takes once they are there.
    pub fn written_to_file(&self) -> bool {
        self.ahead.read().as_ref().is_some_and(|slot| slot.read().is_some())
    }

    /// The rows in memory, and the position in the table of the first of them: those before are in `source`.
    pub fn rows_in_memory_from(&self) -> (parking_lot::RwLockReadGuard<'_, ColumnDataCollection>, usize) {
        let (source, storage) = self.parts();
        (storage, source.map_or(0, |source| source.row_count()))
    }

    /// Roughly what its rows in memory take, for `memory_limit` (C++ counts the blocks of an in-memory table as
    /// IN_MEMORY_TABLE): a value of a fixed width per column, a string by its entry, a validity bit each.
    pub fn bytes_in_memory(&self) -> usize {
        use pintaildb_common::types::PhysicalType;
        let width: usize = self
            .columns
            .iter()
            .map(|column| match column.ty.physical_type() {
                PhysicalType::Varchar => std::mem::size_of::<pintaildb_common::types::StringT>(),
                PhysicalType::List | PhysicalType::Struct | PhysicalType::Array => 64,
                physical => physical.size().max(1),
            })
            .sum();
        let rows = self.rows_in_memory();
        rows * width + rows * self.columns.len() / 8
    }

    /// The rows of the table in its source, without those appended after them in memory.
    pub fn source_rows(&self) -> usize {
        self.source.read().as_ref().map_or(0, |source| source.row_count())
    }

    /// Whether rows can be appended to a table in a file without reading those: nothing that checks the rows
    /// appended against the others (a key or an index) needs them in memory.
    pub(crate) fn appends_after_source(&self) -> bool {
        self.indexes.read().is_empty()
            && !self
                .constraints
                .iter()
                .any(|c| matches!(c, TableConstraint::Unique { .. } | TableConstraint::ForeignKey(_)))
    }

    /// Leaves the rows in a file until something needs them all.
    /// What is in the file, with the rows being the same.
    pub fn stored(&self) -> Option<Arc<dyn TableSource>> {
        self.source().or_else(|| self.read_from.read().clone())
    }

    pub fn set_source(&self, source: Arc<dyn TableSource>) {
        self.set_row_ids(source.row_ids());
        let variants: Vec<usize> = (0..self.columns.len())
            .filter(|&c| self.columns[c].ty.id() == LogicalTypeId::Variant)
            .collect();
        if !variants.is_empty() {
            *self.variant_shredding.lock() = source.all_variant_shredding(&variants);
        }
        *self.checkpointed.write() = Some(source.clone());
        *self.checkpointed_columns.write() = None;
        *self.source.write() = Some(source);
    }

    /// Of each column, the column of [`Self::checkpointed`] it has the values of, if it is one.
    pub fn checkpointed_columns(&self) -> Vec<Option<usize>> {
        match &*self.checkpointed_columns.read() {
            Some(columns) => columns.clone(),
            None => (0..self.columns.len()).map(Some).collect(),
        }
    }

    /// For a table an ALTER made of one with the rows of `source`: which of its columns each of this one's is.
    pub fn set_checkpointed_columns(&self, source: Option<Arc<dyn TableSource>>, columns: Vec<Option<usize>>) {
        let identity = columns.iter().enumerate().all(|(at, column)| *column == Some(at));
        *self.checkpointed.write() = source;
        *self.checkpointed_columns.write() = (!identity).then_some(columns);
    }

    /// Of a table an UPDATE or an ALTER made of one in a file: its rows are still there, but for the columns that
    /// `source` has in memory. What the last checkpoint wrote stays what it was.
    pub fn keep_in_file(&self, source: Arc<dyn TableSource>) {
        self.set_row_ids(source.row_ids());
        *self.write_loaded_storage() = ColumnDataCollection::new(self.types());
        *self.read_from.write() = None;
        *self.source.write() = Some(source);
        self.statistics.lock().forget();
    }

    /// [`Self::checkpointed`]: what the last checkpoint left of the table in its file.
    pub fn checkpointed(&self) -> Option<Arc<dyn TableSource>> {
        self.checkpointed.read().clone()
    }

    /// For a copy of the table: what the file had of it.
    pub fn set_checkpointed(&self, source: Option<Arc<dyn TableSource>>) {
        *self.checkpointed.write() = source;
    }

    /// One column of each chunk in turn, of rows in memory or in a file, which stay there.
    pub fn for_each_chunk(&self, column: usize, body: impl FnMut(usize, &Vector, usize)) -> Result<()> {
        self.for_each_chunk_of(column, |_| true, body)
    }

    /// [`Self::for_each_chunk`] of the chunks that are `wanted`, by number: of a file, row groups without one aren't
    /// read where they are those of the table.
    pub fn for_each_chunk_of(
        &self,
        column: usize,
        wanted: impl Fn(usize) -> bool,
        mut body: impl FnMut(usize, &Vector, usize),
    ) -> Result<()> {
        if let Some(source) = self.source() {
            let ty = self.columns[column].ty.clone();
            let chunks = self.row_count().div_ceil(STANDARD_VECTOR_SIZE);
            let mut cursor = TableCursor::new(source, vec![column], vec![ty], self.row_group_size());
            for index in (0..chunks).filter(|&index| wanted(index)) {
                let chunk = cursor.chunk(index)?;
                body(index, chunk.column(0), chunk.len());
            }
            return Ok(());
        }
        for (index, chunk) in self.storage.read().chunks().enumerate() {
            if wanted(index) {
                body(index, chunk.column(column), chunk.len());
            }
        }
        Ok(())
    }

    /// A checkpoint put the rows in a file: what is in memory of them goes.
    pub fn leave_in_file(&self, source: Arc<dyn TableSource>) {
        self.unloaded_deletes.store(false, std::sync::atomic::Ordering::Relaxed);
        let types = self.types();
        let ids = source.row_ids();
        let old = self.row_ids(self.row_count());
        if ids.next() != old.next() || !ids.ranges().eq(old.ranges()) {
            self.rows_rewritten();
        }
        self.set_row_ids(ids);
        *self.write_loaded_storage() = ColumnDataCollection::new(types);
        *self.checkpointed.write() = Some(source.clone());
        *self.checkpointed_columns.write() = None;
        *self.source.write() = Some(source);
        let mut statistics = self.statistics.lock();
        statistics.moved += 1;
        statistics.forget();
    }

    /// Has all rows in memory and nothing in the file: a checkpoint freed the blocks it knows of.
    pub(crate) fn leave_file(&self) -> Result<()> {
        self.load_rows()?;
        *self.read_from.write() = None;
        *self.checkpointed.write() = None;
        *self.checkpointed_columns.write() = None;
        let mut ids = self.row_ids.lock();
        *ids = Arc::new((**ids).clone().with_stored_groups(Vec::new()));
        Ok(())
    }

    /// Reads rows that are still in a file into memory.
    fn load_rows(&self) -> Result<()> {
        if self.source.read().is_none() {
            return Ok(());
        }
        let mut source = self.source.write();
        if let Some(rows) = source.as_ref() {
            let mut loaded = rows.read_all()?;
            let mut storage = self.storage.write();
            // the rows appended after those in the file
            loaded.append_collection(&storage);
            *storage = loaded;
            *self.read_from.write() = source.take();
        }
        Ok(())
    }

    /// All rows, in memory. Scans don't need this: they read `source` as they go.
    pub fn rows(&self) -> Result<parking_lot::RwLockReadGuard<'_, ColumnDataCollection>> {
        self.load_rows()?;
        Ok(self.storage.read())
    }

    /// The ids of the rows, of which there are `count`.
    pub fn row_ids(&self, count: usize) -> Arc<RowIds> {
        let mut ids = self.row_ids.lock();
        if ids.len() < count {
            Arc::make_mut(&mut ids).fill(count);
        }
        ids.clone()
    }

    /// The row groups its rows are in that a checkpoint keeps as such, without giving rows ids.
    pub fn stored_groups(&self) -> Vec<(u64, usize)> {
        self.row_ids.lock().stored_groups().to_vec()
    }

    /// `ids` can be those of a file, for a table of a transaction too: what it adds after them stays its own.
    pub fn set_row_ids(&self, ids: RowIds) {
        let ids = if self.origin.is_some() {
            ids.for_transaction()
        } else {
            ids
        };
        *self.row_ids.lock() = Arc::new(ids);
    }

    /// How often the rows became others, for [`Self::changes_undone`].
    pub fn row_changes(&self) -> u64 {
        self.statistics.lock().changes()
    }

    /// The rows are again as they were when there had been `changes`: others have nothing to notice, however often the
    /// statement that was undone wrote them, and also with a checkpoint in between. Only for who kept everybody else
    /// from writing since then, as this would hide their changes too.
    pub fn changes_undone(&self, changes: u64) {
        let mut statistics = self.statistics.lock();
        statistics.undone += statistics.changes() - changes;
    }

    /// Rows are somewhere else now, in a way that `rows_moved` doesn't say.
    pub fn rows_rewritten(&self) {
        self.rewrites.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// Changes each time that rows go or move.
    pub fn rewrite_count(&self) -> u64 {
        self.rewrites.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Whether the constraint at `position` is a key whose values can repeat until the transaction commits: one added
    /// over rows of the transaction itself.
    pub fn is_unchecked_key(&self, position: usize) -> bool {
        self.local_keys_from.lock().is_some_and(|from| position >= from)
    }

    /// Whether a default or a CHECK of the table calls `sequence`.
    pub fn uses_sequence(&self, sequence: &SequenceCatalogEntry) -> bool {
        let mut uses = false;
        let mut look = |expression: &BoundExpr| {
            expression.clone().walk_mut(&mut |e| {
                if let BoundExprKind::Sequence { sequence: called, .. } = &e.kind {
                    uses |= called.is_same(sequence);
                }
            });
        };
        self.columns
            .iter()
            .filter_map(|c| c.default_value.as_ref())
            .for_each(&mut look);
        for constraint in &self.constraints {
            if let TableConstraint::Check { expression, .. } = constraint {
                look(expression);
            }
        }
        uses
    }

    /// Whether a PRIMARY KEY or UNIQUE of the table is DEFERRED, which a commit checks.
    pub fn has_deferred_keys(&self) -> bool {
        if self
            .local_keys_from
            .lock()
            .is_some_and(|from| from < self.constraints.len())
        {
            return true;
        }
        self.constraints.iter().any(|constraint| {
            matches!(
                constraint,
                TableConstraint::Unique {
                    check_mode: pintaildb_parser::ast::ConstraintCheckMode::Deferred,
                    ..
                }
            )
        })
    }

    /// All that can have a tree, in the order that a scan tries them: the keys of constraints and
    /// then the indexes, as `TableIndexList` has them.
    pub fn scan_keys(&self) -> Vec<TableKey> {
        let mut keys: Vec<TableKey> = self
            .constraints
            .iter()
            .filter_map(|constraint| {
                let columns = match constraint {
                    TableConstraint::Unique { columns, .. } => columns,
                    TableConstraint::ForeignKey(foreign) => &foreign.columns,
                    TableConstraint::Check { .. } | TableConstraint::NotNull(_) => return None,
                };
                Some(TableKey {
                    columns: columns.clone(),
                    expressions: None,
                    names: columns.iter().map(|c| self.columns[*c].name.clone()).collect(),
                    primary_key: false,
                    deferred: false,
                })
            })
            .collect();
        keys.extend(self.indexes.read().iter().map(|index| TableKey {
            columns: index.columns.clone(),
            expressions: Some(index.key_expressions().to_vec()),
            names: index.names.clone(),
            primary_key: false,
            deferred: false,
        }));
        keys
    }

    /// Replaces rows that were in a file, which the caller has read.
    pub fn set_rows(&self, rows: ColumnDataCollection) {
        self.rows_rewritten();
        *self.source.write() = None;
        *self.storage.write() = rows;
        self.statistics.lock().forget();
    }

    /// Whoever writes to `storage` comes through here, so that nothing goes on using statistics of
    /// other rows.
    pub fn write_storage(&self) -> Result<parking_lot::RwLockWriteGuard<'_, ColumnDataCollection>> {
        self.load_rows()?;
        Ok(self.write_loaded_storage())
    }

    /// `write_storage` for what only adds rows at the end. Rows in a file stay there and the new ones come after
    /// them in memory, unless something checks those against all the others.
    pub fn append_storage(&self) -> Result<parking_lot::RwLockWriteGuard<'_, ColumnDataCollection>> {
        if !self.appends_after_source() {
            self.load_rows()?;
        }
        let first_new = self.row_count();
        let storage = self.write_loaded_storage();
        self.rows_appended(first_new);
        Ok(storage)
    }

    /// The rows of the table are now `source`, which a commit made of them, writing those it appended to blocks.
    pub fn set_appended(&self, source: Arc<dyn TableSource>) {
        let ids = source.row_ids();
        // both at once, in the order of `load_rows`: in between, the rows would be nowhere
        let mut current = self.source.write();
        let mut storage = self.storage.write();
        *storage = ColumnDataCollection::new(self.types());
        *current = Some(source);
        self.set_row_ids(ids);
        self.measured_row_bytes.store(0, std::sync::atomic::Ordering::Relaxed);
    }

    /// Its rows go to the blocks of the database of `schema`, as those of the other tables there.
    pub(crate) fn set_ahead(&self, schema: &SchemaCatalogEntry) {
        *self.ahead.write() = Some(schema.ahead.clone());
    }

    /// [`Self::write_full_row_groups`] of `count` row groups, with the writer of the table's database.
    pub fn write_ahead_when_full(&self, count: usize) -> Result<()> {
        let slot = self.ahead.read().clone();
        let Some(writer) = slot.and_then(|slot| slot.read().clone()) else {
            return Ok(());
        };
        self.write_full_row_groups(count, &|table, rows, first, id| {
            writer.write(table, rows, first, id, false)
        })
    }

    /// `OptimisticDataWriter::WriteNewRowGroup` during an append: once the rows appended to the table in memory have
    /// `count` row groups full and more rows after them, those row groups go to blocks and out of memory.
    /// `write` writes them, given the rows, the position of the first and its id.
    #[allow(clippy::type_complexity, reason = "the callback that writes the row groups")]
    pub fn write_full_row_groups(
        &self,
        count: usize,
        write: &dyn Fn(
            &TableCatalogEntry,
            &ColumnDataCollection,
            usize,
            u64,
        ) -> Result<Vec<crate::storage::writer::WrittenGroup>>,
    ) -> Result<()> {
        use crate::storage::appended::{AppendedPart, AppendedTable, collection_between};
        if !self.appends_after_source() {
            return Ok(());
        }
        let group_rows = self.row_group_size();
        let total = self.row_count();
        let in_source = self.source_rows();
        // rows the log has stay in memory, in front of the row groups, as after a commit of a large append
        let first = in_source.max(self.first_not_logged(total));
        if total <= first + count * group_rows {
            return Ok(());
        }
        let ids = self.row_ids(total);
        let first_id = ids.id(first);
        if ids.id(first + count * group_rows - 1) - first_id != (count * group_rows - 1) as u64 {
            return Ok(());
        }
        // the source before the rows in memory, as everything that takes both does
        let mut current = self.source.write();
        let mut storage = self.storage.write();
        // another thread of the append wrote them meanwhile
        if current.as_ref().map_or(0, |source| source.row_count()) != in_source || in_source + storage.len() < total {
            return Ok(());
        }
        let offset = first - in_source;
        let flushed = collection_between(&storage, offset, offset + count * group_rows);
        let groups = write(self, &flushed, 0, first_id)?;
        if groups.is_empty() {
            return Ok(());
        }
        let mut parts = match current.clone() {
            Some(source) => AppendedTable::parts_of(&source),
            None => Vec::new(),
        };
        if offset > 0 {
            parts.push(AppendedPart::Memory(Arc::new(collection_between(&storage, 0, offset))));
        }
        parts.extend(groups.into_iter().map(|group| AppendedPart::Written(Arc::new(group))));
        let rest = collection_between(&storage, offset + count * group_rows, storage.len());
        let mut kept_ids = (*ids).clone();
        kept_ids.truncate(first + count * group_rows);
        let source = AppendedTable::new(parts, kept_ids, self.types(), group_rows);
        *storage = rest;
        *current = Some(Arc::new(source));
        Ok(())
    }

    /// Where the rows start, of `total`, that the log doesn't have: by their ids, as some that it has may be gone. In a
    /// transaction, where those start that only it has.
    fn first_not_logged(&self, total: usize) -> usize {
        if self.origin.is_some() {
            return self.row_ids(total).first_from(MAX_ROW_ID);
        }
        let next = self.log.lock().logged.next();
        self.row_ids(total).first_from(next)
    }

    /// Before a transaction commits: what is left in memory of the rows it added goes to blocks too, if these are at
    /// least a row group (`LocalStorage::Flush`), as do the blocks still open, and row groups of them that it changed
    /// after they were written. Nobody else has anything of it yet, so that an error here is one of the commit, with
    /// nothing done.
    pub(crate) fn write_rest_ahead(&self) -> Result<()> {
        let slot = self.ahead.read().clone();
        let Some(writer) = slot.and_then(|slot| slot.read().clone()) else {
            return Ok(());
        };
        // (of a table it made, there are no other rows for an index to check its rows against)
        let made = self.is_made_in_transaction();
        if !made && (self.origin.is_none() || !self.appends_after_source()) {
            return Ok(());
        }
        let total = self.row_count();
        let local = self.first_not_logged(total);
        let ids = self.row_ids(total);
        let mut current = self.source.write();
        let mut storage = self.storage.write();
        let in_blocks = current
            .as_ref()
            .is_some_and(crate::storage::appended::has_uncommitted_groups);
        if !in_blocks && total - local < self.row_group_size() {
            return Ok(());
        }
        // (their ids are given at the commit)
        let mut write = |rows: &ColumnDataCollection| writer.write(self, rows, 0, MAX_ROW_ID, false);
        let group_rows = self.row_group_size();
        let source = crate::storage::appended::rewrite_changed_groups(
            current.as_ref(),
            &storage,
            &ids,
            local,
            group_rows,
            &mut write,
        )?;
        writer.write(self, &ColumnDataCollection::new(self.types()), 0, MAX_ROW_ID, true)?;
        *storage = ColumnDataCollection::new(self.types());
        *current = Some(Arc::new(source));
        Ok(())
    }

    /// Whether a transaction that is still open made it: all of its rows are that transaction's.
    pub(crate) fn is_made_in_transaction(&self) -> bool {
        self.origin.is_none() && self.rows_from.is_none() && self.row_ids(self.row_count()).next() >= MAX_ROW_ID
    }

    /// Before the commit of the transaction that made or altered it: its rows can take the ids that they get then.
    pub(crate) fn ready_to_commit(&self) -> Result<()> {
        if !self.is_made_in_transaction() {
            // the ids of its rows change one by one
            return self.uncommitted_in_memory();
        }
        let mut current = self.source.write();
        if let Some(source) = current.as_ref() {
            let source = crate::storage::appended::ready_to_commit(source)?;
            *current = Some(source);
        }
        Ok(())
    }

    /// Row groups that a transaction wrote to blocks come after the rows of the table, at its commit.
    pub(crate) fn append_written(&self, groups: &[Arc<crate::storage::writer::WrittenGroup>]) {
        use crate::storage::appended::{AppendedPart, AppendedTable};
        let first_new = self.row_count();
        let mut ids = (*self.row_ids(first_new)).clone();
        drop(self.write_loaded_storage());
        {
            let mut current = self.source.write();
            let mut storage = self.storage.write();
            let mut parts = current.as_ref().map(AppendedTable::parts_of).unwrap_or_default();
            if !storage.is_empty() {
                let rows = std::mem::replace(&mut *storage, ColumnDataCollection::new(self.types()));
                parts.push(AppendedPart::Memory(Arc::new(rows)));
            }
            for group in groups {
                parts.push(AppendedPart::Written(Arc::new(group.numbered_from(ids.next()))));
                ids.fill(ids.len() + group.rows);
            }
            let source = AppendedTable::new(parts, ids, self.types(), self.row_group_size());
            self.set_row_ids(source.row_ids());
            *current = Some(Arc::new(source));
        }
        self.rows_appended(first_new);
    }

    /// The rows that only its transaction has are in memory, also those of row groups it wrote to blocks.
    pub(crate) fn uncommitted_in_memory(&self) -> Result<()> {
        let mut current = self.source.write();
        if let Some(source) = current.as_ref()
            && crate::storage::appended::has_uncommitted_groups(source)
        {
            let source = crate::storage::appended::uncommitted_in_memory(source)?;
            *current = Some(source);
        }
        Ok(())
    }

    /// [`Self::write_full_row_groups`] of `count` row groups, for threads that append at once: the rows are claimed,
    /// encoded with no lock held, and placed in the order of their rows, so that the blocks are those one thread
    /// writes. Whether there were rows to claim. Where the claims not placed yet hold `budget` bytes of rows, roughly,
    /// it waits for one of them first. The thread encodes with those that come to help ([`Self::wait_for_room`]), or, for
    /// a thread that is alone, on `threads` threads.
    pub fn write_claimed_row_groups(&self, count: usize, budget: usize, threads: usize) -> Result<bool> {
        use crate::storage::appended::{AppendedPart, AppendedTable, collection_between};
        let slot = self.ahead.read().clone();
        let Some(writer) = slot.and_then(|slot| slot.read().clone()) else {
            return Ok(false);
        };
        if !self.appends_after_source() {
            return Ok(false);
        }
        let flushed = count * self.row_group_size();
        let allowed = (budget / (flushed * self.row_bytes()).max(1)).max(1) as u64;
        let (turn, first, rows) = {
            let mut claims = self.ahead_claims.state.lock();
            let (total, first) = loop {
                let total = self.row_count();
                let logged = self.first_not_logged(total);
                // a statement that failed may have left its claims past the rows that stayed
                if claims.claimed > total {
                    claims.claimed = 0;
                }
                let first = self.source_rows().max(logged).max(claims.claimed);
                if total <= first + flushed {
                    return Ok(false);
                }
                if claims.next_turn - claims.placing < allowed {
                    break (total, first);
                }
                self.encode_or_wait(&*writer, &mut claims)?;
            };
            let ids = self.row_ids(total);
            if ids.id(first + flushed - 1) - ids.id(first) != (flushed - 1) as u64 {
                return Ok(false);
            }
            let current = self.source.read();
            let storage = self.storage.read();
            let in_source = current.as_ref().map_or(0, |source| source.row_count());
            if first < in_source || in_source + storage.len() < first + flushed {
                return Ok(false);
            }
            let rows = collection_between(&storage, first - in_source, first - in_source + flushed);
            claims.claimed = first + flushed;
            claims.next_turn += 1;
            (claims.next_turn - 1, first, rows)
        };
        let placing = Turn {
            claims: &self.ahead_claims,
            turn,
        };
        let encoded = self.encode_claim(&*writer, rows, threads);
        // the turns of the claims before this one first, and the next after this one even where it fails
        {
            let mut claims = self.ahead_claims.state.lock();
            while claims.placing != turn {
                // an error of what another claim encodes is that claim's
                if self.encode_or_wait(&*writer, &mut claims).is_err() {
                    self.ahead_claims.changed.wait(&mut claims);
                }
            }
        }
        let placed = (|| -> Result<()> {
            let Some(encoded) = encoded? else {
                return Ok(());
            };
            let ids = self.row_ids(self.row_count());
            let first_id = ids.id(first);
            let mut current = self.source.write();
            let mut storage = self.storage.write();
            let in_source = current.as_ref().map_or(0, |source| source.row_count());
            // rows before these, that a claim left in memory, stay there
            if first < in_source || in_source + storage.len() < first + flushed {
                return Ok(());
            }
            let offset = first - in_source;
            let groups = writer.place(self, encoded, first_id)?;
            if groups.is_empty() {
                return Ok(());
            }
            let mut parts = match current.clone() {
                Some(source) => AppendedTable::parts_of(&source),
                None => Vec::new(),
            };
            if offset > 0 {
                parts.push(AppendedPart::Memory(Arc::new(collection_between(&storage, 0, offset))));
            }
            parts.extend(groups.into_iter().map(|group| AppendedPart::Written(Arc::new(group))));
            let rest = collection_between(&storage, offset + flushed, storage.len());
            let mut kept_ids = (*ids).clone();
            kept_ids.truncate(first + flushed);
            let source = AppendedTable::new(parts, kept_ids, self.types(), self.row_group_size());
            *storage = rest;
            *current = Some(Arc::new(source));
            Ok(())
        })();
        drop(placing);
        placed.map(|()| true)
    }

    /// The rows of a claim encoded, by this thread and those that help; `None` where nothing is written.
    fn encode_claim(
        &self,
        writer: &dyn AheadWriter,
        rows: ColumnDataCollection,
        threads: usize,
    ) -> Result<Option<crate::storage::writer::EncodedAhead>> {
        let Some(job) = writer.encode(self, rows)? else {
            return Ok(None);
        };
        let job = Arc::new(job);
        self.ahead_claims.state.lock().jobs.push(job.clone());
        self.ahead_claims.changed.notify_all();
        let run = writer.run(self, &job, threads);
        let mut claims = self.ahead_claims.state.lock();
        // the tasks others took
        while run.is_ok() && !job.is_done() {
            self.ahead_claims.changed.wait(&mut claims);
        }
        claims.jobs.retain(|other| !Arc::ptr_eq(other, &job));
        drop(claims);
        run?;
        job.finish().map(Some)
    }

    /// Tasks of the first claim that has any, encoded with `claims` unlocked, or if there are none, waits for a change.
    fn encode_or_wait(
        &self,
        writer: &dyn AheadWriter,
        claims: &mut parking_lot::MutexGuard<'_, ClaimState>,
    ) -> Result<()> {
        let Some(job) = claims.jobs.iter().find(|job| job.has_tasks()).cloned() else {
            self.ahead_claims.changed.wait(claims);
            return Ok(());
        };
        /// The claim of the job waits for its last task, also where that panics.
        struct Changed<'a>(&'a AheadClaims);
        impl Drop for Changed<'_> {
            fn drop(&mut self) {
                let _claims = self.0.state.lock();
                self.0.changed.notify_all();
            }
        }
        parking_lot::MutexGuard::unlocked(claims, || {
            let _changed = Changed(&self.ahead_claims);
            writer.run(self, &job, 1)
        })
    }

    /// Encodes what threads have claimed, as long as there are tasks, and then waits while its rows in memory take more
    /// than `most` bytes and claimed row groups will still leave it.
    pub fn wait_for_room(&self, most: usize) -> Result<()> {
        let slot = self.ahead.read().clone();
        let Some(writer) = slot.and_then(|slot| slot.read().clone()) else {
            return Ok(());
        };
        let mut claims = self.ahead_claims.state.lock();
        while claims.placing < claims.next_turn
            && (claims.jobs.iter().any(|job| job.has_tasks()) || self.row_bytes_in_memory() > most)
        {
            self.encode_or_wait(&*writer, &mut claims)?;
        }
        Ok(())
    }

    /// The end of an append whose threads claimed row groups: all are placed, and the next starts over.
    pub fn end_claims(&self) {
        let _ = self.wait_for_room(0);
        self.ahead_claims.state.lock().claimed = 0;
        self.measured_row_bytes.store(0, std::sync::atomic::Ordering::Relaxed);
    }

    /// Roughly what a row takes in memory: without the texts and lists that are stored apart, until
    /// [`Self::measure_rows`] has seen rows.
    pub fn row_bytes(&self) -> usize {
        match self.measured_row_bytes.load(std::sync::atomic::Ordering::Relaxed) {
            0 => self.row_bytes_by_type(),
            measured => measured,
        }
    }

    /// Has [`Self::row_bytes`] count texts and lists as the first rows in memory have them, of which `measure` tells
    /// what a row of a chunk takes. Once there are [`MEASURED_CHUNKS`] chunks, by the middle one of them, so that a few
    /// rows with very long texts don't stand for all; then not again before the end of the append
    /// ([`Self::end_claims`]), so that all threads that add rows go by the same number.
    pub fn measure_rows(&self, measure: &dyn Fn(&DataChunk) -> usize) {
        use std::sync::atomic::Ordering;
        if self.measured_row_bytes.load(Ordering::Relaxed) > 0 {
            return;
        }
        let storage = self.storage.read();
        if storage.len() < MEASURED_CHUNKS * STANDARD_VECTOR_SIZE {
            return;
        }
        let mut each: Vec<usize> = (0..MEASURED_CHUNKS)
            .map(|chunk| measure(storage.chunk(chunk)))
            .collect();
        each.sort_unstable();
        let measured = each[MEASURED_CHUNKS / 2].max(self.row_bytes_by_type());
        self.measured_row_bytes.store(measured, Ordering::Relaxed);
    }

    fn row_bytes_by_type(&self) -> usize {
        self.columns
            .iter()
            .map(|column| column.ty.physical_type().size().max(8))
            .sum()
    }

    /// Roughly what the rows in memory take, as `row_bytes`.
    pub fn row_bytes_in_memory(&self) -> usize {
        self.rows_in_memory().saturating_mul(self.row_bytes())
    }

    /// All rows are durable as they are, in a file or in a log that was replayed.
    pub fn reset_log(&self) {
        let ids = self.row_ids(self.row_count());
        *self.log.lock() = TableLog {
            logged: ids.clone(),
            replayed: ids,
            ..TableLog::default()
        };
    }

    /// Whether an UPDATE of `columns` is a DELETE and an INSERT, which gives the rows new ids and
    /// moves them to the end (`LogicalUpdate::BindExtraColumns`).
    pub fn update_moves_rows(&self, columns: &[usize]) -> bool {
        fn regular(ty: &LogicalType) -> bool {
            match ty.id() {
                LogicalTypeId::List
                | LogicalTypeId::Array
                | LogicalTypeId::Map
                | LogicalTypeId::Union
                | LogicalTypeId::Variant
                | LogicalTypeId::Geometry => false,
                LogicalTypeId::Struct => ty.struct_children().iter().all(|(_, ty)| regular(ty)),
                _ => true,
            }
        }
        let keyed = self.constraints.iter().any(|constraint| match constraint {
            TableConstraint::Check { .. } | TableConstraint::NotNull(_) => false,
            TableConstraint::Unique { columns: keys, .. } => keys.iter().any(|c| columns.contains(c)),
            TableConstraint::ForeignKey(key) => key.columns.iter().any(|c| columns.contains(c)),
        });
        keyed
            || self
                .indexes
                .read()
                .iter()
                .any(|index| index.columns.iter().any(|c| columns.contains(c)))
            || columns.iter().any(|c| !regular(&self.columns[*c].ty))
    }

    fn write_loaded_storage(&self) -> parking_lot::RwLockWriteGuard<'_, ColumnDataCollection> {
        let storage = self.storage.write();
        *self.read_from.write() = None;
        let mut statistics = self.statistics.lock();
        // a write before this one that nobody said the rows of (a commit that replaces them all): what is known
        // can be of rows that moved since, and the report of this write covers only its own rows
        if statistics.unreported {
            statistics.forget();
        }
        statistics.version += 1;
        statistics.unreported = true;
        statistics.distinct = None;
        storage
    }

    /// Whoever calls `write_storage` says what became of the rows, for what is known of them to
    /// stay: the rows at these positions changed, and only their values in `columns`, whatever their types.
    pub fn rows_updated_in_place(&self, positions: impl IntoIterator<Item = usize>, columns: &[usize]) {
        let mut statistics = self.statistics.lock();
        statistics.unreported = false;
        let positions: Vec<usize> = positions.into_iter().collect();
        if let Some(first) = positions.iter().min() {
            statistics.rows_changed_from(*first, self.row_group_size());
        }
        // without any statistics they'd only pile up
        if statistics.columns.is_some() {
            statistics.updated.extend(positions);
            statistics.updated_columns.extend(columns);
        }
    }

    /// All that happened is that rows were added at the end, of which there were `first_new_row`.
    pub fn rows_appended(&self, first_new_row: usize) {
        let mut statistics = self.statistics.lock();
        statistics.unreported = false;
        statistics.rows_changed_from(first_new_row, self.row_group_size());
    }

    /// What `unique_keys` holds the keys of, in that order.
    /// The columns in the order a query sees them.
    /// The rows of a row group of this table.
    pub fn row_group_size(&self) -> usize {
        self.row_group_rows.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The chunks of a full row group of this table.
    pub fn chunks_per_row_group(&self) -> usize {
        (self.row_group_size() / STANDARD_VECTOR_SIZE).max(1)
    }

    pub fn logical_columns(&self) -> Vec<LogicalColumn<'_>> {
        let mut result: Vec<LogicalColumn<'_>> = self
            .columns
            .iter()
            .map(|c| LogicalColumn {
                name: &c.name,
                ty: &c.ty,
                definition: Some(c),
                generated: None,
            })
            .collect();
        for column in &self.generated {
            let position = column.position.min(result.len());
            result.insert(
                position,
                LogicalColumn {
                    name: &column.name,
                    ty: &column.ty,
                    definition: None,
                    generated: Some(&column.expr),
                },
            );
        }
        result
    }

    pub fn is_generated(&self, name: &str) -> bool {
        self.generated.iter().any(|c| c.name.eq_ignore_ascii_case(name))
    }

    pub fn keys(&self) -> Vec<TableKey> {
        let mut keys: Vec<TableKey> = self
            .constraints
            .iter()
            .enumerate()
            .filter_map(|(position, constraint)| match constraint {
                TableConstraint::Unique {
                    columns,
                    primary_key,
                    check_mode,
                    ..
                } => Some(TableKey {
                    columns: columns.clone(),
                    expressions: None,
                    names: columns.iter().map(|c| self.columns[*c].name.clone()).collect(),
                    primary_key: *primary_key,
                    deferred: *check_mode == pintaildb_parser::ast::ConstraintCheckMode::Deferred
                        || self.is_unchecked_key(position),
                }),
                _ => None,
            })
            .collect();
        keys.extend(
            self.indexes
                .read()
                .iter()
                .filter(|index| index.unique)
                .map(|index| TableKey {
                    columns: index.columns.clone(),
                    expressions: Some(index.key_expressions().to_vec()),
                    names: index.names.clone(),
                    primary_key: false,
                    deferred: false,
                }),
        );
        keys
    }

    pub fn types(&self) -> Vec<LogicalType> {
        self.columns.iter().map(|c| c.ty.clone()).collect()
    }

    /// The blocks still open, that row groups were written to ahead of a checkpoint, go: their rows do too.
    fn drop_open_blocks(&self) {
        self.append_blocks.lock().clear();
    }

    /// [`Self::drop_open_blocks`] where only the first `rows` rows stay: not where earlier statements of a transaction
    /// have row groups in them.
    fn drop_open_blocks_after(&self, source: &Arc<dyn TableSource>, rows: usize) {
        let mut end = 0;
        let in_use = crate::storage::appended::AppendedTable::parts_of(source).iter().any(|part| {
            end += part.rows();
            matches!(part, crate::storage::appended::AppendedPart::Written(group) if end <= rows && !group.is_in_file())
        });
        if !in_use {
            self.drop_open_blocks();
        }
    }

    /// Drops the rows from `rows` on, which a statement that failed added. The rows before them all stay, also where
    /// they are in one part with some that go; the error is of reading those, and nothing changed then.
    pub fn truncate(&self, rows: usize) -> Result<()> {
        // rows in a file stay; what the statement wrote to blocks of its own goes, and its rows in memory
        let source = self.source.read().clone();
        if let Some(source) = source {
            let in_source = source.row_count();
            if rows < in_source {
                use crate::storage::appended::{AppendedPart, AppendedTable, collection_between};
                let mut kept = Vec::new();
                let mut end = 0;
                for part in AppendedTable::parts_of(&source) {
                    let part_rows = match &part {
                        AppendedPart::Source(source) => source.row_count(),
                        AppendedPart::Written(written) => written.rows,
                        AppendedPart::Memory(memory) => memory.len(),
                    };
                    if end + part_rows > rows {
                        if end < rows {
                            let part = match part {
                                AppendedPart::Memory(memory) => memory,
                                part => {
                                    let ids = RowIds::of_ranges([(0, part_rows)], part_rows as u64);
                                    let one = AppendedTable::new(vec![part], ids, self.types(), self.row_group_size());
                                    Arc::new(one.read_all()?)
                                }
                            };
                            kept.push(AppendedPart::Memory(Arc::new(collection_between(&part, 0, rows - end))));
                        }
                        break;
                    }
                    end += part_rows;
                    kept.push(part);
                }
                self.drop_open_blocks_after(&source, rows);
                let mut ids = (*self.row_ids(self.row_count())).clone();
                ids.truncate(rows);
                let source: Arc<dyn TableSource> = match kept.as_slice() {
                    [AppendedPart::Source(source)] => source.clone(),
                    _ => Arc::new(AppendedTable::new(kept, ids, self.types(), self.row_group_size())),
                };
                *self.source.write() = Some(source);
                *self.storage.write() = ColumnDataCollection::new(self.types());
            } else {
                self.drop_open_blocks_after(&source, rows);
                self.storage.write().truncate(rows - in_source);
            }
            Arc::make_mut(&mut self.row_ids.lock()).truncate(rows);
            self.statistics.lock().forget();
            return Ok(());
        }
        self.rows_rewritten();
        {
            let mut storage = self.write_loaded_storage();
            storage.truncate(rows);
            let mut statistics = self.statistics.lock();
            statistics.unreported = false;
            statistics.rows_changed_from(rows, self.row_group_size());
            statistics.covered = statistics.covered.min(rows);
            statistics.updated.retain(|position| *position < rows);
        }
        Arc::make_mut(&mut self.row_ids.lock()).truncate(rows);
        *self.unique_keys.lock() = None;
        Ok(())
    }

    /// The column with this name (case-insensitive), by index.
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name.eq_ignore_ascii_case(name))
    }
}

/// The names and types of the columns of a view's query (`ViewColumnInfo`).
#[derive(Debug, Clone, PartialEq)]
pub struct ViewColumns {
    pub names: Vec<String>,
    pub types: Vec<LogicalType>,
}

/// A view (`ViewCatalogEntry`): a query, bound anew each time the view is read.
#[derive(Debug, Clone)]
pub struct ViewCatalogEntry {
    pub schema: String,
    pub name: String,
    pub query: SelectStatement,
    /// the names listed in `CREATE VIEW v (a, b)`
    pub aliases: Vec<String>,
    /// with `enable_view_dependencies`, the tables and views (schema and name) it reads
    pub dependencies: Vec<(String, String)>,
    /// What `COMMENT ON VIEW` said.
    pub comment: Option<String>,
    /// What `COMMENT ON COLUMN` said of its columns, by name.
    pub column_comments: Vec<(String, String)>,
    /// `ViewSecurityType::SECURE_VIEW`: the optimizer pushes nothing into it
    pub secure: bool,
    /// how long the text of `query` is, once something asked ([`Self::text_length`])
    pub text_length: std::sync::OnceLock<usize>,
    /// the columns it had when it was bound last, or that its file says, which files of older versions need
    pub columns: Arc<Mutex<Option<Arc<ViewColumns>>>>,
}

impl ViewCatalogEntry {
    /// `ViewCatalogEntry::UpdateBinding`: what binding its query gave.
    pub fn update_columns(&self, names: &[String], types: &[LogicalType]) {
        let mut columns = self.columns.lock();
        if !columns.as_ref().is_some_and(|c| c.names == names && c.types == types) {
            *columns = Some(Arc::new(ViewColumns {
                names: names.to_vec(),
                types: types.to_vec(),
            }));
        }
    }

    /// How long the text of its query is, for the stack that binding it takes ([`crate::stack::with_text`]).
    pub fn text_length(&self) -> usize {
        *self.text_length.get_or_init(|| self.query.to_string().len())
    }

    /// Whether it reads the table or view `name` of `schema`.
    pub fn depends_on(&self, schema: &str, name: &str) -> bool {
        self.dependencies
            .iter()
            .any(|(s, n)| s.eq_ignore_ascii_case(schema) && n.eq_ignore_ascii_case(name))
    }

    /// `ViewCatalogEntry::ToSQL` of a view of a database's catalog: a view of the temporary schema
    /// is `TEMP`, its schema left out.
    pub fn to_sql(&self) -> String {
        self.create_sql(self.schema == TEMP_SCHEMA)
    }

    /// `CreateViewInfo::ToString`: `CREATE [TEMP] [SECURE] VIEW`, then the name with its schema
    /// unless that is `main` (`HIDE_DEFAULT_SCHEMA`) or the temporary one.
    pub fn create_sql(&self, temporary: bool) -> String {
        let mut sql = String::from("CREATE ");
        if temporary {
            sql += "TEMP ";
        }
        sql += if self.secure { "SECURE VIEW " } else { "VIEW " };
        if !self.schema.eq_ignore_ascii_case(DEFAULT_SCHEMA) && self.schema != TEMP_SCHEMA {
            sql += &sql_identifier(&self.schema);
            sql.push('.');
        }
        sql += &sql_identifier(&self.name);
        if !self.aliases.is_empty() {
            let aliases: Vec<String> = self.aliases.iter().map(|a| sql_identifier(a)).collect();
            sql += &format!(" ({})", aliases.join(", "));
        }
        format!("{sql} AS {};", self.query)
    }
}

/// A macro with its overloads (`ScalarMacroCatalogEntry`, `TableMacroCatalogEntry`).
#[derive(Debug, Clone)]
pub struct MacroCatalogEntry {
    pub name: String,
    pub table_macro: bool,
    pub macros: Vec<MacroFunction>,
    /// What `COMMENT ON MACRO` said.
    pub comment: Option<String>,
    /// with `enable_macro_dependencies`, the entries of this catalog its bodies read
    pub dependencies: Vec<MacroDependency>,
    /// a macro of the system catalog (`internal`): its bodies call what the system catalog has
    pub internal: bool,
}

/// An entry a macro reads (`LogicalDependency`): a table or view, or a macro.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacroDependency {
    pub schema: String,
    pub name: String,
    /// `None` for a table or view, else whether it is a table macro
    pub table_macro: Option<bool>,
}

impl MacroCatalogEntry {
    /// `CatalogTypeToString`.
    pub fn type_name(&self) -> &'static str {
        macro_type_name(self.table_macro)
    }

    /// Whether it reads the table or view `name` of `schema`.
    pub fn depends_on_entry(&self, schema: &str, name: &str) -> bool {
        self.dependencies.iter().any(|d| {
            d.table_macro.is_none() && d.schema.eq_ignore_ascii_case(schema) && d.name.eq_ignore_ascii_case(name)
        })
    }

    /// Whether it calls the macro `name` of `schema`, of this kind.
    pub fn depends_on_macro(&self, schema: &str, name: &str, table_macro: bool) -> bool {
        self.dependencies.iter().any(|d| {
            d.table_macro == Some(table_macro)
                && d.schema.eq_ignore_ascii_case(schema)
                && d.name.eq_ignore_ascii_case(name)
        })
    }
}

/// `CatalogTypeToString` of a macro entry.
pub fn macro_type_name(table_macro: bool) -> &'static str {
    if table_macro {
        "Table Macro Function"
    } else {
        "Macro Function"
    }
}

/// The state of a sequence (`SequenceData`).
#[derive(Debug, Clone)]
pub struct SequenceData {
    /// How often it was used, by which logs tell the last state.
    pub usage_count: u64,
    /// the value `nextval` returns next
    pub counter: i64,
    pub last_value: Option<i64>,
    pub increment: i64,
    pub min_value: i64,
    pub max_value: i64,
    pub cycle: bool,
    /// what it started from (`start_value`); a file keeps the counter as that
    pub start_value: i64,
}

/// A sequence (`SequenceCatalogEntry`). Its values are not transactional, as in the C++ baseline.
#[derive(Debug)]
pub struct SequenceCatalogEntry {
    pub name: String,
    /// shared with the entry a `COMMENT ON SEQUENCE` replaces it by, whose counter it is
    data: Arc<Mutex<SequenceData>>,
    /// `ALTER SEQUENCE ... OWNED BY`: the table or sequence of its schema that owns it, which
    /// takes it along when dropped (an ownership dependency, which is not saved)
    owner: Option<(&'static str, String)>,
    /// What `COMMENT ON SEQUENCE` said.
    pub comment: Option<String>,
}

impl SequenceCatalogEntry {
    /// Whether the entry `name` of the kind `kind` owns it.
    fn is_owned_by(&self, kind: &str, name: &str) -> bool {
        let owner = self.owner.as_ref();
        owner.is_some_and(|(k, o)| *k == kind && o.eq_ignore_ascii_case(name))
    }

    /// This sequence as an entry of its own, for a transaction that others don't see, owned by `name`.
    fn with_owner(&self, kind: &'static str, name: &str) -> Arc<Self> {
        Arc::new(Self {
            name: self.name.clone(),
            data: Arc::clone(&self.data),
            owner: Some((kind, name.to_string())),
            comment: self.comment.clone(),
        })
    }

    /// Whether `other` is this sequence, though its comment or owner can have changed.
    pub fn is_same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.data, &other.data)
    }

    /// The same number for entries of one sequence ([`Self::is_same`]), as long as one of them exists.
    pub(crate) fn identity(&self) -> usize {
        Arc::as_ptr(&self.data) as usize
    }

    /// Whether what a file says of `other` is what it says of this one, the state aside: who owns it is not saved.
    pub fn is_stored_as(&self, other: &Self) -> bool {
        self.is_same(other) && self.comment == other.comment
    }

    /// Its state, for a checkpoint.
    pub fn data(&self) -> SequenceData {
        self.data.lock().clone()
    }

    /// The state that a write-ahead log recorded (`ReplayValue`).
    pub fn replay_value(&self, usage_count: u64, counter: i64, last_value: Option<i64>) {
        let mut data = self.data.lock();
        data.usage_count = usage_count;
        data.counter = counter;
        data.last_value = last_value;
    }

    /// `DeriveLastValue`: storage versions before v2.0.0 only have the counter. The caller knows that
    /// the sequence was used.
    pub fn derive_last_value(&self) {
        let mut data = self.data.lock();
        if data.last_value.is_some() {
            return;
        }
        let Some(last_value) = data.counter.checked_sub(data.increment) else {
            return;
        };
        // a counter that wrapped around in a cycle does not tell
        if (data.min_value..=data.max_value).contains(&last_value) {
            data.last_value = Some(last_value);
        }
    }

    /// `SequenceCatalogEntry::CurrentValue`.
    pub fn current_value(&self) -> Result<i64> {
        self.data.lock().last_value.ok_or_else(|| {
            Error::new(
                ErrorKind::Sequence,
                "currval: sequence is not yet defined in this session",
            )
        })
    }

    /// `SequenceCatalogEntry::NextValue`; `counter_derives_last_value` as `GetExhaustedCounter` checks it: the
    /// sequence is stored in a file older than v2.0.0, where an exhausted counter would read as a last value.
    pub fn next_value(&self, counter_derives_last_value: bool) -> Result<i64> {
        let mut data = self.data.lock();
        let result = data.counter;
        let next = data.counter.checked_add(data.increment);
        let next_counter = if data.cycle {
            match next {
                None if data.increment < 0 => data.max_value,
                None => data.min_value,
                Some(next) if next < data.min_value => data.max_value,
                Some(next) if next > data.max_value => data.min_value,
                Some(next) => next,
            }
        } else {
            // an exhausted sequence keeps a counter outside of its range
            let mut exhausted = result < data.min_value || result > data.max_value;
            let mut counter = next.unwrap_or(0);
            if !exhausted && next.is_none() {
                // the counter moves to an int64 outside of the range, if there is one
                let outside = [i64::MAX, i64::MIN]
                    .into_iter()
                    .filter(|_| !counter_derives_last_value)
                    .find(|c| *c < data.min_value || *c > data.max_value);
                match outside {
                    Some(outside) => counter = outside,
                    None => exhausted = true,
                }
            }
            if exhausted {
                let (bound, value) = if data.increment < 0 {
                    ("minimum", data.min_value)
                } else {
                    ("maximum", data.max_value)
                };
                return Err(Error::new(
                    ErrorKind::Sequence,
                    format!(
                        "nextval: reached {bound} value of sequence {} ({value})",
                        sql_quoted_identifier(&self.name)
                    ),
                ));
            }
            counter
        };
        data.counter = next_counter;
        data.last_value = Some(result);
        data.usage_count += 1;
        Ok(result)
    }

    /// `SequenceCatalogEntry::SetValue`.
    pub fn set_value(&self, value: i64, is_called: bool, counter_derives_last_value: bool) -> Result<i64> {
        {
            let mut data = self.data.lock();
            if value < data.min_value || value > data.max_value {
                return Err(Error::new(
                    ErrorKind::Sequence,
                    format!(
                        "setval: value {value} is out of bounds for sequence {} ({}..{})",
                        sql_quoted_identifier(&self.name),
                        data.min_value,
                        data.max_value
                    ),
                ));
            }
            data.counter = value;
            data.usage_count += 1;
            if !is_called {
                return Ok(value);
            }
        }
        // as if nextval had just returned `value`
        self.next_value(counter_derives_last_value)
    }
}

/// An entry of a schema's table set, which tables and views share, so that a table and a view
/// cannot have the same name.
#[derive(Debug, Clone)]
pub enum TableOrView {
    Table(Arc<TableCatalogEntry>),
    View(Arc<ViewCatalogEntry>),
}

impl TableOrView {
    pub fn name(&self) -> &str {
        match self {
            Self::Table(table) => &table.name,
            Self::View(view) => &view.name,
        }
    }

    /// `CatalogTypeToString`.
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Table(_) => "Table",
            Self::View(_) => "View",
        }
    }
}

/// A schema (`SchemaCatalogEntry`).
#[derive(Debug)]
pub struct SchemaCatalogEntry {
    pub name: String,
    /// the name of the catalog (database) the schema is in
    pub catalog: String,
    /// The schemas from the outermost down to this one (`GetSchemaPath`): only the name for a
    /// top-level schema
    pub path: Vec<String>,
    tables: RwLock<BTreeMap<String, TableOrView>>,
    sequences: RwLock<BTreeMap<String, Arc<SequenceCatalogEntry>>>,
    /// the scalar macros and the table macros, which can share a name
    macros: [RwLock<BTreeMap<String, Arc<MacroCatalogEntry>>>; 2],
    /// the types of CREATE TYPE, by name, with what `COMMENT ON TYPE` said
    types: RwLock<BTreeMap<String, TypeEntry>>,
    /// the triggers of the tables of the schema, by name
    triggers: RwLock<BTreeMap<String, Arc<TriggerCatalogEntry>>>,
    /// the rows of a row group of the tables of its database (`ROW_GROUP_SIZE`), shared with the catalog
    row_group_rows: Arc<std::sync::atomic::AtomicUsize>,
    ahead: AheadSlot,
    /// of the copy of a catalog that a transaction has: the rows of tables made here are its own until its commit
    forked: bool,
}

/// A type of CREATE TYPE, and its comment.
pub(crate) type TypeEntry = (LogicalType, Option<String>, Option<Vec<UsedType>>);

/// What to do when an entry being created already exists (`OnCreateConflict`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnCreateConflict {
    Error,
    Ignore,
    Replace,
}

fn key(name: &str) -> String {
    name.to_lowercase()
}

/// A trigger's key in its schema: its table, then its name, in the order of names per table.
fn trigger_key(table: &str, name: &str) -> String {
    format!("{}{SCHEMA_PATH_SEPARATOR}{}", key(table), key(name))
}

/// What separates the schemas of a nested schema's path in its key: no name can have it.
pub const SCHEMA_PATH_SEPARATOR: char = '\u{1f}';

/// The key of the schema at `path`: a top-level schema's is its name.
pub fn schema_key<S: AsRef<str>>(path: &[S]) -> String {
    let parts: Vec<String> = path.iter().map(|p| key(p.as_ref())).collect();
    parts.join(&SCHEMA_PATH_SEPARATOR.to_string())
}

/// A schema's key as SQL writes the path: `s1.child`.
pub fn display_schema(schema: &str) -> String {
    schema.replace(SCHEMA_PATH_SEPARATOR, ".")
}

impl SchemaCatalogEntry {
    fn new(name: &str) -> Self {
        Self::at_path(vec![name.to_string()])
    }

    /// The schema at `path`, nested in the one before it if there is one.
    fn at_path(path: Vec<String>) -> Self {
        Self::at_path_in(
            path,
            Arc::new(std::sync::atomic::AtomicUsize::new(ROW_GROUP_ROWS)),
            AheadSlot::default(),
            TEMP_SCHEMA,
        )
    }

    fn at_path_in(
        path: Vec<String>,
        row_group_rows: Arc<std::sync::atomic::AtomicUsize>,
        ahead: AheadSlot,
        catalog: &str,
    ) -> Self {
        Self {
            row_group_rows,
            ahead,
            forked: false,
            catalog: catalog.to_string(),
            name: path.last().cloned().unwrap_or_default(),
            path,
            tables: RwLock::new(BTreeMap::new()),
            sequences: RwLock::new(BTreeMap::new()),
            triggers: RwLock::new(BTreeMap::new()),
            macros: [RwLock::new(BTreeMap::new()), RwLock::new(BTreeMap::new())],
            types: RwLock::new(BTreeMap::new()),
        }
    }

    pub fn get_type(&self, name: &str) -> Option<LogicalType> {
        self.types.read().get(&key(name)).map(|(ty, ..)| ty.clone())
    }

    /// How an entry names the schema it is in: a nested one by its path, which looks it up as
    /// its key does.
    pub fn ident(&self) -> String {
        self.path.join(&SCHEMA_PATH_SEPARATOR.to_string())
    }

    /// The key of the schema in its catalog.
    pub fn key(&self) -> String {
        schema_key(&self.path)
    }

    /// The key of the schema it is nested in (`GetParentSchema`), if it is.
    pub fn parent_key(&self) -> Option<String> {
        (self.path.len() > 1).then(|| schema_key(&self.path[..self.path.len() - 1]))
    }

    /// What writes the appends of its database ahead of a checkpoint, if it does.
    pub(crate) fn ahead_writer(&self) -> Option<Arc<dyn AheadWriter>> {
        self.ahead.read().clone()
    }

    /// An empty table of `columns` that is not in the catalog, whose rows go to the blocks of the database as those
    /// of a table of the schema do.
    pub(crate) fn unlisted_table(&self, name: &str, columns: Vec<ColumnDefinition>) -> TableCatalogEntry {
        let types = columns.iter().map(|column| column.ty.clone()).collect();
        let rows = ColumnDataCollection::new(types);
        let table = TableCatalogEntry::new(self.name.clone(), name.to_string(), columns, rows, Vec::new());
        table
            .row_group_rows
            .store(self.row_group_size(), std::sync::atomic::Ordering::Relaxed);
        *table.ahead.write() = Some(self.ahead.clone());
        self.number_rows(&table);
        table
    }

    /// The rows of a table made in a transaction have the ids of rows that only it has (`LocalStorage`).
    fn number_rows(&self, table: &TableCatalogEntry) {
        if self.forked {
            table.set_row_ids(RowIds::starting_at(MAX_ROW_ID));
        }
    }

    /// The rows of a row group of its tables.
    pub(crate) fn row_group_size(&self) -> usize {
        self.row_group_rows.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// An empty schema at the same place, whose tables write ahead as those here do.
    pub(crate) fn empty_like(&self) -> Self {
        Self::at_path_in(
            self.path.clone(),
            self.row_group_rows.clone(),
            self.ahead.clone(),
            &self.catalog,
        )
    }

    /// The schema as one of the copy of the catalog that a transaction has, or not (`forked`).
    pub(crate) fn in_transaction(mut self, forked: bool) -> Self {
        self.forked = forked;
        self
    }

    /// `DuckSchemaEntry::CreateType`.
    /// `uses` are the user types it was made of, if that is known.
    pub fn create_type(
        &self,
        name: &str,
        ty: LogicalType,
        uses: Option<Vec<UsedType>>,
        on_conflict: OnCreateConflict,
    ) -> Result<()> {
        let mut types = self.types.write();
        if types.contains_key(&key(name)) {
            match on_conflict {
                OnCreateConflict::Error => {
                    return Err(Error::new(
                        ErrorKind::Catalog,
                        format!("Type with name \"{name}\" already exists!"),
                    ));
                }
                OnCreateConflict::Ignore => return Ok(()),
                OnCreateConflict::Replace => {}
            }
        }
        types.insert(key(name), (ty, None, uses));
        Ok(())
    }

    /// What `COMMENT ON TYPE` said of a type.
    pub fn type_comment(&self, name: &str) -> Option<String> {
        self.types
            .read()
            .get(&key(name))
            .and_then(|(_, comment, _)| comment.clone())
    }

    /// `COMMENT ON TYPE`: false if there is no such type.
    pub fn set_type_comment(&self, name: &str, comment: Option<String>) -> bool {
        match self.types.write().get_mut(&key(name)) {
            Some(entry) => {
                entry.1 = comment;
                true
            }
            None => false,
        }
    }

    /// The user types that the type `name` was made of, or `None` where a file did not say it.
    pub(crate) fn types_in(&self, name: &str) -> Option<Vec<UsedType>> {
        self.types.read().get(&key(name)).and_then(|(.., uses)| uses.clone())
    }

    /// The custom types, by name.
    pub fn type_entries(&self) -> Vec<(String, LogicalType)> {
        self.types
            .read()
            .iter()
            .map(|(n, (t, ..))| (n.clone(), t.clone()))
            .collect()
    }

    pub fn sequence_entries(&self) -> Vec<Arc<SequenceCatalogEntry>> {
        self.sequences.read().values().cloned().collect()
    }

    pub fn macro_entries(&self, table_macro: bool) -> Vec<Arc<MacroCatalogEntry>> {
        self.macros[usize::from(table_macro)].read().values().cloned().collect()
    }

    /// Drops a type, returning whether it existed.
    pub fn drop_type(&self, name: &str) -> bool {
        self.types.write().remove(&key(name)).is_some()
    }

    /// All the tables and views, by name.
    pub fn tables_and_views(&self) -> Vec<TableOrView> {
        self.tables.read().values().cloned().collect()
    }

    /// The table or view with this name.
    pub fn get_entry(&self, name: &str) -> Option<TableOrView> {
        self.tables.read().get(&key(name)).cloned()
    }

    /// `DuckSchemaEntry::AddEntryInternal` up to adding the entry: whether to add it, given what
    /// exists under its name.
    fn check_conflict(
        tables: &BTreeMap<String, TableOrView>,
        name: &str,
        type_name: &str,
        on_conflict: OnCreateConflict,
    ) -> Result<bool> {
        let Some(existing) = tables.get(&key(name)) else {
            return Ok(true);
        };
        match on_conflict {
            OnCreateConflict::Error => Err(Error::new(
                ErrorKind::Catalog,
                format!("{} with name \"{name}\" already exists!", existing.type_name()),
            )),
            OnCreateConflict::Ignore => Ok(false),
            OnCreateConflict::Replace if existing.type_name() != type_name => Err(Error::new(
                ErrorKind::Catalog,
                format!(
                    "Existing object {} is of type {}, trying to replace with type {type_name}",
                    sql_quoted_identifier(name),
                    existing.type_name()
                ),
            )),
            OnCreateConflict::Replace => {
                Self::check_not_referenced(tables, existing)?;
                Ok(true)
            }
        }
    }

    fn register_foreign_keys(tables: &BTreeMap<String, TableOrView>, table: &Arc<TableCatalogEntry>) {
        for constraint in &table.constraints {
            if let TableConstraint::ForeignKey(ForeignKey {
                referenced: Some(parent),
                ..
            }) = constraint
                && let Some(TableOrView::Table(parent)) = tables.get(&key(&parent.name))
            {
                parent.referenced_by.lock().push(Arc::downgrade(table));
            }
        }
    }

    /// Whether a table with a foreign key to `table` exists.
    pub fn is_referenced(&self, table: &TableCatalogEntry) -> bool {
        let tables = self.tables.read();
        table
            .referenced_by
            .lock()
            .iter()
            .filter_map(Weak::upgrade)
            .any(|child| matches!(tables.get(&key(&child.name)), Some(TableOrView::Table(t)) if Arc::ptr_eq(t, &child)))
    }

    /// The index with this name, and its table.
    pub fn get_index(&self, name: &str) -> Option<(Arc<TableCatalogEntry>, Arc<IndexCatalogEntry>)> {
        self.tables.read().values().find_map(|entry| {
            let TableOrView::Table(table) = entry else {
                return None;
            };
            let index = table
                .indexes
                .read()
                .iter()
                .find(|i| i.name.eq_ignore_ascii_case(name))
                .cloned()?;
            Some((table.clone(), index))
        })
    }

    /// Drops an index, returning whether it existed.
    pub fn drop_index(&self, name: &str) -> bool {
        let Some((table, index)) = self.get_index(name) else {
            return false;
        };
        table.indexes.write().retain(|other| !Arc::ptr_eq(other, &index));
        *table.unique_keys.lock() = None;
        true
    }

    /// `AlterEntry`: `table` takes the place of the entry called `old_name`.
    pub fn replace_table(&self, old_name: &str, table: Arc<TableCatalogEntry>) {
        // (an ALTER makes it anew, and large inserts into it go to blocks as before, but for one of the database that a
        // transaction alters: at the commit, its rows get their ids one by one)
        if table.rows_from.is_none() {
            table.set_ahead(self);
        }
        let mut tables = self.tables.write();
        tables.remove(&key(old_name));
        Self::register_foreign_keys(&tables, &table);
        let new_name = table.name.clone();
        tables.insert(key(&table.name), TableOrView::Table(table));
        drop(tables);
        if !old_name.eq_ignore_ascii_case(&new_name) {
            self.rename_owner("table", old_name, &new_name);
        }
    }

    /// `COMMENT ON VIEW` and `COMMENT ON COLUMN` of a view: the view with these comments takes
    /// its place. False if there is no such view.
    pub fn set_view_comments(
        &self,
        name: &str,
        comment: Option<String>,
        column_comments: Vec<(String, String)>,
    ) -> bool {
        let mut tables = self.tables.write();
        let Some(TableOrView::View(view)) = tables.get(&key(name)) else {
            return false;
        };
        let view = ViewCatalogEntry {
            comment,
            column_comments,
            ..(**view).clone()
        };
        tables.insert(key(name), TableOrView::View(Arc::new(view)));
        true
    }

    /// `COMMENT ON MACRO`: the macro with the comment takes its place. False if there is none.
    pub fn set_macro_comment(&self, name: &str, table_macro: bool, comment: Option<String>) -> bool {
        let mut entries = self.macros[usize::from(table_macro)].write();
        let Some(entry) = entries.get(&key(name)) else {
            return false;
        };
        let entry = MacroCatalogEntry {
            comment,
            ..(**entry).clone()
        };
        entries.insert(key(name), Arc::new(entry));
        true
    }

    /// `COMMENT ON SEQUENCE`: the sequence with the comment, and its state, takes its place.
    pub fn set_sequence_comment(&self, name: &str, comment: Option<String>) -> bool {
        let mut sequences = self.sequences.write();
        let Some(sequence) = sequences.get(&key(name)) else {
            return false;
        };
        let replacement = SequenceCatalogEntry {
            name: sequence.name.clone(),
            data: Arc::clone(&sequence.data),
            owner: sequence.owner.clone(),
            comment,
        };
        sequences.insert(key(name), Arc::new(replacement));
        true
    }

    pub fn rename_view(&self, view: &ViewCatalogEntry, new_name: &str) -> Result<()> {
        let old_name = view.name.clone();
        let mut tables = self.tables.write();
        tables.remove(&key(&view.name));
        let view = ViewCatalogEntry {
            schema: view.schema.clone(),
            name: new_name.to_string(),
            query: view.query.clone(),
            aliases: view.aliases.clone(),
            dependencies: view.dependencies.clone(),
            comment: view.comment.clone(),
            column_comments: view.column_comments.clone(),
            secure: view.secure,
            text_length: Default::default(),
            columns: Arc::new(Mutex::new(view.columns.lock().clone())),
        };
        tables.insert(key(new_name), TableOrView::View(Arc::new(view)));
        drop(tables);
        // the sequences it owns stay its own
        self.rename_owner("view", &old_name, new_name);
        Ok(())
    }

    /// `AlterFKInfo` of a DROP: a table that a foreign key points at has to stay.
    fn check_not_referenced(tables: &BTreeMap<String, TableOrView>, entry: &TableOrView) -> Result<()> {
        let TableOrView::Table(table) = entry else {
            return Ok(());
        };
        for child in table.referenced_by.lock().iter().filter_map(Weak::upgrade) {
            if matches!(tables.get(&key(&child.name)), Some(TableOrView::Table(t)) if Arc::ptr_eq(t, &child)) {
                return Err(Error::new(
                    ErrorKind::Catalog,
                    format!(
                        "Could not drop the table because this table is main key table of the table {}",
                        sql_quoted_identifier(&child.name)
                    ),
                ));
            }
        }
        Ok(())
    }

    /// `DuckSchemaEntry::CreateTable`: `None` when the table exists and the conflict is ignored.
    pub fn create_table(
        &self,
        name: &str,
        columns: Vec<ColumnDefinition>,
        generated: Vec<GeneratedColumn>,
        constraints: Vec<TableConstraint>,
        on_conflict: OnCreateConflict,
    ) -> Result<Option<Arc<TableCatalogEntry>>> {
        let mut tables = self.tables.write();
        if !Self::check_conflict(&tables, name, "Table", on_conflict)? {
            return Ok(None);
        }
        let types = columns.iter().map(|c| c.ty.clone()).collect();
        let mut table = TableCatalogEntry::new(
            self.ident(),
            name.to_string(),
            columns,
            ColumnDataCollection::new(types),
            constraints,
        );
        table.generated = generated;
        table.catalog = self.catalog.clone();
        table.row_group_rows.store(
            self.row_group_rows.load(std::sync::atomic::Ordering::Relaxed),
            std::sync::atomic::Ordering::Relaxed,
        );
        *table.ahead.write() = Some(self.ahead.clone());
        self.number_rows(&table);
        let table = Arc::new(table);
        Self::register_foreign_keys(&tables, &table);
        tables.insert(key(name), TableOrView::Table(table.clone()));
        Ok(Some(table))
    }

    /// `DuckSchemaEntry::CreateView`.
    pub fn create_view(
        &self,
        name: &str,
        query: SelectStatement,
        aliases: Vec<String>,
        on_conflict: OnCreateConflict,
        dependencies: Vec<(String, String)>,
        secure: bool,
    ) -> Result<()> {
        let mut tables = self.tables.write();
        if Self::check_conflict(&tables, name, "View", on_conflict)? {
            let view = ViewCatalogEntry {
                schema: self.ident(),
                name: name.to_string(),
                query,
                aliases,
                dependencies,
                comment: None,
                column_comments: Vec::new(),
                secure,
                text_length: Default::default(),
                columns: Arc::default(),
            };
            tables.insert(key(name), TableOrView::View(Arc::new(view)));
        }
        Ok(())
    }

    /// `DuckSchemaEntry::DropEntry`, for `type_name` entries: whether there was one to drop.
    pub fn drop_entry(&self, name: &str, type_name: &str) -> Result<bool> {
        let mut tables = self.tables.write();
        let Some(existing) = tables.get(&key(name)) else {
            return Ok(false);
        };
        if existing.type_name() != type_name {
            return Err(Error::new(
                ErrorKind::Catalog,
                format!(
                    "Existing object {} is of type {}, trying to drop type {type_name}",
                    sql_quoted_identifier(name),
                    existing.type_name()
                ),
            ));
        }
        Self::check_not_referenced(&tables, existing)?;
        tables.remove(&key(name));
        drop(tables);
        // the sequences it owns go with it
        self.drop_owned(if type_name == "View" { "view" } else { "table" }, name);
        Ok(true)
    }

    /// The trigger `name` on `table`: trigger names are unique per table.
    pub fn get_trigger(&self, table: &str, name: &str) -> Option<Arc<TriggerCatalogEntry>> {
        self.triggers.read().get(&trigger_key(table, name)).cloned()
    }

    /// The triggers of the schema, by name.
    pub fn trigger_entries(&self) -> Vec<Arc<TriggerCatalogEntry>> {
        self.triggers.read().values().cloned().collect()
    }

    /// The triggers on `table`, in the order of their names (`TableCatalogEntry::GetTriggersForEvent`).
    pub fn triggers_on(&self, table: &str) -> Vec<Arc<TriggerCatalogEntry>> {
        self.triggers
            .read()
            .values()
            .filter(|t| t.table.eq_ignore_ascii_case(table))
            .cloned()
            .collect()
    }

    /// `DuckSchemaEntry::CreateEntry` of a trigger: whether it was created.
    pub fn create_trigger(&self, trigger: TriggerCatalogEntry, on_conflict: OnCreateConflict) -> Result<bool> {
        let mut triggers = self.triggers.write();
        if let Some(existing) = triggers.get(&trigger_key(&trigger.table, &trigger.name)) {
            match on_conflict {
                OnCreateConflict::Error => {
                    return Err(Error::new(
                        ErrorKind::Catalog,
                        format!(
                            "Trigger with name \"{}\" already exists on table \"{}\"",
                            trigger.name, existing.table
                        ),
                    ));
                }
                OnCreateConflict::Ignore => return Ok(false),
                OnCreateConflict::Replace => {}
            }
        }
        triggers.insert(trigger_key(&trigger.table, &trigger.name), Arc::new(trigger));
        Ok(true)
    }

    /// Drops a trigger, returning whether it existed.
    pub fn drop_trigger(&self, table: &str, name: &str) -> bool {
        self.triggers.write().remove(&trigger_key(table, name)).is_some()
    }

    /// Drops the triggers on `table`, which go with it.
    pub fn drop_triggers_on(&self, table: &str) {
        self.triggers
            .write()
            .retain(|_, t| !t.table.eq_ignore_ascii_case(table));
    }

    /// Puts a changed trigger in place of the one of its name.
    pub fn replace_trigger(&self, old_table: &str, trigger: TriggerCatalogEntry) {
        let mut triggers = self.triggers.write();
        triggers.remove(&trigger_key(old_table, &trigger.name));
        triggers.insert(trigger_key(&trigger.table, &trigger.name), Arc::new(trigger));
    }

    pub fn get_sequence(&self, name: &str) -> Option<Arc<SequenceCatalogEntry>> {
        self.sequences.read().get(&key(name)).cloned()
    }

    /// `DuckSchemaEntry::CreateSequence`.
    pub fn create_sequence(&self, name: &str, data: SequenceData, on_conflict: OnCreateConflict) -> Result<()> {
        // replacing drops the sequence first, which the table that owns it keeps from happening
        if on_conflict == OnCreateConflict::Replace
            && let Some(owner) = self.owner_of(name)
        {
            return Err(entries_in_use(name, "sequence", &[owner]));
        }
        let mut sequences = self.sequences.write();
        if sequences.contains_key(&key(name)) {
            match on_conflict {
                OnCreateConflict::Error => {
                    return Err(Error::new(
                        ErrorKind::Catalog,
                        format!("Sequence with name \"{name}\" already exists!"),
                    ));
                }
                OnCreateConflict::Ignore => return Ok(()),
                OnCreateConflict::Replace => {}
            }
        }
        let sequence = SequenceCatalogEntry {
            name: name.to_string(),
            data: Arc::new(Mutex::new(data)),
            owner: None,
            comment: None,
        };
        sequences.insert(key(name), Arc::new(sequence));
        Ok(())
    }

    /// Drops a sequence, returning whether it existed; the sequences it owns go with it.
    pub fn drop_sequence(&self, name: &str) -> bool {
        let existed = self.sequences.write().remove(&key(name)).is_some();
        if existed {
            self.drop_owned("sequence", name);
        }
        existed
    }

    /// The sequences that `kind` `owner` owns: dropped along with it.
    fn drop_owned(&self, kind: &str, owner: &str) {
        let owned: Vec<String> = self
            .sequences
            .read()
            .values()
            .filter(|s| s.is_owned_by(kind, owner))
            .map(|s| s.name.clone())
            .collect();
        for sequence in owned {
            self.drop_sequence(&sequence);
        }
    }

    /// A renamed table or sequence keeps what it owns.
    pub fn rename_owner(&self, kind: &'static str, old_name: &str, new_name: &str) {
        for sequence in self.sequences.write().values_mut() {
            if sequence.is_owned_by(kind, old_name) {
                *sequence = sequence.with_owner(kind, new_name);
            }
        }
    }

    /// `sequence` of this schema gets the owner that `from`, the same one in a transaction, has.
    fn take_owner(&self, from: &SequenceCatalogEntry) {
        for sequence in self.sequences.write().values_mut() {
            if sequence.is_same(from)
                && let Some((kind, name)) = &from.owner
            {
                *sequence = sequence.with_owner(kind, name);
            }
        }
    }

    /// `CatalogSet::AlterOwnership` + `DependencyManager::AddOwnership`: `owner_name`, a table or
    /// else a sequence of this schema, comes to own the sequence `name`.
    pub fn alter_ownership(&self, name: &str, owner_name: &str) -> Result<()> {
        let dependency = |message: String| Error::new(ErrorKind::Dependency, message);
        let Some(entry) = self.get_sequence(name) else {
            return Err(Error::new(ErrorKind::Catalog, "Couldn't change ownership!"));
        };
        let owner: (&'static str, String, Option<Arc<SequenceCatalogEntry>>) =
            match self.tables.read().get(&key(owner_name)) {
                Some(TableOrView::Table(table)) => ("table", table.name.clone(), None),
                Some(TableOrView::View(view)) => ("view", view.name.clone(), None),
                None => match self.get_sequence(owner_name) {
                    Some(sequence) => ("sequence", sequence.name.clone(), Some(sequence)),
                    None => {
                        return Err(Error::new(
                            ErrorKind::Catalog,
                            format!("CatalogElement \"{}.{owner_name}\" does not exist!", self.name),
                        ));
                    }
                },
            };
        if let Some(sequence) = &owner.2 {
            if sequence.is_same(&entry) {
                return Err(dependency(format!(
                    "{} can not become its own owner",
                    sql_quoted_identifier(&entry.name)
                )));
            }
            // the owner may not be owned itself
            if let Some((_, by)) = &sequence.owner {
                return Err(dependency(format!(
                    "{} can not become the owner, it is already owned by {}",
                    sql_quoted_identifier(&owner.1),
                    sql_quoted_identifier(by)
                )));
            }
        }
        // nor may the entry own others
        let mut sequences = self.sequences.write();
        if let Some(owned) = sequences.values().find(|s| s.is_owned_by("sequence", &entry.name)) {
            return Err(dependency(format!(
                "{} already owns {}. Cannot have circular dependencies",
                sql_quoted_identifier(&entry.name),
                sql_quoted_identifier(&owned.name)
            )));
        }
        match &entry.owner {
            Some((kind, by)) if !(*kind == owner.0 && by.eq_ignore_ascii_case(&owner.1)) => Err(dependency(format!(
                "{} is already owned by {}",
                sql_quoted_identifier(&entry.name),
                sql_quoted_identifier(by)
            ))),
            Some(_) => Ok(()),
            None => {
                sequences.insert(key(name), entry.with_owner(owner.0, &owner.1));
                Ok(())
            }
        }
    }

    /// The entry that owns the sequence `name`, as its kind and name, if one does.
    fn owner_of(&self, name: &str) -> Option<(&'static str, String)> {
        self.get_sequence(name)?.owner.clone()
    }

    pub fn get_macro(&self, name: &str, table_macro: bool) -> Option<Arc<MacroCatalogEntry>> {
        self.macros[usize::from(table_macro)].read().get(&key(name)).cloned()
    }

    /// `DuckSchemaEntry::CreateFunction` for a macro.
    pub fn create_macro(
        &self,
        name: &str,
        table_macro: bool,
        macros: Vec<MacroFunction>,
        on_conflict: OnCreateConflict,
        dependencies: Vec<MacroDependency>,
    ) -> Result<()> {
        let mut entries = self.macros[usize::from(table_macro)].write();
        if entries.contains_key(&key(name)) {
            match on_conflict {
                OnCreateConflict::Error => {
                    return Err(Error::new(
                        ErrorKind::Catalog,
                        format!("{} with name \"{name}\" already exists!", macro_type_name(table_macro)),
                    ));
                }
                OnCreateConflict::Ignore => return Ok(()),
                OnCreateConflict::Replace => {}
            }
        }
        let entry = MacroCatalogEntry {
            name: name.to_string(),
            table_macro,
            macros,
            comment: None,
            dependencies,
            internal: false,
        };
        entries.insert(key(name), Arc::new(entry));
        Ok(())
    }

    /// Drops a macro of this kind: whether there was one to drop.
    pub fn drop_macro(&self, name: &str, table_macro: bool) -> bool {
        self.macros[usize::from(table_macro)]
            .write()
            .remove(&key(name))
            .is_some()
    }

    /// `CatalogSet::SimilarEntry`: the score and the name of the closest table or view.
    fn similar_entry(&self, name: &str) -> Option<(f64, String)> {
        let mut best: Option<(f64, String)> = None;
        for entry in self.tables.read().values() {
            let score = similarity_rating(entry.name(), name);
            if score > best.as_ref().map_or(0.0, |(best, _)| *best) {
                best = Some((score, entry.name().to_string()));
            }
        }
        best
    }

    /// The tables whose defaults use the sequence `name`.
    fn tables_using_sequence(&self, name: &str) -> Vec<String> {
        let Some(current) = self.get_sequence(name) else {
            return Vec::new();
        };
        self.tables_using_sequence_entry(&current)
    }

    /// The tables of this schema whose defaults or CHECK constraints call `current`, a sequence of any schema.
    fn tables_using_sequence_entry(&self, current: &Arc<SequenceCatalogEntry>) -> Vec<String> {
        self.tables
            .read()
            .values()
            .filter_map(|entry| match entry {
                TableOrView::Table(table) if table.uses_sequence(current) => Some(table.name.clone()),
                _ => None,
            })
            .collect()
    }

    /// An index whose expressions call the macro `name`, which keeps it from going
    /// (`DependencyManager`).
    pub fn index_using_macro(&self, name: &str) -> Option<String> {
        for entry in self.tables.read().values() {
            let TableOrView::Table(table) = entry else { continue };
            for index in table.indexes.read().iter() {
                let mut found = false;
                for expression in &index.parsed {
                    pintaildb_parser::transformer::visit_expr_mut(&mut expression.clone(), &mut |e: &mut Expr| {
                        if let pintaildb_parser::ast::ExprKind::Function(function) = &e.kind {
                            found |= function.name.name.eq_ignore_ascii_case(name);
                        }
                    });
                }
                if found {
                    return Some(index.name.clone());
                }
            }
        }
        None
    }

    /// `DROP SEQUENCE`: the tables that use it stop it, or go with it under CASCADE, those of the other schemas
    /// `others` of its catalog too.
    pub fn drop_sequence_checked(&self, name: &str, cascade: bool, others: &[Arc<SchemaCatalogEntry>]) -> Result<bool> {
        let Some(current) = self.get_sequence(name) else {
            return Ok(false);
        };
        let mut users: Vec<(&'static str, String)> = self
            .tables_using_sequence(name)
            .into_iter()
            .map(|t| ("table", t))
            .collect();
        let elsewhere: Vec<(&Arc<SchemaCatalogEntry>, String)> = others
            .iter()
            .filter(|schema| !std::ptr::eq(Arc::as_ptr(schema), self))
            .flat_map(|schema| {
                schema
                    .tables_using_sequence_entry(&current)
                    .into_iter()
                    .map(move |table| (schema, table))
            })
            .collect();
        if !elsewhere.is_empty() && !cascade {
            let mut named = users.clone();
            named.extend(elsewhere.iter().map(|(_, table)| ("table", table.clone())));
            return Err(entries_in_use(name, "sequence", &named));
        }
        for (schema, table) in &elsewhere {
            schema.drop_entry(table, "Table")?;
        }
        // the entry that owns it depends on it too
        if let Some(owner) = self.owner_of(name)
            && !users
                .iter()
                .any(|(k, u)| *k == owner.0 && u.eq_ignore_ascii_case(&owner.1))
        {
            users.push(owner);
        }
        if !users.is_empty() && !cascade {
            return Err(entries_in_use(name, "sequence", &users));
        }
        for (kind, user) in &users {
            match *kind {
                "sequence" => {
                    self.drop_sequence(user);
                }
                "view" => {
                    self.drop_entry(user, "View")?;
                }
                _ => {
                    self.drop_entry(user, "Table")?;
                }
            }
        }
        self.drop_sequence(name);
        Ok(true)
    }

    /// The type and name of each entry, for "depends on" messages.
    fn entries(&self) -> Vec<(String, String)> {
        let tables = self.tables.read();
        let sequences = self.sequences.read();
        let types = self.types.read();
        let (scalar_macros, table_macros) = (self.macros[0].read(), self.macros[1].read());
        tables
            .values()
            .map(|e| (e.type_name().to_lowercase(), e.name().to_string()))
            .chain(sequences.values().map(|s| ("sequence".to_string(), s.name.clone())))
            .chain(types.keys().map(|t| ("type".to_string(), t.clone())))
            .chain(
                scalar_macros
                    .values()
                    .chain(table_macros.values())
                    .map(|m| (m.type_name().to_lowercase(), m.name.clone())),
            )
            .collect()
    }
}

fn next_catalog_number() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// A lineage for a table that is new, which is its oid too (`DatabaseManager::NextOid`, whose first is 20000): the
/// object id that an ALTER keeps.
fn next_lineage() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(20000);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// A database's catalog (`DuckCatalog`).
#[derive(Debug)]
pub struct Catalog {
    pub name: String,
    /// Which catalog of the process this is. No other ever has the number, whereas one can be made at the address of
    /// one that is gone.
    pub(crate) number: u64,
    schemas: RwLock<BTreeMap<String, Arc<SchemaCatalogEntry>>>,
    database_list: RwLock<Option<std::sync::Weak<dyn DatabaseList>>>,
    versions: Mutex<CatalogVersions>,
    /// Whether this is the copy of a transaction, which has temporary objects of its own already.
    forked: bool,
    /// The storage version of the file the catalog is in, if it is in one
    storage_version: RwLock<Option<pintaildb_common::serializer::StorageVersion>>,
    /// `ROW_GROUP_SIZE`: the rows of a row group of its tables, which its schemas share
    pub(crate) row_group_rows: Arc<std::sync::atomic::AtomicUsize>,
    /// what writes appends ahead of a checkpoint, of a database in a file
    ahead: AheadSlot,
    /// `DEFAULT_TABLE`: the table, by its schema (if given) and name, that the name of the database stands for in a
    /// query (`Catalog::SetDefaultTable`)
    default_table: RwLock<Option<(Option<String>, String)>>,
    /// `CSVRejectsTable` in the `ObjectCache`: the (scan, error) names of the rejects tables made so far, which
    /// tables of those names may be reused as (shared with the transactions' copies)
    pub rejects_pairs: Arc<Mutex<std::collections::HashSet<(String, String)>>>,
    /// Of a database whose damaged rows are left out (`SKIP_DAMAGED_ROWS`), which those are; `None` of any other,
    /// where reading them is an error.
    pub skipped_rows: Mutex<Option<Vec<crate::storage::damaged::DamagedRows>>>,
    /// Of a database attached with `IGNORE_METADATA_CHECKSUMS`: what was read although its checksum is wrong.
    pub unverified: Mutex<Option<crate::storage::unverified::Unverified>>,
}

thread_local! {
    /// The temporary objects of the connection that this thread is running a statement of.
    static SESSION_TEMP: std::cell::RefCell<Option<Arc<SchemaCatalogEntry>>> = const { std::cell::RefCell::new(None) };
}

/// For as long as it lives, statements on this thread have these temporary objects: as in C++ they
/// are the connection's, whereas the catalog is shared by all of them.
pub struct SessionTemp(Option<Arc<SchemaCatalogEntry>>);

impl SessionTemp {
    pub fn enter(temp: &Arc<SchemaCatalogEntry>) -> Self {
        Self(SESSION_TEMP.with_borrow_mut(|current| current.replace(temp.clone())))
    }

    pub fn new_schema() -> Arc<SchemaCatalogEntry> {
        Arc::new(SchemaCatalogEntry::new(TEMP_SCHEMA))
    }
}

impl Drop for SessionTemp {
    fn drop(&mut self) {
        SESSION_TEMP.with_borrow_mut(|current| *current = self.0.take());
    }
}

/// What a catalog holds at a moment, to go back to when a statement turns out to conflict.
#[derive(Debug)]
pub struct CatalogSnapshot {
    schemas: BTreeMap<String, Arc<SchemaCatalogEntry>>,
    entries: Vec<SchemaEntries>,
    /// sharing their buffers with the tables, whose writes copy what they change
    table_rows: Vec<TableRows>,
}

/// The rows and indexes of a table in a [`CatalogSnapshot`].
#[derive(Debug)]
struct TableRows {
    table: Arc<TableCatalogEntry>,
    rows: ColumnDataCollection,
    source: Option<Arc<dyn TableSource>>,
    indexes: Vec<Arc<IndexCatalogEntry>>,
    ids: Arc<RowIds>,
    changes: u64,
}

impl TableRows {
    fn of(table: &Arc<TableCatalogEntry>) -> Self {
        // a table that is still in a file comes back as it is, without reading it
        // the source as it is, and the rows appended after it in memory
        let (source, rows) = table.copied_parts();
        Self {
            table: table.clone(),
            rows,
            source,
            indexes: table.indexes.read().clone(),
            ids: table.row_ids.lock().clone(),
            changes: table.row_changes(),
        }
    }

    fn restore(self) {
        let table = self.table;
        table.rows_rewritten();
        *table.write_loaded_storage() = self.rows;
        *table.source.write() = self.source;
        *table.indexes.write() = self.indexes;
        *table.row_ids.lock() = self.ids;
        *table.unique_keys.lock() = None;
        table.changes_undone(self.changes);
    }
}

/// What the tables of some names were before a statement that creates and fills them in several steps (`dbgen`,
/// `dsdgen`), to go back to when it fails. Nobody else may write to them meanwhile.
#[derive(Debug)]
pub struct TablesBefore {
    entries: Vec<(Arc<SchemaCatalogEntry>, String, Option<TableOrView>)>,
    /// the rows of those that are tables, and whether none of their blocks was still open
    rows: Vec<(TableRows, bool)>,
}

/// Of each generator that a statement runs, what its tables were before.
pub type GeneratedTables = Arc<Mutex<Vec<TablesBefore>>>;

impl TablesBefore {
    /// Of the tables called `names` in each of `schemas`.
    pub fn of(schemas: &[Arc<SchemaCatalogEntry>], names: &[String]) -> Self {
        let mut before = Self {
            entries: Vec::new(),
            rows: Vec::new(),
        };
        for schema in schemas {
            for name in names {
                let entry = schema.get_entry(name);
                if let Some(TableOrView::Table(table)) = &entry {
                    let closed = table.append_blocks.lock().is_empty();
                    before.rows.push((TableRows::of(table), closed));
                }
                before.entries.push((schema.clone(), key(name), entry));
            }
        }
        before
    }

    /// The tables created since are gone, those replaced are back, and the others have the rows they had.
    pub fn restore(self) {
        for (schema, name, entry) in self.entries {
            let mut tables = schema.tables.write();
            let now = match entry.clone() {
                Some(entry) => tables.insert(name, entry),
                None => tables.remove(&name),
            };
            drop(tables);
            if let Some(TableOrView::Table(now)) = now
                && !matches!(&entry, Some(TableOrView::Table(table)) if Arc::ptr_eq(table, &now))
            {
                now.drop_open_blocks();
            }
        }
        for (rows, closed) in self.rows {
            let table = rows.table.clone();
            if closed {
                table.drop_open_blocks();
            }
            rows.restore();
            // what is known of the rows can be of those that are gone
            table.statistics.lock().forget();
        }
    }
}

/// The contents of a schema in a [`CatalogSnapshot`].
#[derive(Debug)]
struct SchemaEntries {
    schema: Arc<SchemaCatalogEntry>,
    tables: BTreeMap<String, TableOrView>,
    sequences: BTreeMap<String, Arc<SequenceCatalogEntry>>,
    macros: [BTreeMap<String, Arc<MacroCatalogEntry>>; 2],
    types: BTreeMap<String, TypeEntry>,
    triggers: BTreeMap<String, Arc<TriggerCatalogEntry>>,
}

impl Catalog {
    /// The damaged rows of its tables ([`crate::storage::damaged`]), with whether they are left out of them.
    pub fn damaged_rows(&self) -> Result<(Vec<crate::storage::damaged::DamagedRows>, bool)> {
        if let Some(skipped) = &*self.skipped_rows.lock() {
            return Ok((skipped.clone(), true));
        }
        let mut damaged = Vec::new();
        for schema in self.schemas() {
            for entry in schema.tables_and_views() {
                let TableOrView::Table(table) = entry else { continue };
                let source = table.checkpointed();
                let disk = source
                    .as_ref()
                    .and_then(|source| source.as_any().downcast_ref::<crate::storage::table_data::DiskTable>());
                if let Some(disk) = disk {
                    damaged.extend(disk.damaged_rows()?);
                }
            }
        }
        Ok((damaged, false))
    }

    /// `StorageManager::GetStorageVersion`, of a catalog in a file.
    pub fn storage_version(&self) -> Option<pintaildb_common::serializer::StorageVersion> {
        *self.storage_version.read()
    }

    pub fn set_storage_version(&self, version: pintaildb_common::serializer::StorageVersion) {
        *self.storage_version.write() = Some(version);
    }

    /// `VerifyConstraintCheckModeStorageVersion`: a file before v2.0.0 has no place for IMMEDIATE or
    /// DEFERRED. The caller leaves out temporary tables.
    pub fn check_constraint_check_mode(&self, check_mode: pintaildb_parser::ast::ConstraintCheckMode) -> Result<()> {
        if check_mode == pintaildb_parser::ast::ConstraintCheckMode::Default {
            return Ok(());
        }
        match self.storage_version() {
            Some(version) if version < pintaildb_common::serializer::StorageVersion::V2_0_0 => Err(Error::new(
                ErrorKind::Binder,
                "Explicit constraint check mode is only supported for storage versions v2.0.0 and higher.\nUse an \
                 in-memory database, or ATTACH with (STORAGE_VERSION 'v2.0.0')",
            )),
            _ => Ok(()),
        }
    }

    /// `CheckTypeIsSupported`: what files before a storage version can't hold.
    pub fn check_column_type(&self, ty: &LogicalType) -> Result<()> {
        use pintaildb_common::serializer::StorageVersion;
        // a TYPE can't be stored, whatever the file
        let mut has_type = false;
        each_type(ty, &mut |ty: &LogicalType| has_type |= ty.id() == LogicalTypeId::Type);
        if has_type {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "A table cannot be created with a 'TYPE' column",
            ));
        }
        let Some(version) = self.storage_version() else {
            return Ok(());
        };
        let unsupported = |what: &str, required: StorageVersion| {
            Err(Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "{what} columns are not supported in storage versions prior to {} (database {} is using storage \
                     version {})",
                    required.display_name(false),
                    self.name,
                    version.display_name(false)
                ),
            ))
        };
        let mut found = Ok(());
        each_type(ty, &mut |ty: &LogicalType| {
            if found.is_err() {
                return;
            }
            found = match ty.id() {
                LogicalTypeId::LegacyAggregateState if version < StorageVersion::V2_0_0 => {
                    unsupported("Aggregate state", StorageVersion::V2_0_0)
                }
                LogicalTypeId::Struct if version < StorageVersion::V2_0_0 && ty.struct_children().is_empty() => {
                    unsupported("Empty STRUCT", StorageVersion::V2_0_0)
                }
                LogicalTypeId::Tuple if version < StorageVersion::V2_0_0 => {
                    unsupported("TUPLE", StorageVersion::V2_0_0)
                }
                LogicalTypeId::Variant if version < StorageVersion::V1_5_0 => {
                    unsupported("VARIANT", StorageVersion::V1_5_0)
                }
                _ => Ok(()),
            };
        });
        found
    }

    /// Says who lists the databases that this one is among.
    pub fn set_database_list(&self, list: std::sync::Weak<dyn DatabaseList>) {
        *self.database_list.write() = Some(list);
    }

    /// `Catalog::SetDefaultTable`.
    pub fn set_default_table(&self, schema: Option<String>, name: String) {
        *self.default_table.write() = Some((schema, name));
    }

    /// `Catalog::HasDefaultTable`: the schema (`main` unless given) and name of the default table, if there is one.
    pub fn default_table(&self) -> Option<(String, String)> {
        let default = self.default_table.read();
        let (schema, name) = default.as_ref()?;
        let schema = schema.clone().unwrap_or_else(|| DEFAULT_SCHEMA.to_string());
        Some((schema, name.clone()))
    }

    /// All databases, or none if this one is on its own.
    pub fn databases(&self) -> Vec<DatabaseListing> {
        let list = self.database_list.read().as_ref().and_then(std::sync::Weak::upgrade);
        list.map_or_else(Vec::new, |list| list.databases())
    }

    /// `use_it` with the catalog of the database called `name`, if there is one.
    pub fn with_database(&self, name: &str, use_it: &mut dyn FnMut(&Catalog)) {
        let list = self.database_list.read().as_ref().and_then(std::sync::Weak::upgrade);
        if let Some(list) = list {
            list.with_catalog(name, use_it);
        }
    }

    /// A snapshot to [`Catalog::restore`] later.
    pub fn snapshot(&self) -> CatalogSnapshot {
        let schemas = self.schema_map();
        let mut entries = Vec::with_capacity(schemas.len());
        let mut table_rows = Vec::new();
        for schema in schemas.values() {
            let tables = schema.tables.read().clone();
            for entry in tables.values() {
                if let TableOrView::Table(table) = entry {
                    table_rows.push(TableRows::of(table));
                }
            }
            entries.push(SchemaEntries {
                schema: schema.clone(),
                tables,
                sequences: schema.sequences.read().clone(),
                macros: [schema.macros[0].read().clone(), schema.macros[1].read().clone()],
                types: schema.types.read().clone(),
                triggers: schema.triggers.read().clone(),
            });
        }
        CatalogSnapshot {
            schemas,
            entries,
            table_rows,
        }
    }

    /// Goes back to a snapshot: what was created since is gone, and what was dropped is back.
    pub fn restore(&self, snapshot: CatalogSnapshot) {
        let mut schemas = snapshot.schemas;
        if self.session_temp().is_some()
            && let Some(shared) = self.schemas.read().get(TEMP_SCHEMA)
        {
            schemas.insert(key(TEMP_SCHEMA), shared.clone());
        }
        *self.schemas.write() = schemas;
        for saved in snapshot.entries {
            *saved.schema.tables.write() = saved.tables;
            *saved.schema.sequences.write() = saved.sequences;
            let [scalar, table] = saved.macros;
            *saved.schema.macros[0].write() = scalar;
            *saved.schema.macros[1].write() = table;
            *saved.schema.types.write() = saved.types;
            *saved.schema.triggers.write() = saved.triggers;
        }
        snapshot.table_rows.into_iter().for_each(TableRows::restore);
    }

    /// A catalog with the default `main` schema.
    pub fn new(name: &str) -> Self {
        let catalog = Self {
            name: name.to_string(),
            schemas: RwLock::new(BTreeMap::new()),
            database_list: RwLock::new(None),
            versions: Mutex::default(),
            forked: false,
            storage_version: RwLock::new(None),
            row_group_rows: Arc::new(std::sync::atomic::AtomicUsize::new(ROW_GROUP_ROWS)),
            ahead: AheadSlot::default(),
            default_table: RwLock::new(None),
            rejects_pairs: Arc::default(),
            number: next_catalog_number(),
            skipped_rows: Mutex::new(None),
            unverified: Mutex::new(None),
        };
        for name in [DEFAULT_SCHEMA, TEMP_SCHEMA] {
            // temporary tables aren't in the file
            let ahead = if name == TEMP_SCHEMA {
                AheadSlot::default()
            } else {
                catalog.ahead.clone()
            };
            let schema = SchemaCatalogEntry::at_path_in(
                vec![name.to_string()],
                catalog.row_group_rows.clone(),
                ahead,
                &catalog.name,
            );
            catalog.schemas.write().insert(key(name), Arc::new(schema));
        }
        catalog
    }

    /// `ROW_GROUP_SIZE` of the database: the tables created from now on have row groups of this many rows.
    /// What writes the appends of the database ahead of a checkpoint.
    pub fn set_ahead_writer(&self, writer: Arc<dyn AheadWriter>) {
        *self.ahead.write() = Some(writer);
    }

    pub fn set_row_group_rows(&self, rows: usize) {
        self.row_group_rows.store(rows, std::sync::atomic::Ordering::Relaxed);
    }

    /// `DuckCatalog::CreateSchema`.
    pub fn create_schema(&self, name: &str, on_conflict: OnCreateConflict) -> Result<()> {
        self.create_schema_path(&[name.to_string()], on_conflict)
    }

    /// `DuckCatalog::CreateSchemaInternal`: a schema at `path`, nested in the schemas before it,
    /// which have to exist.
    pub fn create_schema_path(&self, path: &[String], on_conflict: OnCreateConflict) -> Result<()> {
        let mut schemas = self.schemas.write();
        let name = path.last().expect("a schema has a name");
        if path.len() > 1 && !schemas.contains_key(&schema_key(&path[..path.len() - 1])) {
            // `LookupSchemaPath`: the root that is no schema, else the first parent that is missing
            if !schemas.contains_key(&key(&path[0])) {
                return Err(Error::new(
                    ErrorKind::Catalog,
                    format!("\"{}\" is not a catalog or schema", path[0]),
                ));
            }
            let missing = (2..path.len())
                .find(|end| !schemas.contains_key(&schema_key(&path[..*end])))
                .expect("a parent is missing");
            return Err(missing_entry("Schema", &path[missing - 1]));
        }
        let schema_key = schema_key(path);
        if schemas.contains_key(&schema_key) {
            match on_conflict {
                OnCreateConflict::Error => {
                    return Err(Error::new(
                        ErrorKind::Catalog,
                        format!("Schema with name \"{name}\" already exists!"),
                    ));
                }
                OnCreateConflict::Ignore => return Ok(()),
                OnCreateConflict::Replace => dependency_check(&schemas, &schemas[&schema_key])?,
            }
        }
        schemas.insert(
            schema_key,
            Arc::new(
                SchemaCatalogEntry::at_path_in(
                    path.to_vec(),
                    self.row_group_rows.clone(),
                    self.ahead.clone(),
                    &self.name,
                )
                .in_transaction(self.forked),
            ),
        );
        Ok(())
    }

    /// `DuckCatalog::DropSchema`: a schema with entries, or with schemas in it, only goes with
    /// CASCADE, which drops what is nested in it too.
    pub fn drop_schema(&self, name: &str, if_exists: bool, cascade: bool) -> Result<()> {
        let mut schemas = self.schemas.write();
        let Some(schema) = schemas.get(&key(name)) else {
            return if if_exists {
                Ok(())
            } else {
                Err(self.missing_schema(&schemas, name))
            };
        };
        if name.eq_ignore_ascii_case(DEFAULT_SCHEMA) {
            return Err(Error::new(
                ErrorKind::Catalog,
                format!("Cannot drop entry {name} because it is an internal system entry"),
            ));
        }
        if !cascade {
            dependency_check(&schemas, schema)?;
        }
        let dropped = key(name);
        let nested = format!("{dropped}{SCHEMA_PATH_SEPARATOR}");
        schemas.retain(|schema, _| *schema != dropped && !schema.starts_with(&nested));
        Ok(())
    }

    /// `CatalogException::MissingEntry` of a schema: of a nested one, the first schema of its path
    /// that is missing.
    fn missing_schema(&self, schemas: &BTreeMap<String, Arc<SchemaCatalogEntry>>, schema: &str) -> Error {
        let path: Vec<&str> = schema.split(SCHEMA_PATH_SEPARATOR).collect();
        let missing = (1..=path.len())
            .find(|end| !schemas.contains_key(&schema_key(&path[..*end])))
            .unwrap_or(path.len());
        missing_entry("Schema", path[missing - 1])
    }

    /// The schemas nested right in `schema`.
    pub fn nested_schemas(&self, schema: &SchemaCatalogEntry) -> Vec<Arc<SchemaCatalogEntry>> {
        let parent = schema.key();
        self.schemas()
            .into_iter()
            .filter(|nested| nested.parent_key().as_deref() == Some(parent.as_str()))
            .collect()
    }

    /// What the rows of its tables that are in memory take ([`TableCatalogEntry::bytes_in_memory`]).
    pub fn bytes_in_memory(&self) -> usize {
        self.schemas()
            .iter()
            .flat_map(|schema| schema.tables_and_views())
            .map(|entry| match entry {
                TableOrView::Table(table) => table.bytes_in_memory(),
                TableOrView::View(_) => 0,
            })
            .sum()
    }

    /// All the schemas, by name.
    pub fn schemas(&self) -> Vec<Arc<SchemaCatalogEntry>> {
        self.schema_map().into_values().collect()
    }

    pub fn get_schema(&self, name: &str) -> Option<Arc<SchemaCatalogEntry>> {
        let name = key(name);
        if name == TEMP_SCHEMA
            && let Some(temp) = self.session_temp()
        {
            return Some(temp);
        }
        self.schemas.read().get(&name).cloned()
    }

    /// Whether this is the copy that a transaction works on.
    pub(crate) fn is_of_transaction(&self) -> bool {
        self.forked
    }

    pub(crate) fn session_temp(&self) -> Option<Arc<SchemaCatalogEntry>> {
        if self.forked {
            return None;
        }
        SESSION_TEMP.with_borrow(Clone::clone)
    }

    /// The tables with a DEFERRED key, which a commit checks.
    pub fn deferred_tables(&self) -> Vec<Arc<TableCatalogEntry>> {
        let mut found = Vec::new();
        for schema in self.schema_map().values() {
            for entry in schema.tables.read().values() {
                if let TableOrView::Table(table) = entry
                    && table.has_deferred_keys()
                {
                    found.push(table.clone());
                }
            }
        }
        found
    }

    /// The schemas as the connection on this thread sees them.
    fn schema_map(&self) -> BTreeMap<String, Arc<SchemaCatalogEntry>> {
        let mut schemas = self.schemas.read().clone();
        if let Some(temp) = self.session_temp() {
            schemas.insert(key(TEMP_SCHEMA), temp);
        }
        schemas
    }

    /// The schema an object qualified with `schema` (or not, with `None`) lives in.
    pub fn schema_for(&self, schema: Option<&str>) -> Result<Arc<SchemaCatalogEntry>> {
        let default = default_schema();
        let name = schema.unwrap_or(&default);
        self.get_schema(name)
            .ok_or_else(|| self.missing_schema(&self.schemas.read(), name))
    }

    /// `schema_for`, of what is called `name`: without a schema that can be a temporary one.
    pub fn schema_with_entry(&self, schema: Option<&str>, name: &str) -> Result<Arc<SchemaCatalogEntry>> {
        if schema.is_some() {
            return self.schema_for(schema);
        }
        // the temporary schema, then the search path (`CatalogSearchPath`)
        let found = std::iter::once(TEMP_SCHEMA.to_string())
            .chain(std::iter::once(default_schema()))
            .chain(search_schemas())
            .find_map(|key| self.get_schema(&key).filter(|s| s.get_entry(name).is_some()));
        found.map_or_else(|| self.schema_for(None), Ok)
    }

    /// `Catalog::GetEntry`: looks the name up in `schema`, or without one along the search path:
    /// `search_first` (the schema of the view being bound), then the default schema.
    pub fn get_entry(&self, schema: Option<&str>, search_first: Option<&str>, name: &str) -> Result<TableOrView> {
        let entry = match schema {
            Some(schema) => {
                if self.get_schema(schema).is_none() {
                    return Err(Error::new(
                        ErrorKind::Catalog,
                        format!(
                            "Table with name \"{0}.{name}\" does not exist because schema \"{0}\" does not exist.",
                            display_schema(schema)
                        ),
                    ));
                }
                self.schema_for(Some(schema))?.get_entry(name)
            }
            None => [TEMP_SCHEMA]
                .iter()
                .chain(search_first.iter())
                .chain(search_schemas().iter().map(String::as_str).collect::<Vec<_>>().iter())
                .find_map(|schema| self.get_schema(schema)?.get_entry(name)),
        };
        entry.ok_or_else(|| self.missing_table(schema, search_first, name))
    }

    /// `Catalog::CreateMissingEntryException`: suggests the most similar table, and one in a schema
    /// off the search path, qualified, when that one is much closer.
    pub(crate) fn missing_table(&self, schema: Option<&str>, search_first: Option<&str>, name: &str) -> Error {
        const UNSEEN_PENALTY: f64 = 0.2;
        let searched: Vec<String> = match schema {
            Some(schema) => vec![schema.to_string()],
            // (the search path ends in the `main` and `pg_catalog` of the system catalog)
            None => [TEMP_SCHEMA]
                .into_iter()
                .map(str::to_string)
                .chain(search_first.map(str::to_string))
                .chain(search_schemas())
                .chain(["main".to_string(), "pg_catalog".to_string()])
                .collect(),
        };
        let schemas = self.schemas();
        // each schema's most similar entry, and those of the views of the system catalog
        // (`CatalogSet::SimilarEntry` scores default entries without creating them)
        let mut candidates: Vec<(String, f64, String)> = schemas
            .iter()
            .filter_map(|entry| {
                entry
                    .similar_entry(name)
                    .map(|(score, similar)| (entry.name.clone(), score, similar))
            })
            .collect();
        let mut system: Vec<(&str, f64, &str)> = Vec::new();
        for (view_schema, view, _) in defaults_table_views() {
            let score = similarity_rating(view, name);
            match system.iter_mut().find(|(s, ..)| s == view_schema) {
                Some(best) if score > best.1 => *best = (view_schema, score, view),
                Some(_) => {}
                None => system.push((view_schema, score, view)),
            }
        }
        candidates.extend(
            system
                .into_iter()
                .map(|(s, score, v)| (s.to_string(), score, v.to_string())),
        );
        // `GetCatalogEntries`: an unqualified name is looked for in the other attached databases too, which name it
        // by the database (and the schema, other than `main`)
        if schema.is_none() {
            for database in self.databases() {
                self.with_database(&database.name, &mut |catalog| {
                    // this catalog under the name the session gave it: its `main` is this one's
                    let same_main = match (catalog.get_schema(DEFAULT_SCHEMA), self.get_schema(DEFAULT_SCHEMA)) {
                        (Some(a), Some(b)) => Arc::ptr_eq(&a, &b),
                        _ => false,
                    };
                    if std::ptr::eq(catalog, self) || same_main {
                        return;
                    }
                    for entry in catalog.schemas() {
                        if entry.name.eq_ignore_ascii_case(TEMP_SCHEMA) {
                            continue;
                        }
                        if let Some((score, similar)) = entry.similar_entry(name) {
                            let qualified = if entry.name.eq_ignore_ascii_case(DEFAULT_SCHEMA) {
                                database.name.clone()
                            } else {
                                format!("{}.{}", database.name, entry.name)
                            };
                            candidates.push((qualified, score, similar));
                        }
                    }
                });
            }
        }
        // `SimilarEntriesInSchemas`: the best of all, ties kept
        let mut seen: Vec<(f64, String)> = Vec::new();
        let mut unseen: Vec<(f64, String)> = Vec::new();
        for (schema_name, score, similar) in candidates {
            if score <= 0.0 {
                continue;
            }
            let (list, entry) = if searched.iter().any(|s| s.eq_ignore_ascii_case(&schema_name)) {
                (&mut seen, similar)
            } else {
                (&mut unseen, format!("{schema_name}.{similar}"))
            };
            match list.first().map(|(best, _)| *best) {
                Some(best) if score < best => {}
                Some(best) if score > best => *list = vec![(score, entry)],
                _ if list.iter().any(|(_, e)| e == &entry) => {}
                _ => list.push((score, entry)),
            }
        }
        let best_seen = seen.first().map_or(0.0, |(score, _)| *score);
        let mut suggestions: Vec<String> = match unseen.first() {
            Some((score, _)) if *score == 1.0 || score - UNSEEN_PENALTY > best_seen => {
                unseen.into_iter().map(|(_, name)| name).collect()
            }
            _ => seen.into_iter().map(|(_, name)| name).collect(),
        };
        suggestions.sort();
        let message = format!("Table with name {name} does not exist!");
        Error::new(
            ErrorKind::Catalog,
            match suggestions.as_slice() {
                [] => message,
                [.., last] if suggestions.len() > 2 => {
                    let rest = suggestions[..suggestions.len() - 1].join(", ");
                    format!("{message}\nDid you mean \"{rest}, or {last}\"?")
                }
                _ => format!("{message}\nDid you mean \"{}\"?", suggestions.join(" or ")),
            },
        )
    }

    /// `Catalog::GetEntry` for a sequence, with the lookup of [`Self::get_entry`].
    pub fn get_sequence(
        &self,
        schema: Option<&str>,
        search_first: Option<&str>,
        name: &str,
    ) -> Result<Arc<SequenceCatalogEntry>> {
        let entry = match schema {
            Some(schema) => self.schema_for(Some(schema))?.get_sequence(name),
            None => [TEMP_SCHEMA]
                .iter()
                .chain(search_first.iter())
                .chain(search_schemas().iter().map(String::as_str).collect::<Vec<_>>().iter())
                .find_map(|schema| self.get_schema(schema)?.get_sequence(name)),
        };
        entry.ok_or_else(|| missing_entry("Sequence", name))
    }

    /// `Catalog::GetEntry` for a macro, with the lookup of [`Self::get_entry`].
    pub fn get_macro(
        &self,
        schema: Option<&str>,
        search_first: Option<&str>,
        name: &str,
        table_macro: bool,
    ) -> Result<Option<Arc<MacroCatalogEntry>>> {
        Ok(self
            .get_macro_in(schema, search_first, name, table_macro)?
            .map(|(_, entry)| entry))
    }

    /// [`Self::get_macro`], with the schema it was found in.
    pub fn get_macro_in(
        &self,
        schema: Option<&str>,
        search_first: Option<&str>,
        name: &str,
        table_macro: bool,
    ) -> Result<Option<(String, Arc<MacroCatalogEntry>)>> {
        Ok(match schema {
            Some(schema) => {
                let schema = self.schema_for(Some(schema))?;
                schema.get_macro(name, table_macro).map(|entry| (schema.ident(), entry))
            }
            None => [TEMP_SCHEMA]
                .iter()
                .chain(search_first.iter())
                .chain(search_schemas().iter().map(String::as_str).collect::<Vec<_>>().iter())
                .find_map(|schema| {
                    let schema = self.get_schema(schema)?;
                    schema.get_macro(name, table_macro).map(|entry| (schema.ident(), entry))
                }),
        })
    }

    /// `Catalog::GetEntry` for a type.
    pub fn get_type(
        &self,
        schema: Option<&str>,
        search_first: Option<&str>,
        name: &str,
    ) -> Result<Option<LogicalType>> {
        Ok(match schema {
            Some(schema) => self.schema_for(Some(schema))?.get_type(name),
            None => [TEMP_SCHEMA]
                .iter()
                .chain(search_first.iter())
                .chain(search_schemas().iter().map(String::as_str).collect::<Vec<_>>().iter())
                .find_map(|schema| self.get_schema(schema)?.get_type(name)),
        })
    }

    /// `Catalog::GetEntry` for a table: a view by that name is an error.
    pub fn get_table(&self, schema: Option<&str>, name: &str) -> Result<Arc<TableCatalogEntry>> {
        match self.get_entry(schema, None, name)? {
            TableOrView::Table(table) => Ok(table),
            TableOrView::View(_) => Err(Error::new(ErrorKind::Catalog, format!("{name} is not an table"))),
        }
    }
}

/// `DependencyManager::CollectDependents`: why `name` cannot be dropped.
fn entries_in_use(name: &str, kind: &str, dependents: &[(&str, String)]) -> Error {
    let mut message = format!("Cannot drop entry \"{name}\" because there are entries that depend on it.\n");
    for (dependent_kind, dependent) in dependents {
        message += &format!("{dependent_kind} \"{dependent}\" depends on {kind} \"{name}\".\n");
    }
    message += "Use DROP...CASCADE to drop all dependents.";
    Error::new(ErrorKind::Dependency, message)
}

/// `DependencyManager::VerifyExistence`: a schema with tables cannot just go away.
fn dependency_check(schemas: &BTreeMap<String, Arc<SchemaCatalogEntry>>, schema: &SchemaCatalogEntry) -> Result<()> {
    let mut entries = schema.entries();
    let own = schema.key();
    for nested in schemas.values() {
        if nested.parent_key().as_deref() == Some(own.as_str()) {
            entries.push(("Schema".to_string(), nested.name.clone()));
        }
    }
    if entries.is_empty() {
        return Ok(());
    }
    let mut message = format!(
        "Cannot drop entry \"{}\" because there are entries that depend on it.\n",
        schema.name
    );
    for (type_name, name) in entries {
        message += &format!("{type_name} \"{name}\" depends on schema \"{}\".\n", schema.name);
    }
    message += "Use DROP...CASCADE to drop all dependents.";
    Err(Error::new(ErrorKind::Dependency, message))
}

/// The views of the system catalog: (schema, name, query).
fn defaults_table_views() -> &'static [(&'static str, &'static str, &'static str)] {
    defaults_table::VIEWS
}

/// `CatalogException::MissingEntry`.
pub fn missing_entry(kind: &str, name: &str) -> Error {
    Error::new(ErrorKind::Catalog, format!("{kind} with name {name} does not exist!"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a row takes is told by the middle of the first chunks, not by a row with a huge text among them, and anew
    /// for the next append.
    #[test]
    fn a_huge_text_does_not_stand_for_all_rows() {
        use pintaildb_common::value::Value;
        let types = vec![LogicalType::BIGINT, LogicalType::VARCHAR];
        let columns = vec![
            ColumnDefinition::new("i".to_string(), types[0].clone()),
            ColumnDefinition::new("s".to_string(), types[1].clone()),
        ];
        let table = TableCatalogEntry::new(
            "main".to_string(),
            "t".to_string(),
            columns,
            ColumnDataCollection::new(types.clone()),
            Vec::new(),
        );
        let append = |text: &str, rows: usize| {
            let mut chunk = DataChunk::new(&types);
            for row in 0..rows {
                chunk.columns_mut()[0]
                    .set_value(row, &Value::bigint(row as i64))
                    .unwrap();
                chunk.columns_mut()[1].set_value(row, &Value::varchar(text)).unwrap();
            }
            chunk.set_len(rows);
            table.append_storage().unwrap().append(&chunk);
        };
        let measure = || {
            table.measure_rows(&|chunk| crate::execution::temporary::estimated_bytes(chunk) / chunk.len());
            table.row_bytes()
        };
        append(&"x".repeat(5_000_000), 1);
        assert_eq!(measure(), 24, "by the types, as long as there are few rows");
        for _ in 0..MEASURED_CHUNKS + 1 {
            append(&"x".repeat(100), STANDARD_VECTOR_SIZE);
        }
        let measured = measure();
        assert!((124..130).contains(&measured), "{measured}");
        append(&"x".repeat(1000), STANDARD_VECTOR_SIZE);
        assert_eq!(measure(), measured, "the same for all of an append");
        table.end_claims();
        assert_eq!(table.row_bytes(), 24);
        assert_eq!(measure(), measured);
    }

    /// A thread that panics while it has row groups to place doesn't keep those after it waiting.
    #[test]
    fn a_claim_whose_thread_panics_ends_its_turn() {
        let claims = AheadClaims::default();
        let first = Turn {
            claims: &claims,
            turn: 0,
        };
        std::thread::scope(|scope| {
            let second = scope.spawn(|| {
                let _turn = Turn {
                    claims: &claims,
                    turn: 1,
                };
                panic!("while it encodes");
            });
            let third = scope.spawn(|| {
                drop(Turn {
                    claims: &claims,
                    turn: 2,
                })
            });
            drop(first);
            assert!(second.join().is_err());
            third.join().unwrap();
        });
        assert_eq!(claims.state.lock().placing, 3);
    }

    #[test]
    fn tables_are_case_insensitive() {
        let catalog = Catalog::new(DEFAULT_CATALOG);
        let schema = catalog.schema_for(None).unwrap();
        let columns = vec![ColumnDefinition::new("i", LogicalType::INTEGER)];
        schema
            .create_table("Tbl", columns.clone(), Vec::new(), Vec::new(), OnCreateConflict::Error)
            .unwrap();
        assert_eq!(catalog.get_table(None, "TBL").unwrap().name, "Tbl");
        let err = schema
            .create_table("tbl", columns.clone(), Vec::new(), Vec::new(), OnCreateConflict::Error)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Catalog Error: Table with name \"tbl\" already exists!"
        );
        assert!(
            schema
                .create_table("tbl", columns, Vec::new(), Vec::new(), OnCreateConflict::Ignore)
                .unwrap()
                .is_none()
        );
        let err = catalog.get_table(None, "nope").unwrap_err();
        assert_eq!(
            err.to_string(),
            "Catalog Error: Table with name nope does not exist!\nDid you mean \"pg_enum\"?"
        );
    }
}
