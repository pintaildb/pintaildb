// Ported from cpp-baseline/src/execution/operator/persistent/physical_copy_to_file.cpp and
// physical_batch_copy_to_file.cpp, of what FORMAT PARQUET takes @ rust-port-baseline
//
//! `COPY ... TO` a Parquet file, or files. The rows are put in the order one thread would give them and cut into row
//! groups. Any thread then encodes a row group, which is most of the work, and the files get the row groups in the order
//! they were cut, also those of different files: which files are open, and so when one is closed to stay under the limit of
//! open files, depends on it. So the files come out the same whatever the number of threads.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use parking_lot::{Condvar, Mutex};
use pintaildb_common::types::{Interval, LogicalType, PhysicalType, StringT};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::{DataChunk, SelectionVector, StringCopy, Vector};
use pintaildb_common::{Result, STANDARD_VECTOR_SIZE};

use super::copy_batch::{BatchLimits, RowSizer, plan_batches};
use super::morsel_order::MorselOrder;
use super::parquet::{
    LAST_DIRECTORIES, OutputFiles, ParquetWriteOptions, Partitioning, WrittenFile, WrittenFiles, append_rows,
};
use super::parquet_writer::{BloomMemory, EncodedRowGroup, Layout, ParquetFileWriter, RowGroupRows};
use super::physical::{LocalSinkState, PhysicalOperator, SourceState};
use super::{interrupt, temporary, workers};

/// Chunks of fewer rows than this are copied together while they wait, as a few rows may keep the buffers of many alive.
const SMALL_CHUNK: usize = STANDARD_VECTOR_SIZE / 2;

/// The rows of a morsel a thread keeps as they came before it copies them to their partitions.
const GATHER_ROWS: usize = 256 * 1024;

/// `PhysicalCopyToFile` with FORMAT PARQUET.
pub struct PhysicalCopyToParquet {
    types: Vec<LogicalType>,
    options: ParquetWriteOptions,
    children: Vec<Box<dyn PhysicalOperator>>,
    path: String,
    names: Vec<String>,
    /// the columns that go in a file, by their position in the rows
    columns: Vec<usize>,
    /// how the columns are stored, once a file or a row group needs it
    layout: Mutex<Option<Arc<Layout>>>,
    /// by the directory of a partition, or `""` without partitions
    files: Mutex<OutputFiles<ParquetFileWriter>>,
    /// whether the first file is open
    opened: AtomicBool,
    rows: AtomicU64,
    /// with RETURN_STATS: the files written, and the partition values of the files being written by path
    written: Mutex<WrittenFiles>,
    incoming: Mutex<Incoming>,
    /// the row groups cut and not encoded yet
    row_groups: Mutex<CutRowGroups>,
    /// the order the row groups are written in; not locked while one is written
    order: Mutex<WriteOrder>,
    /// told when row groups left `order`
    room: Condvar,
    /// the logger of the statement the copy runs in
    logger: Option<Arc<crate::logging::LogTarget>>,
}

/// The rows that came and are in no row group yet.
#[derive(Default)]
struct Incoming {
    /// the rows of morsels that wait for those before them
    morsels: MorselOrder<MorselRows>,
    /// by the directory of a partition, or `""` without partitions
    targets: HashMap<String, Buffer>,
    /// the directories, in the order their first rows came
    order: Vec<String>,
    /// with PER_THREAD_OUTPUT, the chunks that came so far: they go to the files in turn
    chunks: usize,
}

/// The rows a thread has of a morsel.
#[derive(Default)]
struct MorselRows {
    /// without partitions, the chunks as they came
    chunks: Vec<DataChunk>,
    /// the rows of each partition, in the order they came
    partitions: Vec<(String, DataChunk)>,
}

/// Rows of a chunk, by the chunk's position.
type RowsOfChunk = (usize, Vec<u32>);

/// What a thread keeps of the morsel it is on.
#[derive(Default)]
struct LocalRows {
    morsel: MorselRows,
    /// the chunks whose rows are not among those of their partitions yet
    chunks: Vec<DataChunk>,
    /// the rows of `chunks` by directory, in the order the directories came: which of which chunk
    groups: Vec<(String, Vec<RowsOfChunk>)>,
    by_directory: HashMap<String, usize>,
    rows: usize,
}

/// The rows of a target that wait for enough of them.
struct Buffer {
    target: Arc<Target>,
    pieces: Vec<DataChunk>,
    /// whether the last of `pieces` is a chunk of the buffer's own, which takes more rows
    open: bool,
    rows: usize,
    /// about what they take in memory, where the row groups are limited by that
    bytes: usize,
}

impl Buffer {
    fn new(directory: &str) -> Self {
        Self {
            target: Arc::new(Target {
                directory: directory.to_string(),
                bloom_memory: Arc::default(),
            }),
            pieces: Vec::new(),
            open: false,
            rows: 0,
            bytes: 0,
        }
    }

    fn push(&mut self, piece: DataChunk) {
        // the chunk that was filled until now gets no more rows: one that is mostly room is copied to its size
        if self.open
            && let Some(last) = self.pieces.last_mut()
            && last.len() < last.capacity() / 2
        {
            *last = compacted(last);
        }
        self.rows += piece.len();
        self.pieces.push(piece);
        self.open = false;
    }

    /// Adds `rows` of `chunk` to chunks of the buffer's own.
    fn copy(&mut self, chunk: &DataChunk, rows: &[u32]) {
        if !self.open {
            self.pieces.push(DataChunk::new(&chunk.types()));
            self.open = true;
        }
        self.rows += rows.len();
        append_rows(&mut self.pieces, chunk, rows);
    }
}

/// With PER_THREAD_OUTPUT, the key of the file of thread `thread`: the first is that of the one file without it,
/// which is opened before the rows come.
pub(super) fn per_thread_key(thread: usize) -> String {
    if thread == 0 {
        String::new()
    } else {
        format!("#{thread}")
    }
}

/// A copy of `chunk` that has room for its rows only.
fn compacted(chunk: &DataChunk) -> DataChunk {
    let count = chunk.len();
    let mut copy = DataChunk::with_capacity(&chunk.types(), count);
    for (target, source) in copy.columns_mut().iter_mut().zip(chunk.columns()) {
        target.copy_range_from(source, 0, count, 0, StringCopy::Deep);
    }
    copy.set_len(count);
    copy
}

/// Where row groups go, one after another: the files of a directory.
struct Target {
    directory: String,
    bloom_memory: Arc<BloomMemory>,
}

#[derive(Default)]
struct CutRowGroups {
    waiting: VecDeque<CutRowGroup>,
    /// the row groups cut so far
    cut: usize,
}

#[derive(Default)]
struct WriteOrder {
    /// the row group that is written next
    next: usize,
    /// those encoded before it was its turn
    ready: BTreeMap<usize, ReadyRowGroup>,
    /// whether a thread is writing
    writing: bool,
    /// a row group could not be written: no others are
    failed: bool,
}

/// The thread that writes the row groups whose turn it is. If it stops before there are none, the copy failed.
struct Writing<'a> {
    copy: &'a PhysicalCopyToParquet,
    done: bool,
}

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        if !self.done {
            let mut order = self.copy.order.lock();
            order.writing = false;
            order.failed = true;
            order.ready.clear();
        }
        self.copy.room.notify_all();
    }
}

/// The rows of a row group, not encoded yet.
struct CutRowGroup {
    target: Arc<Target>,
    /// its place among those of the copy
    sequence: usize,
    /// runs of rows: the chunk, the first row and the count
    pieces: Vec<(DataChunk, usize, usize)>,
    info: RowGroupInfo,
}

struct RowGroupInfo {
    rows: usize,
    bytes: usize,
    /// with RETURN_STATS: the values of the partition
    partition_keys: Option<Vec<(String, String)>>,
    /// the file ends with this row group: that of a sorted run
    ends_file: bool,
}

struct ReadyRowGroup {
    target: Arc<Target>,
    row_group: EncodedRowGroup,
    info: RowGroupInfo,
}

impl std::fmt::Debug for PhysicalCopyToParquet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhysicalCopyToParquet")
            .field("path", &self.path)
            .finish()
    }
}

impl PhysicalCopyToParquet {
    pub fn new(
        types: Vec<LogicalType>,
        path: String,
        names: Vec<String>,
        options: ParquetWriteOptions,
        children: Vec<Box<dyn PhysicalOperator>>,
    ) -> Self {
        let columns = match &options.partitioning {
            Some(partitioning) => partitioning.written_columns(names.len()),
            None => (0..names.len()).collect(),
        };
        Self {
            types,
            options,
            children,
            path,
            names,
            columns,
            layout: Mutex::default(),
            files: Mutex::new(OutputFiles::default()),
            opened: AtomicBool::new(false),
            rows: AtomicU64::new(0),
            written: Mutex::new((Vec::new(), HashMap::new())),
            incoming: Mutex::default(),
            row_groups: Mutex::default(),
            order: Mutex::default(),
            room: Condvar::new(),
            logger: crate::logging::current_file_logger(),
        }
    }

    fn layout(&self) -> Result<Arc<Layout>> {
        let mut layout = self.layout.lock();
        if let Some(layout) = &*layout {
            return Ok(Arc::clone(layout));
        }
        let types = self.children[0].types();
        let names: Vec<String> = self.columns.iter().map(|&c| self.names[c].clone()).collect();
        let types: Vec<LogicalType> = self.columns.iter().map(|&c| types[c].clone()).collect();
        let mut options = self.options.writer.clone();
        options.not_null_columns = self
            .columns
            .iter()
            .map(|&c| self.options.not_null_columns.get(c).copied().unwrap_or(false))
            .collect();
        let new = Arc::new(Layout::new(&names, &types, options)?);
        *layout = Some(Arc::clone(&new));
        Ok(new)
    }

    fn has_variants(&self) -> bool {
        let types = self.children[0].types();
        self.columns
            .iter()
            .any(|&c| types[c].id() == pintaildb_common::types::LogicalTypeId::Variant)
    }

    // Rows into row groups

    /// Adds the rows of `chunk`, which has no partitions, and cuts the row groups they fill (`ParquetWriteSink`): once
    /// the rows reach the row group size, they are all one row group.
    fn add_chunk(&self, incoming: &mut Incoming, chunk: &DataChunk) {
        let size = self.options.writer.row_group_size.max(1);
        let byte_limit = self.options.writer.row_group_size_bytes;
        let rotation = self.options.rotation.as_ref();
        // with a rotation, a file may end at any row group
        let exact = rotation.is_some_and(|r| r.file_size_bytes.is_some() || r.row_groups_per_file.is_some());
        // a file of no row group has its first four bytes, which may be enough
        let each_chunk = rotation.is_some_and(|r| r.file_size_bytes.is_some_and(|limit| limit <= 4));
        // `PER_THREAD_OUTPUT`: a file for each thread, which take the chunks in turn
        let key = match rotation.filter(|r| r.per_thread) {
            Some(_) => {
                let file = incoming.chunks % temporary::current().threads().max(1);
                incoming.chunks += 1;
                per_thread_key(file)
            }
            None => String::new(),
        };
        let buffer = incoming.targets.entry(key.clone()).or_insert_with(|| Buffer::new(&key));
        let mut done = 0;
        while done < chunk.len() {
            let rest = chunk.len() - done;
            let take = if exact { rest.min(size - buffer.rows) } else { rest };
            if byte_limit.is_some() {
                buffer.bytes += self
                    .columns
                    .iter()
                    .map(|&column| estimated_size(chunk.column(column), done, take))
                    .sum::<usize>();
            }
            if take < SMALL_CHUNK {
                let rows: Vec<u32> = (done as u32..(done + take) as u32).collect();
                buffer.copy(chunk, &rows);
            } else if take == chunk.len() {
                buffer.push(chunk.clone());
            } else {
                buffer.push(chunk.range(done, take));
            }
            done += take;
            if buffer.rows >= size || byte_limit.is_some_and(|limit| buffer.bytes >= limit) || each_chunk {
                self.cut_all(buffer);
            }
        }
    }

    /// Cuts a row group of all the rows of `buffer`.
    fn cut_all(&self, buffer: &mut Buffer) {
        let pieces = std::mem::take(&mut buffer.pieces);
        let (rows, bytes) = (std::mem::take(&mut buffer.rows), std::mem::take(&mut buffer.bytes));
        buffer.open = false;
        if rows == 0 {
            return;
        }
        let pieces = pieces
            .into_iter()
            .map(|piece| {
                let rows = piece.len();
                (piece, 0, rows)
            })
            .collect();
        let info = RowGroupInfo {
            rows,
            bytes,
            partition_keys: None,
            ends_file: false,
        };
        self.cut(buffer, pieces, info);
    }

    fn cut(&self, buffer: &Buffer, pieces: Vec<(DataChunk, usize, usize)>, info: RowGroupInfo) {
        let mut row_groups = self.row_groups.lock();
        let sequence = row_groups.cut;
        row_groups.cut += 1;
        row_groups.waiting.push_back(CutRowGroup {
            target: Arc::clone(&buffer.target),
            sequence,
            pieces,
            info,
        });
    }

    /// The rows of `directory` that wait.
    fn partition<'a>(incoming: &'a mut Incoming, directory: &str) -> &'a mut Buffer {
        if !incoming.targets.contains_key(directory) {
            incoming.order.push(directory.to_string());
            incoming.targets.insert(directory.to_string(), Buffer::new(directory));
        }
        incoming.targets.get_mut(directory).expect("just inserted")
    }

    /// Cuts the rows of a partition that wait into row groups once they reach the flush threshold
    /// (`partitioned_write_flush_threshold`), or if `force`.
    fn cut_partition(&self, buffer: &mut Buffer, partitioning: &Partitioning, force: bool) -> Result<()> {
        if buffer.rows == 0 || (!force && buffer.rows < partitioning.flush_threshold.max(1)) {
            return Ok(());
        }
        let limits = BatchLimits {
            rows: Some(self.options.writer.row_group_size.max(1)),
            bytes: self.options.writer.row_group_size_bytes,
        };
        if limits.bytes.is_some() || !partitioning.order.is_empty() {
            return self.cut_planned(buffer, partitioning, limits, force);
        }
        // `PartitionedCopyHashGroup::Plan`: batches end where a vector of the rows does, the first at or past the limit
        let limit = limits.rows.expect("a limit");
        let batch_rows = limit.div_ceil(STANDARD_VECTOR_SIZE) * STANDARD_VECTOR_SIZE;
        let mut pieces = VecDeque::from(std::mem::take(&mut buffer.pieces));
        let mut rows = std::mem::take(&mut buffer.rows);
        let open = std::mem::take(&mut buffer.open);
        // how much of the first piece is in a row group
        let mut start = 0;
        while rows > 0 {
            let take = rows.min(batch_rows);
            // a last batch waits for the rest of its rows, unless it has enough to be flushed: where row groups end then
            // doesn't depend on how many rows came at a time
            if take < batch_rows && !force && take < partitioning.flush_threshold {
                break;
            }
            let mut batch = Vec::new();
            let mut missing = take;
            while missing > 0 {
                let piece = pieces.front().expect("the rows are in the pieces");
                let run = missing.min(piece.len() - start);
                batch.push((piece.clone(), start, run));
                missing -= run;
                start += run;
                if start == piece.len() {
                    pieces.pop_front();
                    start = 0;
                }
            }
            rows -= take;
            let info = self.partition_info(partitioning, &batch, 0)?;
            self.cut(buffer, batch, info);
        }
        if start > 0
            && let Some(first) = pieces.front_mut()
        {
            *first = first.range(start, first.len() - start);
        }
        // (a piece that was split is no longer one that takes rows)
        buffer.open = open && !pieces.is_empty() && !(start > 0 && pieces.len() == 1);
        buffer.rows = rows;
        buffer.pieces = pieces.into();
        Ok(())
    }

    /// [`Self::cut_partition`] where the batches are planned by the size of their rows, or sorted first. A sorted run is
    /// a file of its own.
    fn cut_planned(
        &self,
        buffer: &mut Buffer,
        partitioning: &Partitioning,
        limits: BatchLimits,
        force: bool,
    ) -> Result<()> {
        let mut pieces: Vec<DataChunk> = Vec::new();
        for piece in std::mem::take(&mut buffer.pieces) {
            let full = pieces.last().is_none_or(|last| last.len() == last.capacity());
            if full && piece.len() == STANDARD_VECTOR_SIZE && piece.capacity() == STANDARD_VECTOR_SIZE {
                pieces.push(piece);
            } else {
                append_rows(&mut pieces, &piece, &(0..piece.len() as u32).collect::<Vec<_>>());
            }
        }
        (buffer.rows, buffer.open) = (0, false);
        let ordered = !partitioning.order.is_empty();
        let pieces = partitioning.sorted(pieces)?;
        let types = self.children[0].types();
        let written: Vec<LogicalType> = self.columns.iter().map(|&c| types[c].clone()).collect();
        let batches = plan_batches(&pieces, &self.columns, &RowSizer::new(&written), limits);
        let count = batches.len();
        for (index, batch) in batches.into_iter().enumerate() {
            let last = index + 1 == count;
            if last
                && !force
                && !ordered
                && !limits.reached(batch.rows, batch.bytes)
                && batch.rows < partitioning.flush_threshold
            {
                for (chunk, start, rows) in batch.pieces {
                    buffer.push(pieces[chunk].range(start, rows));
                }
                return Ok(());
            }
            let rows: Vec<(DataChunk, usize, usize)> = batch
                .pieces
                .iter()
                .map(|&(chunk, start, rows)| (pieces[chunk].clone(), start, rows))
                .collect();
            let mut info = self.partition_info(partitioning, &rows, batch.bytes)?;
            info.ends_file = ordered && last;
            self.cut(buffer, rows, info);
        }
        Ok(())
    }

    fn partition_info(
        &self,
        partitioning: &Partitioning,
        pieces: &[(DataChunk, usize, usize)],
        bytes: usize,
    ) -> Result<RowGroupInfo> {
        // an ORDER_BY without PARTITION_BY has no keys
        let keys = (self.options.output.return_stats && !partitioning.columns.is_empty()).then(|| {
            let (chunk, row, _) = &pieces[0];
            partitioning
                .columns
                .iter()
                .map(|&column| {
                    let value = chunk.get_value(column, *row);
                    Ok((self.names[column].clone(), value.try_to_string()?))
                })
                .collect::<Result<Vec<_>>>()
        });
        Ok(RowGroupInfo {
            rows: pieces.iter().map(|(_, _, rows)| rows).sum(),
            bytes,
            partition_keys: keys.transpose()?,
            ends_file: false,
        })
    }

    /// Adds the rows of a morsel, after those of the morsels before it.
    fn add_morsel(&self, incoming: &mut Incoming, morsel: MorselRows) -> Result<()> {
        for chunk in &morsel.chunks {
            self.add_chunk(incoming, chunk);
        }
        if let Some(partitioning) = &self.options.partitioning {
            for (directory, rows) in morsel.partitions {
                let buffer = Self::partition(incoming, &directory);
                if rows.len() < SMALL_CHUNK {
                    buffer.copy(&rows, &(0..rows.len() as u32).collect::<Vec<_>>());
                } else {
                    buffer.push(rows);
                }
                self.cut_partition(buffer, partitioning, false)?;
            }
        }
        Ok(())
    }

    // Row groups into files

    /// Encodes the row groups that are cut, and writes those whose turn it is, until there are none.
    fn run_row_groups(&self) -> Result<()> {
        loop {
            let Some(row_group) = self.row_groups.lock().waiting.pop_front() else {
                return Ok(());
            };
            self.run_row_group(row_group)?;
        }
    }

    /// [`Self::run_row_groups`] on as many threads as the query has.
    fn run_row_groups_on_threads(&self) -> Result<()> {
        let threads = temporary::current().threads().min(self.row_groups.lock().waiting.len());
        if threads < 2 || self.has_variants() {
            return self.run_row_groups();
        }
        let (interrupt, memory) = (interrupt::state(), temporary::current());
        let results = workers::scoped(threads, |_| {
            interrupt::with_state(interrupt.clone(), || {
                temporary::with_memory(Arc::clone(&memory), || {
                    let result = self.run_row_groups();
                    if result.is_err() {
                        // the other threads stop after the row group they are on
                        self.row_groups.lock().waiting.clear();
                    }
                    result
                })
            })
        });
        results.into_iter().collect()
    }

    fn run_row_group(&self, row_group: CutRowGroup) -> Result<()> {
        let CutRowGroup {
            target,
            sequence,
            pieces,
            info,
        } = row_group;
        let rows = RowGroupRows {
            pieces: pieces
                .iter()
                .map(|(chunk, start, rows)| (chunk, *start, *rows))
                .collect(),
            columns: &self.columns,
        };
        let layout = self.layout()?;
        if layout.has_variants() {
            // the first row group of a file says how the others are stored, and one thread writes them all
            return self.write(&target, info, |writer| writer.write_rows(&rows));
        }
        let encoded = layout.encode(&rows, &target.bloom_memory, &mut || match self
            .files
            .lock()
            .open
            .get_mut(&target.directory)
        {
            Some(writer) => writer.flush_blooms(),
            None => Ok(()),
        })?;
        drop(rows);
        drop(pieces);
        let mut order = self.order.lock();
        if order.failed {
            return Ok(());
        }
        order.ready.insert(
            sequence,
            ReadyRowGroup {
                target,
                row_group: encoded,
                info,
            },
        );
        if order.writing {
            // The thread that is writing goes on to this one. Where it is slower than the others encode, they wait for it,
            // so that only so many row groups are in memory.
            let most = 2 * temporary::current().threads().max(1);
            while order.writing && order.ready.len() > most {
                self.room.wait(&mut order);
            }
            return Ok(());
        }
        order.writing = true;
        drop(order);
        let mut writing = Writing {
            copy: self,
            done: false,
        };
        loop {
            let mut order = self.order.lock();
            let next = order.next;
            let Some(ready) = order.ready.remove(&next) else {
                order.writing = false;
                writing.done = true;
                return Ok(());
            };
            order.next += 1;
            drop(order);
            self.room.notify_all();
            self.write(&ready.target, ready.info, |writer| {
                writer.write_row_group(ready.row_group)
            })?;
        }
    }

    /// `PhysicalCopyToFile::FlushBatch`: a row group, which `write` writes, to the file of `target`, which is rotated
    /// once it reaches a limit.
    fn write(
        &self,
        target: &Target,
        info: RowGroupInfo,
        write: impl FnOnce(&mut ParquetFileWriter) -> Result<()>,
    ) -> Result<()> {
        let mut files = self.files.lock();
        if !files.open.contains_key(&target.directory) {
            self.open_file(&mut files, target, info.partition_keys)?;
        }
        let writer = files.open.get_mut(&target.directory).expect("just opened");
        if self.options.partitioning.is_some() {
            let limits = BatchLimits {
                rows: Some(self.options.writer.row_group_size.max(1)),
                bytes: self.options.writer.row_group_size_bytes,
            };
            crate::logging::log_operator(
                self.logger.as_ref(),
                "COPY_TO_FILE",
                "PhysicalCopyToFile",
                "FlushBatch",
                &[
                    ("file", writer.path().to_string()),
                    ("rows", info.rows.to_string()),
                    ("size", info.bytes.to_string()),
                    ("reason", limits.reason(info.rows, info.bytes).name().to_string()),
                ],
            );
        }
        write(writer)?;
        let rotate = self
            .options
            .rotation
            .as_ref()
            .is_some_and(|rotation| rotation.rotate_now(writer.bytes_written(), writer.row_group_count(), true));
        if rotate || info.ends_file {
            let writer = files.open.remove(&target.directory).expect("open");
            self.finish(writer)?;
        }
        Ok(())
    }

    /// `ParquetWriter::Finalize`, keeping what RETURN_STATS returns of the file.
    fn finish(&self, writer: ParquetFileWriter) -> Result<()> {
        let path = writer.path().to_string();
        let finished = writer.finish()?;
        if let Some(stats) = finished.stats {
            let mut written = self.written.lock();
            let partition_keys = written.1.remove(&path);
            written.0.push(WrittenFile {
                path,
                stats,
                partition_keys,
            });
        }
        Ok(())
    }

    /// Opens the next file of `target`, whose partition has the values `partition_keys`.
    fn open_file(
        &self,
        files: &mut OutputFiles<ParquetFileWriter>,
        target: &Target,
        partition_keys: Option<Vec<(String, String)>>,
    ) -> Result<()> {
        let layout = self.layout()?;
        let path = files.next_path(
            &self.path,
            &target.directory,
            self.options.partitioning.as_ref(),
            self.options.rotation.as_ref(),
        )?;
        if let Some(keys) = partition_keys {
            self.written.lock().1.insert(path.clone(), keys);
        }
        let writer = ParquetFileWriter::create(&path, layout, Arc::clone(&target.bloom_memory))?;
        let limit = self.options.partitioning.as_ref().map(|p| p.max_open_files);
        for evicted in files.insert_limited(target.directory.clone(), writer, limit) {
            self.finish(evicted)?;
        }
        Ok(())
    }

    /// Opens the file once there are rows for it, so that a path that can't be written fails before they are read.
    fn open_first(&self) -> Result<()> {
        if self.options.partitioning.is_some() || self.opened.load(Ordering::Acquire) {
            return Ok(());
        }
        let target = {
            let mut incoming = self.incoming.lock();
            let buffer = incoming.targets.entry(String::new()).or_insert_with(|| Buffer::new(""));
            Arc::clone(&buffer.target)
        };
        let mut files = self.files.lock();
        if !self.opened.swap(true, Ordering::AcqRel) {
            self.open_file(&mut files, &target, None)?;
        }
        Ok(())
    }
}

impl LocalRows {
    /// Adds the rows of a chunk to those of their partitions.
    fn add_partitioned(&mut self, groups: Vec<(String, Vec<usize>)>, chunk: &DataChunk) {
        let index = self.chunks.len();
        self.chunks.push(chunk.clone());
        self.rows += chunk.len();
        for (directory, rows) in groups {
            let at = match self.by_directory.get(&directory) {
                Some(at) => *at,
                None => {
                    self.by_directory.insert(directory.clone(), self.groups.len());
                    self.groups.push((directory, Vec::new()));
                    self.groups.len() - 1
                }
            };
            let rows = rows.into_iter().map(|row| row as u32).collect();
            self.groups[at].1.push((index, rows));
        }
    }

    /// Copies the rows of each partition into a chunk of their own.
    fn gather_partitions(&mut self) {
        let chunks = std::mem::take(&mut self.chunks);
        self.by_directory.clear();
        self.rows = 0;
        for (directory, runs) in self.groups.drain(..) {
            let count = runs.iter().map(|(_, rows)| rows.len()).sum();
            let mut gathered = DataChunk::with_capacity(&chunks[0].types(), count);
            let mut at = 0;
            for (chunk, rows) in runs {
                let count = rows.len();
                let sel = SelectionVector::from_vec(rows);
                for (target, source) in gathered.columns_mut().iter_mut().zip(chunks[chunk].columns()) {
                    let mut rows = source.clone();
                    rows.slice(&sel, count);
                    target.copy_range_from(&rows, 0, count, at, StringCopy::Deep);
                }
                at += count;
            }
            gathered.set_len(count);
            self.morsel.partitions.push((directory, gathered));
        }
    }
}

/// About what `count` rows of `vector` take in memory, for `row_group_size_bytes`.
fn estimated_size(vector: &Vector, start: usize, count: usize) -> usize {
    let wide = |bytes: &dyn Fn(usize) -> usize| {
        (start..start + count)
            .map(|row| if vector.is_valid(row) { bytes(row) } else { 8 })
            .sum()
    };
    match vector.physical_type() {
        PhysicalType::Varchar => {
            let unified = vector.to_unified(start + count);
            let strings = unified.data::<StringT>();
            wide(&|row| 16 + strings[unified.sel.get(row)].len())
        }
        PhysicalType::Int128 | PhysicalType::UInt128 | PhysicalType::Interval => wide(&|_| size_of::<Interval>()),
        PhysicalType::List | PhysicalType::Struct | PhysicalType::Array => {
            wide(&|row| estimated_value_size(&vector.get_value(row)))
        }
        _ => 8 * count,
    }
}

fn estimated_value_size(value: &Value) -> usize {
    match value.data() {
        ValueData::Bytes(bytes) => 16 + bytes.len(),
        ValueData::List(items) | ValueData::Struct(items) => 16 + items.iter().map(estimated_value_size).sum::<usize>(),
        ValueData::Int128(_) | ValueData::UInt128(_) | ValueData::Interval(_) => 16,
        _ => 8,
    }
}

impl PhysicalOperator for PhysicalCopyToParquet {
    fn name(&self) -> &'static str {
        "COPY_TO_FILE"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[Box<dyn PhysicalOperator>] {
        &self.children
    }
    fn is_sink(&self) -> bool {
        true
    }
    fn sink(&self, chunk: &DataChunk) -> Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        self.open_first()?;
        match &self.options.partitioning {
            Some(partitioning) => {
                let groups = partitioning.group_rows(&self.path, &self.names, chunk)?;
                let mut incoming = self.incoming.lock();
                for (directory, rows) in groups {
                    let rows: Vec<u32> = rows.into_iter().map(|row| row as u32).collect();
                    let buffer = Self::partition(&mut incoming, &directory);
                    buffer.copy(chunk, &rows);
                    self.cut_partition(buffer, partitioning, false)?;
                }
            }
            None => self.add_chunk(&mut self.incoming.lock(), chunk),
        }
        self.rows.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        // a row group for each thread, so that they all have one to encode
        let cut = self.row_groups.lock().waiting.len();
        if cut > 0 && (cut >= temporary::current().threads() || self.has_variants()) {
            self.run_row_groups_on_threads()?;
        }
        Ok(())
    }
    /// Not of sorted runs, whose files depend on when their rows come, nor of VARIANTs, whose row groups depend on the
    /// first.
    fn parallel_sink(&self) -> bool {
        !self.has_variants() && self.options.partitioning.as_ref().is_none_or(|p| p.order.is_empty())
    }
    fn begin_sink(&self) -> Result<()> {
        if self.options.open_at_start {
            self.open_first()?;
        }
        Ok(())
    }
    fn local_sink_state(&self) -> LocalSinkState {
        self.incoming.lock().morsels.start_thread();
        Box::new(LocalRows::default())
    }
    fn sink_local(&self, local: &mut LocalSinkState, batch: usize, chunk: &DataChunk) -> Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        self.open_first()?;
        self.rows.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        let local: &mut LocalRows = local.downcast_mut().expect("COPY local state");
        if let Some(partitioning) = &self.options.partitioning {
            let groups = partitioning.group_rows(&self.path, &self.names, chunk)?;
            local.add_partitioned(groups, chunk);
            // (more than the row group of a file, so that one doesn't leave a few rows to gather on their own)
            if local.rows >= GATHER_ROWS {
                local.gather_partitions();
            }
            return Ok(());
        }
        local.rows += chunk.len();
        local.morsel.chunks.push(chunk.clone());
        if local.rows >= self.options.writer.row_group_size {
            // a morsel of many row groups: those of the one that is next don't have to wait for the rest of it
            local.rows = 0;
            let mut incoming = self.incoming.lock();
            if incoming.morsels.is_next(batch) {
                self.add_morsel(&mut incoming, std::mem::take(&mut local.morsel))?;
                drop(incoming);
                self.run_row_groups()?;
            }
        }
        Ok(())
    }
    fn batch_done_local(&self, local: &mut LocalSinkState, batch: usize) -> Result<()> {
        let local: &mut LocalRows = local.downcast_mut().expect("COPY local state");
        local.gather_partitions();
        let morsel = std::mem::take(&mut local.morsel);
        {
            let mut incoming = self.incoming.lock();
            for morsel in incoming.morsels.done(batch, morsel) {
                self.add_morsel(&mut incoming, morsel)?;
            }
        }
        // Before this thread reads more rows, so that no more wait than the threads can take. The rows of other morsels may
        // have waited for this one, and the threads that brought them found nothing more to do: they take part.
        self.run_row_groups_on_threads()
    }
    fn combine_local(&self, _local: LocalSinkState) -> Result<()> {
        // `batch_done_local` took the rows of every morsel
        self.incoming.lock().morsels.end_thread();
        self.run_row_groups()
    }
    fn finalize(&self) -> Result<()> {
        {
            let mut incoming = self.incoming.lock();
            for morsel in incoming.morsels.rest() {
                self.add_morsel(&mut incoming, morsel)?;
            }
            match &self.options.partitioning {
                Some(partitioning) => {
                    // a few at a time, whose files are closed before the next ones are opened
                    for directories in std::mem::take(&mut incoming.order).chunks(LAST_DIRECTORIES) {
                        for directory in directories {
                            let mut buffer = incoming.targets.remove(directory).expect("in the order");
                            self.cut_partition(&mut buffer, partitioning, true)?;
                        }
                        self.run_row_groups_on_threads()?;
                        for directory in directories {
                            let writer = self.files.lock().open.remove(directory);
                            writer.map_or(Ok(()), |writer| self.finish(writer))?;
                        }
                    }
                }
                None => {
                    // "" or, with PER_THREAD_OUTPUT, a target for each thread
                    let mut keys: Vec<String> = incoming.targets.keys().cloned().collect();
                    keys.sort();
                    for key in keys {
                        self.cut_all(incoming.targets.get_mut(&key).expect("listed"));
                    }
                }
            }
        }
        self.run_row_groups_on_threads()?;
        let mut files = self.files.lock();
        if files.created == 0 && !self.options.output.write_empty_file {
            return Ok(());
        }
        if files.created == 0 {
            if self.options.partitioning.is_some() {
                super::file_system::create_directory_all(&self.path)?;
                return Ok(());
            }
            self.open_file(&mut files, &Buffer::new("").target, None)?;
        }
        let mut keys: Vec<String> = files.open.keys().cloned().collect();
        keys.sort();
        for key in keys {
            let writer = files.open.remove(&key).expect("listed");
            self.finish(writer)?;
        }
        Ok(())
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(false)
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let done = state.downcast_mut::<bool>().expect("copy state");
        if *done {
            return Ok(None);
        }
        *done = true;
        if self.options.output.return_stats {
            let mut written = self.written.lock();
            written.0.sort_by(|a, b| a.path.cmp(&b.path));
            let chunk = self.options.output.stats_result(&written.0)?;
            return Ok((!chunk.is_empty()).then_some(chunk));
        }
        let files = self.files.lock();
        self.options
            .output
            .result(self.rows.load(Ordering::Relaxed), &files.paths)
            .map(Some)
    }
}
