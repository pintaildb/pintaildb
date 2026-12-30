// Ported from cpp-baseline/src/common/multi_file/multi_file_reader.cpp (`GetVirtualColumns`) @ rust-port-baseline
//
//! The virtual columns of the scans that read several files (`read_csv`, `read_json`, `read_parquet`):
//! columns that `*` leaves out, but that a query can name. The scans put them after their other columns.

use pintaildb_common::Result;
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;
use pintaildb_common::vector::{DataChunk, Vector};

/// A column every file of a multi-file scan has (`MultiFileReader::GetVirtualColumns`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum VirtualColumn {
    /// the path of the file of the row (`COLUMN_IDENTIFIER_FILENAME`)
    Filename,
    /// the position of the file in the list of files (`COLUMN_IDENTIFIER_FILE_INDEX`)
    FileIndex,
    /// the position of the row in its file, from 0 (`COLUMN_IDENTIFIER_FILE_ROW_NUMBER`)
    FileRowNumber,
    /// Parquet only: the row group of the row in its file, from 0 (`COLUMN_IDENTIFIER_FILE_ROW_GROUP_NUMBER`)
    FileRowGroupNumber,
}

impl VirtualColumn {
    pub const ALL: [Self; 3] = [Self::Filename, Self::FileIndex, Self::FileRowNumber];
    /// `ParquetMultiFileInfo::GetVirtualColumns`: those of every multi-file scan, and the row group
    pub const PARQUET: [Self; 4] = [
        Self::Filename,
        Self::FileIndex,
        Self::FileRowNumber,
        Self::FileRowGroupNumber,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Filename => "filename",
            Self::FileIndex => "file_index",
            Self::FileRowNumber => "file_row_number",
            Self::FileRowGroupNumber => "file_row_group_number",
        }
    }

    pub fn logical_type(self) -> LogicalType {
        match self {
            Self::Filename => LogicalType::VARCHAR,
            Self::FileIndex => LogicalType::UBIGINT,
            Self::FileRowNumber => LogicalType::BIGINT,
            Self::FileRowGroupNumber => LogicalType::UBIGINT,
        }
    }

    /// The virtual columns a scan with columns `names` offers: those that no column of it shadows.
    pub fn for_columns(names: &[String]) -> Vec<Self> {
        Self::offered(&Self::ALL, names)
    }

    /// Those of `all` that no column of `names` shadows.
    fn offered(all: &[Self], names: &[String]) -> Vec<Self> {
        all.iter()
            .copied()
            .filter(|column| !names.iter().any(|n| n.eq_ignore_ascii_case(column.name())))
            .collect()
    }
}

/// The types of `columns`, to go after the other output types of a scan.
pub fn virtual_types(columns: &[VirtualColumn]) -> impl Iterator<Item = LogicalType> + '_ {
    columns.iter().map(|column| column.logical_type())
}

/// What a scan counts to fill `file_row_number`.
#[derive(Debug, Default)]
pub struct VirtualRows {
    file: Option<usize>,
    rows: i64,
    /// of a Parquet file: the row each of its row groups starts at
    row_group_starts: Vec<i64>,
    /// by virtual column, the constant it is in every chunk of the file, once made: a NULL for one nothing reads,
    /// the file's name or number. Copying one shares its buffers, where making one for each chunk took a tenth of
    /// a scan that reads a few columns.
    constants: Vec<Option<Vector>>,
}

impl VirtualRows {
    /// The rows the row groups of the file opened next start at, in order.
    pub fn set_row_group_starts(&mut self, starts: Vec<i64>) {
        self.row_group_starts = starts;
    }

    /// The row group that row `row` of the file is in.
    fn row_group_of(&self, row: i64) -> u64 {
        self.row_group_starts
            .partition_point(|&start| start <= row)
            .saturating_sub(1) as u64
    }

    /// `file_row_group_number` of the `count` rows from row `first` of the file.
    fn row_group_numbers(&self, first: i64, count: usize) -> Vector {
        let mut result = Vector::new(LogicalType::UBIGINT, count);
        for (row, number) in (first..).zip(result.data_mut::<u64>().iter_mut().take(count)) {
            *number = self.row_group_of(row);
        }
        result
    }

    /// `file_row_group_number` of `count` rows whose file row numbers (BIGINT) are `numbers`.
    pub fn row_group_numbers_of(&self, numbers: &Vector, count: usize) -> Vector {
        let mut flat = numbers.clone();
        flat.flatten(count);
        let mut result = Vector::new(LogicalType::UBIGINT, count);
        let rows = flat.data::<i64>();
        for (number, row) in result.data_mut::<u64>().iter_mut().zip(rows).take(count) {
            *number = self.row_group_of(*row);
        }
        result
    }
}

/// `chunk`, rows of file number `file` at `path`, with `columns` after its own.
///
/// `needed`, by virtual column, says which ones something reads; the others are NULL, which costs nothing to make.
/// `None` makes them all.
pub fn append_virtual_columns(
    chunk: DataChunk,
    columns: &[VirtualColumn],
    path: &str,
    file: usize,
    state: &mut VirtualRows,
    needed: Option<&[bool]>,
) -> Result<DataChunk> {
    if state.file != Some(file) {
        state.file = Some(file);
        state.rows = 0;
        state.constants.clear();
    }
    let count = chunk.len();
    let first = state.rows;
    state.rows += count as i64;
    if columns.is_empty() {
        return Ok(chunk);
    }
    let mut result = chunk.into_columns();
    if state.constants.len() < columns.len() {
        state.constants.resize(columns.len(), None);
    }
    for (at, column) in columns.iter().enumerate() {
        let constant = if needed.is_some_and(|needed| !needed.get(at).copied().unwrap_or(true)) {
            Some(Value::null(column.logical_type()))
        } else {
            match column {
                VirtualColumn::Filename => Some(Value::varchar(path)),
                VirtualColumn::FileIndex => Some(Value::ubigint(file as u64)),
                _ => None,
            }
        };
        if let Some(value) = constant {
            result.push(
                state.constants[at]
                    .get_or_insert_with(|| Vector::constant(&value))
                    .clone(),
            );
            continue;
        }
        result.push(match column {
            VirtualColumn::Filename | VirtualColumn::FileIndex => unreachable!("constant above"),
            VirtualColumn::FileRowNumber => Vector::sequence(LogicalType::BIGINT, first, 1)?,
            VirtualColumn::FileRowGroupNumber => state.row_group_numbers(first, count),
        });
    }
    Ok(DataChunk::from_columns(result, count))
}

/// The virtual columns of a scan whose other columns are `names`, and where they go in its output, by name
/// and type (`Binding::virtual_columns`).
#[allow(clippy::type_complexity)]
pub fn bind_virtual_columns(names: &[String]) -> (Vec<VirtualColumn>, Vec<(String, LogicalType, usize)>) {
    bind_offered_columns(&VirtualColumn::ALL, names)
}

/// [`bind_virtual_columns`] of a Parquet scan, which also offers `file_row_group_number`.
#[allow(clippy::type_complexity)]
pub fn bind_parquet_virtual_columns(names: &[String]) -> (Vec<VirtualColumn>, Vec<(String, LogicalType, usize)>) {
    bind_offered_columns(&VirtualColumn::PARQUET, names)
}

#[allow(clippy::type_complexity)]
fn bind_offered_columns(
    all: &[VirtualColumn],
    names: &[String],
) -> (Vec<VirtualColumn>, Vec<(String, LogicalType, usize)>) {
    let columns = VirtualColumn::offered(all, names);
    let bound = columns
        .iter()
        .enumerate()
        .map(|(i, column)| (column.name().to_string(), column.logical_type(), names.len() + i))
        .collect();
    (columns, bound)
}

/// The order in which the binder first read the columns of a scan (`LogicalGet::column_ids`): the
/// columns a scan with projection pushdown outputs come in this order.
#[derive(Debug, Clone, Default)]
pub struct ColumnOrder(std::sync::Arc<std::sync::Mutex<Vec<usize>>>);

/// A plan fragment writes the order as it is now, and the reader keeps its own.
impl serde::Serialize for ColumnOrder {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        let order = self.0.lock().expect("not poisoned").clone();
        order.serialize(s)
    }
}

impl<'de> serde::Deserialize<'de> for ColumnOrder {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let order = Vec::<usize>::deserialize(d)?;
        Ok(Self(std::sync::Arc::new(std::sync::Mutex::new(order))))
    }
}

impl ColumnOrder {
    /// The binder read column `column` of the scan.
    pub fn note(&self, column: usize) {
        let mut order = self.0.lock().expect("not poisoned");
        if !order.contains(&column) {
            order.push(column);
        }
    }

    /// `columns` in the order the binder read them, those it did not read last.
    pub fn arrange(&self, columns: &[usize]) -> Vec<usize> {
        let order = self.0.lock().expect("not poisoned");
        let mut arranged: Vec<usize> = order.iter().copied().filter(|c| columns.contains(c)).collect();
        arranged.extend(columns.iter().copied().filter(|c| !order.contains(c)));
        arranged
    }
}

/// The files of a multi-file scan (`MultiFileList`), shared by the bind, the plan and the scan, and found as they are
/// asked for (`GlobMultiFileList`, a `LazyMultiFileList`): a remote glob (S3) is listed a page at a time, so a scan
/// that stops early (`LIMIT`) lists no more than it reads. What needs every file (the files at once of a parallel
/// scan, their statistics, pruning them by filters, EXPLAIN) asks for [`FileList::all`], which lists the rest.
#[derive(Clone)]
pub struct FileList(std::sync::Arc<parking_lot::Mutex<FileListState>>);

struct FileListState {
    /// what the list was made of, which tells two lists apart before they are listed (`scalar_aggregate_merger`
    /// compares scans by what they print)
    given: Vec<(String, bool)>,
    /// the files found so far, in order
    files: Vec<String>,
    /// the patterns still to expand: the path, and whether it is a file taken as it is (a STRUCT)
    patterns: std::collections::VecDeque<(String, bool)>,
    /// the glob being listed, of the pattern it is of, and whether it found a file yet
    current: Option<(String, Box<dyn pintaildb_common::file_system::GlobFiles>, bool)>,
    /// the extension a directory given as a pattern is read for (`*.parquet` below it)
    extension: &'static str,
    /// `allow_empty`: a pattern may find no file
    allow_empty: bool,
    /// the hive partitions every file has to have, where the bind settled their types before every file was found
    partitions: Option<HivePartitions>,
    /// the directories whose files are wanted, where a filter on the hive partitions rules out others
    wanted: Option<pintaildb_common::file_system::DirectoryFilter>,
    /// a listing left out directories, whose files are not known
    left_out: bool,
    /// an expansion failed: every later ask fails as it did
    failed: Option<pintaildb_common::Error>,
}

/// The hive partitions of the first file of a scan, which every other file has to have too
/// (`MultiFileReader::BindOptions`).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct HivePartitions {
    first: String,
    /// sorted
    keys: Vec<String>,
}

impl HivePartitions {
    /// The partitions of `first`, the first file.
    pub fn of(first: String) -> Self {
        let mut keys: Vec<String> = super::csv::hive_parts(&first).into_iter().map(|(key, _)| key).collect();
        keys.sort();
        Self { first, keys }
    }

    pub fn keys(&self) -> &[String] {
        &self.keys
    }

    /// The error of a file at `path` that has other partitions than the first.
    pub fn check(&self, path: &str) -> Result<()> {
        let parts = super::csv::hive_parts(path);
        let mismatch = |rest: String| {
            Err(pintaildb_common::Error::new(
                pintaildb_common::ErrorKind::Binder,
                format!(
                    "Hive partition mismatch between file \"{}\" and \"{path}\"{rest}",
                    self.first
                ),
            ))
        };
        if let Some(key) = self.keys.iter().find(|key| !parts.iter().any(|(k, _)| k == *key)) {
            return mismatch(format!(": key \"{key}\" not found"));
        }
        if parts.len() != self.keys.len() {
            return mismatch(String::new());
        }
        Ok(())
    }
}

impl std::fmt::Debug for FileList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.0.lock();
        // a list of files given is those files; one of patterns is those patterns, however far it is listed
        if state.given.is_empty() {
            f.debug_struct("FileList").field("files", &state.files).finish()
        } else {
            f.debug_struct("FileList")
                .field("patterns", &state.given)
                .field("allow_empty", &state.allow_empty)
                .finish()
        }
    }
}

impl FileListState {
    fn done(&self) -> bool {
        self.current.is_none() && self.patterns.is_empty()
    }

    /// `ExpandNextPathInternal`: more files from the glob being listed or the next pattern; false when there are no
    /// more.
    fn expand(&mut self) -> Result<bool> {
        if let Some(error) = &self.failed {
            return Err(error.clone());
        }
        let known = self.files.len();
        let mut result = self.expand_unchecked();
        if let Some(partitions) = &self.partitions
            && let Err(error) = self.files[known..].iter().try_for_each(|path| partitions.check(path))
        {
            self.files.truncate(known);
            result = Err(error);
        }
        if let Err(error) = &result {
            self.failed = Some(error.clone());
        }
        result
    }

    fn expand_unchecked(&mut self) -> Result<bool> {
        loop {
            if let Some((pattern, glob, found)) = &mut self.current {
                match glob.next_files()? {
                    Some(files) => {
                        *found |= !files.is_empty();
                        let more = !files.is_empty();
                        self.files.extend(files);
                        if more {
                            return Ok(true);
                        }
                        continue;
                    }
                    None => {
                        let (pattern, found, left_out) = (pattern.clone(), *found, glob.left_out());
                        self.current = None;
                        self.left_out |= left_out;
                        // what a directory left out has is not known, so the pattern may find files
                        if !found && !left_out && !self.allow_empty {
                            return Err(no_files(&pattern));
                        }
                    }
                }
            }
            let Some((pattern, literal)) = self.patterns.pop_front() else {
                return Ok(false);
            };
            // a remote glob is listed as the files are asked for; anything else is found at once, a directory
            // included
            if !literal
                && pintaildb_common::file_system::is_remote(&pattern)
                && pintaildb_common::file_system::has_glob(&pattern)
            {
                let mut glob = crate::execution::file_system::try_glob_files(&pattern)?;
                if let Some(pruned) = self.wanted.as_ref().and_then(|wanted| glob.pruned(wanted)) {
                    glob = pruned;
                }
                self.current = Some((pattern, glob, false));
                continue;
            }
            let found = crate::execution::file_system::expand_file(&pattern, literal, self.extension)?;
            if found.is_empty() {
                if !self.allow_empty {
                    return Err(no_files(&pattern));
                }
                continue;
            }
            self.files.extend(found);
            return Ok(true);
        }
    }
}

fn no_files(pattern: &str) -> pintaildb_common::Error {
    pintaildb_common::Error::new(
        pintaildb_common::ErrorKind::Io,
        format!("No files found that match the pattern \"{pattern}\""),
    )
}

/// What a plan fragment writes of a [`FileList`]: the files found so far and the patterns still to list, which the
/// reader lists as it is asked, as this list would have.
#[derive(serde::Serialize, serde::Deserialize)]
struct FileListForm {
    given: Vec<(String, bool)>,
    files: Vec<String>,
    patterns: Vec<(String, bool)>,
    extension: String,
    allow_empty: bool,
    partitions: Option<HivePartitions>,
}

impl serde::Serialize for FileList {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        let form = {
            let state = self.0.lock();
            // a glob listed part way has a listing that can't be written; a list that failed fails when it is asked
            if state.current.is_some() || state.failed.is_some() || (state.wanted.is_some() && !state.done()) {
                return Err(crate::planner::fragment::failed(format!(
                    "{} a file list in the middle of listing",
                    crate::planner::fragment::UNSUPPORTED
                )));
            }
            FileListForm {
                given: state.given.clone(),
                files: state.files.clone(),
                patterns: state.patterns.iter().cloned().collect(),
                extension: state.extension.to_string(),
                allow_empty: state.allow_empty,
                partitions: state.partitions.clone(),
            }
        };
        form.serialize(s)
    }
}

impl<'de> serde::Deserialize<'de> for FileList {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let form = FileListForm::deserialize(d)?;
        let extension = match form.extension.as_str() {
            "" => "",
            "parquet" => "parquet",
            "csv" => "csv",
            "json" => "json",
            other => {
                return Err(crate::planner::fragment::failed_read(format!(
                    "a file list for files of the extension {other}"
                )));
            }
        };
        Ok(Self::with_state(FileListState {
            given: form.given,
            files: form.files,
            patterns: form.patterns.into(),
            current: None,
            extension,
            allow_empty: form.allow_empty,
            partitions: form.partitions,
            wanted: None,
            left_out: false,
            failed: None,
        }))
    }
}

impl Default for FileList {
    /// No file.
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

impl FileList {
    /// What the list was made of, as given: the patterns, or the files of a list given as such.
    pub fn given_paths(&self) -> Vec<String> {
        let state = self.0.lock();
        if state.given.is_empty() {
            state.files.clone()
        } else {
            state.given.iter().map(|(path, _)| path.clone()).collect()
        }
    }

    /// The files given, all known.
    pub fn new(files: Vec<String>) -> Self {
        Self::with_state(FileListState {
            given: Vec::new(),
            files,
            patterns: Default::default(),
            current: None,
            extension: "",
            allow_empty: true,
            partitions: None,
            wanted: None,
            left_out: false,
            failed: None,
        })
    }

    /// The files of `patterns`, in turn, found as they are asked for; a pattern that finds none is an error unless
    /// `allow_empty`.
    pub fn lazy(patterns: Vec<(String, bool)>, extension: &'static str, allow_empty: bool) -> Self {
        Self::with_state(FileListState {
            given: patterns.clone(),
            files: Vec::new(),
            patterns: patterns.into(),
            current: None,
            extension,
            allow_empty,
            partitions: None,
            wanted: None,
            left_out: false,
            failed: None,
        })
    }

    fn with_state(state: FileListState) -> Self {
        Self(std::sync::Arc::new(parking_lot::Mutex::new(state)))
    }

    /// `GetFile`: file `i`, listing as far as it takes; none past the last.
    pub fn get(&self, i: usize) -> Result<Option<String>> {
        let mut state = self.0.lock();
        while state.files.len() <= i {
            if !state.expand()? {
                return Ok(None);
            }
        }
        Ok(Some(state.files[i].clone()))
    }

    /// `GetFirstFile`.
    pub fn first(&self) -> Result<Option<String>> {
        self.get(0)
    }

    /// File `i`, which was found already: one the bind or the scan asked for.
    pub fn path(&self, i: usize) -> String {
        self.found(i).expect("a file of the list that was asked for")
    }

    /// File `i` if it was found already (`FETCH_IF_AVAILABLE`), without listing more.
    pub fn found(&self, i: usize) -> Option<String> {
        self.0.lock().files.get(i).cloned()
    }

    /// `GetFileCount(min_exact_count)`: how many files there are, once at least `at_least` are found or all are,
    /// and whether that is all of them.
    pub fn count(&self, at_least: usize) -> Result<(usize, bool)> {
        let mut state = self.0.lock();
        while state.files.len() < at_least && !state.done() {
            state.expand()?;
        }
        Ok((state.files.len(), state.done()))
    }

    /// `GetAllFiles`: every file, listing the rest.
    pub fn all(&self) -> Result<Vec<String>> {
        let mut state = self.0.lock();
        while state.expand()? {}
        Ok(state.files.clone())
    }

    /// Every file has to have `partitions`: the error of one found already that doesn't, or, of those still to find,
    /// of the ask that finds it.
    pub fn expect_partitions(&self, partitions: HivePartitions) -> Result<()> {
        let mut state = self.0.lock();
        state.files.iter().try_for_each(|path| partitions.check(path))?;
        state.partitions = Some(partitions);
        Ok(())
    }

    /// The files of this list without those of the directories `wanted` is false for, which are then not listed where
    /// that is possible: the rest is listed on its own, and this list, which other scans may share, stays as it is.
    /// Files of such directories may still be among them. `None` if no listing is left to do.
    pub fn pruned(&self, wanted: pintaildb_common::file_system::DirectoryFilter) -> Option<Self> {
        if !self.listing() {
            return None;
        }
        let state = self.0.lock();
        if state.failed.is_some() {
            return None;
        }
        let current = match &state.current {
            Some((pattern, glob, found)) => Some((pattern.clone(), glob.pruned(&wanted)?, *found)),
            None => None,
        };
        Some(Self::with_state(FileListState {
            given: state.given.clone(),
            files: state.files.clone(),
            patterns: state.patterns.clone(),
            current,
            extension: state.extension,
            allow_empty: state.allow_empty,
            partitions: state.partitions.clone(),
            wanted: Some(wanted),
            left_out: state.left_out,
            failed: None,
        }))
    }

    /// Of the files found, a list of those `keep` says.
    pub fn keep(&self, keep: &[bool]) -> Self {
        let mut keep = keep.iter();
        let mut files = self.known();
        files.retain(|_| keep.next().copied().unwrap_or(true));
        let kept = Self::new(files);
        kept.0.lock().left_out = self.left_out();
        kept
    }

    /// Whether directories were left out of the listing ([`FileList::pruned`]), so that how many files there are
    /// without the filters is not known.
    pub fn left_out(&self) -> bool {
        self.0.lock().left_out
    }

    /// `UnionByName::ReadUnionData`: what `read` gives for each file after the first, in their order, on up to
    /// `threads` threads. They read the files found while one of them lists more, where C++ lists them all first.
    /// The error is the listing's if it has one, else that of the first file that failed.
    pub fn read_after_first<T: Send>(&self, threads: usize, read: impl Fn(&str) -> Result<T> + Sync) -> Result<Vec<T>> {
        let (found, all) = self.count(2)?;
        if found < 2 {
            return Ok(Vec::new());
        }
        let threads = if all { threads.min(found - 1) } else { threads };
        let logger = crate::logging::current_file_logger();
        let cache = crate::storage::external_file_cache::current();
        let delay = u64::try_from(super::file_system::local_delay().as_millis()).unwrap_or(u64::MAX);
        let result = super::workers::until(threads, |at| {
            let run = || self.get(at + 1)?.map(|path| read(&path)).transpose();
            let run = || match &logger {
                Some(logger) => crate::logging::with_file_logging(logger, run),
                None => run(),
            };
            super::file_system::with_local_delay(delay, || match &cache {
                Some(cache) => crate::storage::external_file_cache::with_cache(cache.clone(), run),
                None => run(),
            })
        });
        if result.is_err() {
            self.all()?;
        }
        result
    }

    /// Whether there is no file (`NO_FILES`), listing until one is found. A list that fails to list is not empty:
    /// its scan reports why.
    pub fn is_empty(&self) -> bool {
        matches!(self.first(), Ok(None))
    }

    /// The one file, if there is exactly one (`SINGLE_FILE`), listing no further than a second.
    pub fn single(&self) -> Option<String> {
        match self.count(2) {
            Ok((1, true)) => self.found(0),
            _ => None,
        }
    }

    /// The files found so far, without listing more.
    pub fn known(&self) -> Vec<String> {
        self.0.lock().files.clone()
    }

    /// The files found so far and the patterns of those still to find, without listing more.
    pub fn paths(&self) -> Vec<String> {
        let state = self.0.lock();
        let patterns = state.patterns.iter().map(|(pattern, _)| pattern);
        let current = state.current.iter().map(|(pattern, ..)| pattern);
        state.files.iter().chain(current).chain(patterns).cloned().collect()
    }

    /// Whether finding the rest of the files lists a remote glob, a page at a time; the rest is found at once.
    pub fn listing(&self) -> bool {
        let state = self.0.lock();
        state.current.is_some()
            || state.patterns.iter().any(|(pattern, literal)| {
                !literal
                    && pintaildb_common::file_system::is_remote(pattern)
                    && pintaildb_common::file_system::has_glob(pattern)
            })
    }

    /// Whether every file is found.
    pub fn expanded(&self) -> bool {
        self.0.lock().done()
    }

    /// Whether this is the very list `other` is, not a copy of the same files.
    pub fn same(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}
