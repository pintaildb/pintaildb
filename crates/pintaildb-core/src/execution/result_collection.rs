// Ported from cpp-baseline/src/common/types/column/column_data_collection.cpp (`ColumnDataAllocatorType::
// BUFFER_MANAGER_ALLOCATOR`) and cpp-baseline/src/execution/operator/helper/physical_result_collector.cpp
// @ rust-port-baseline
//
//! The rows of a materialized result. C++ gathers them in a `ColumnDataCollection` whose blocks belong to the buffer
//! manager (`ChunkFormat::BufferManaged`), which writes blocks to a temporary file when the pool needs room, so a
//! result can be larger than memory. Here the collector keeps chunks in memory while the query's memory lets it
//! ([`OperatorMemory`]) and writes the others to a temporary file ([`StoredFile`]). A chunk in a file is read back
//! when it is asked for, and not kept.

use super::temporary::{OperatorMemory, SpillFile, StoredFile, StoredReader, current, estimated_bytes};
use parking_lot::Mutex;
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::memory_tag::MemoryTag;
use pintaildb_common::types::{LogicalType, PhysicalType, StringT};
use pintaildb_common::value::Value;
use pintaildb_common::vector::{DataChunk, Vector, VectorType};
use pintaildb_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::Arc;

/// A run of a result's rows: in memory, or chunks of a temporary file at their positions, or only counted.
#[derive(Debug)]
enum Segment {
    /// rows in memory, and roughly what they take ([`estimated_bytes`])
    Memory(ColumnDataCollection, usize),
    File {
        file: Arc<StoredFile>,
        /// the position of each chunk and the row it starts at, counted from the segment's first row
        chunks: Vec<(u64, usize)>,
        rows: usize,
    },
    /// rows between the first and the last ones, of a result that keeps only those ([`Ends`]): reading one is an error
    Dropped(usize),
}

/// The error of reading a row that a result of [`Ends`] did not keep.
fn dropped_row() -> Error {
    Error::new(
        ErrorKind::Internal,
        "Attempting to read a row of a result that keeps only its first and last rows",
    )
}

impl Segment {
    fn rows(&self) -> usize {
        match self {
            Segment::Memory(rows, _) => rows.len(),
            Segment::File { rows, .. } | Segment::Dropped(rows) => *rows,
        }
    }

    /// (dropped rows count as a chunk, so that a reader of every chunk meets their error)
    fn chunk_count(&self) -> usize {
        match self {
            Segment::Memory(rows, _) => rows.chunk_count(),
            Segment::File { chunks, .. } => chunks.len(),
            Segment::Dropped(_) => 1,
        }
    }
}

/// The rows of a result, in memory as far as the memory limit let them be and in temporary files past that
/// (`ColumnDataCollection` with `ChunkFormat::BufferManaged`). The files go away with it.
#[derive(Debug)]
pub struct ResultCollection {
    types: Vec<LogicalType>,
    segments: Vec<Segment>,
    /// the first row and the first chunk of each segment
    starts: Vec<(usize, usize)>,
    count: usize,
    chunks: usize,
    /// what reads of single chunks and rows keep between them
    cache: Mutex<ReadCache>,
}

/// The chunk of a file that was read last, by its index, for reads of one row at a time, and a reader of the
/// segment it is in, by the segment's index, which reads the next chunk without a seek.
#[derive(Debug, Default)]
struct ReadCache {
    chunk: Option<(usize, Arc<DataChunk>)>,
    reader: Option<(usize, StoredReader)>,
}

impl From<ColumnDataCollection> for ResultCollection {
    fn from(rows: ColumnDataCollection) -> Self {
        let mut result = Self::new(rows.types().to_vec());
        let bytes = rows.chunks().map(estimated_bytes).sum();
        result.push_memory(rows, bytes);
        result
    }
}

impl ResultCollection {
    pub fn new(types: Vec<LogicalType>) -> Self {
        Self {
            types,
            segments: Vec::new(),
            starts: Vec::new(),
            count: 0,
            chunks: 0,
            cache: Mutex::default(),
        }
    }

    pub fn types(&self) -> &[LogicalType] {
        &self.types
    }

    pub fn column_count(&self) -> usize {
        self.types.len()
    }

    /// Rows in the result (`Count`).
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn chunk_count(&self) -> usize {
        self.chunks
    }

    /// Whether some of the rows are in temporary files.
    pub fn is_offloaded(&self) -> bool {
        self.segments.iter().any(|s| matches!(s, Segment::File { .. }))
    }

    /// Roughly what the rows in memory take ([`estimated_bytes`]), as they were counted when they came in.
    pub fn memory_bytes(&self) -> usize {
        self.segments
            .iter()
            .map(|segment| match segment {
                Segment::Memory(_, bytes) => *bytes,
                Segment::File { .. } | Segment::Dropped(_) => 0,
            })
            .sum()
    }

    fn push(&mut self, segment: Segment) {
        self.starts.push((self.count, self.chunks));
        self.count += segment.rows();
        self.chunks += segment.chunk_count();
        self.segments.push(segment);
    }

    /// Adds rows in memory at the end, which take roughly `bytes`. They join the rows in memory before them when
    /// those end on a full chunk, as their chunks then move over; otherwise they are a segment of their own, as
    /// joining them would copy every row (`ColumnDataCollection::combine`).
    pub fn push_memory(&mut self, rows: ColumnDataCollection, bytes: usize) {
        if rows.is_empty() {
            return;
        }
        assert_eq!(rows.types(), self.types, "appended rows have the wrong types");
        if let Some(Segment::Memory(last, last_bytes)) = self.segments.last_mut()
            && last.len().is_multiple_of(STANDARD_VECTOR_SIZE)
        {
            let before = last.chunk_count();
            self.count += rows.len();
            last.combine(rows);
            *last_bytes += bytes;
            self.chunks += last.chunk_count() - before;
            return;
        }
        self.push(Segment::Memory(rows, bytes));
    }

    /// Adds the chunks of `file` at `positions`, each with its row count, at the end.
    pub fn push_file(&mut self, file: &Arc<StoredFile>, positions: &[(u64, usize)]) {
        let added: usize = positions.iter().map(|&(_, rows)| rows).sum();
        if added == 0 {
            return;
        }
        if let Some(Segment::File {
            file: last,
            chunks,
            rows,
        }) = self.segments.last_mut()
            && Arc::ptr_eq(last, file)
        {
            for &(position, count) in positions {
                chunks.push((position, *rows));
                *rows += count;
            }
            self.count += added;
            self.chunks += positions.len();
            return;
        }
        let mut chunks = Vec::with_capacity(positions.len());
        let mut rows = 0;
        for &(position, count) in positions {
            chunks.push((position, rows));
            rows += count;
        }
        self.push(Segment::File {
            file: file.clone(),
            chunks,
            rows,
        });
    }

    /// Appends the rows of `other`.
    pub fn combine(&mut self, other: ResultCollection) {
        assert_eq!(other.types, self.types, "combined results have different types");
        for segment in other.segments {
            match segment {
                Segment::Memory(rows, bytes) => self.push_memory(rows, bytes),
                Segment::File { file, chunks, rows } => {
                    let positions: Vec<(u64, usize)> = chunks
                        .iter()
                        .enumerate()
                        .map(|(i, &(position, first))| {
                            let next = chunks.get(i + 1).map_or(rows, |&(_, next)| next);
                            (position, next - first)
                        })
                        .collect();
                    self.push_file(&file, &positions);
                }
                dropped @ Segment::Dropped(_) => self.push(dropped),
            }
        }
    }

    /// The segment that holds chunk `index`, and the chunk's index in it.
    fn chunk_segment(&self, index: usize) -> (usize, usize) {
        let segment = self.starts.partition_point(|&(_, first)| first <= index) - 1;
        (segment, index - self.starts[segment].1)
    }

    /// The chunk at `index` (`FetchChunk`): borrowed if it is in memory, read from its file if not.
    pub fn chunk(&self, index: usize) -> Result<Cow<'_, DataChunk>> {
        assert!(
            index < self.chunks,
            "chunk {index} out of range ({} chunks)",
            self.chunks
        );
        let (segment, local) = self.chunk_segment(index);
        match &self.segments[segment] {
            Segment::Memory(rows, _) => Ok(flat_chunk(rows.chunk(local))),
            Segment::File { .. } => Ok(Cow::Owned((*self.read_chunk(index)?).clone())),
            Segment::Dropped(_) => Err(dropped_row()),
        }
    }

    /// The rows of chunk `index`, without reading it.
    pub fn chunk_rows(&self, index: usize) -> usize {
        let (segment, local) = self.chunk_segment(index);
        match &self.segments[segment] {
            Segment::Memory(rows, _) => rows.chunk(local).len(),
            Segment::File { chunks, rows, .. } => {
                chunks.get(local + 1).map_or(*rows, |&(_, next)| next) - chunks[local].1
            }
            Segment::Dropped(rows) => *rows,
        }
    }

    /// Chunk `index`, which is in a file, kept as the one read last.
    fn read_chunk(&self, index: usize) -> Result<Arc<DataChunk>> {
        let mut cache = self.cache.lock();
        if let Some((last, chunk)) = &cache.chunk
            && *last == index
        {
            return Ok(chunk.clone());
        }
        let (segment, local) = self.chunk_segment(index);
        let Segment::File { file, chunks, .. } = &self.segments[segment] else {
            unreachable!("read_chunk of a chunk in memory");
        };
        if cache.reader.as_ref().is_none_or(|(at, _)| *at != segment) {
            cache.reader = Some((segment, file.reader()?));
        }
        let (_, reader) = cache.reader.as_mut().expect("just opened");
        let chunk = Arc::new(file.read_at(reader, chunks[local].0)?);
        cache.chunk = Some((index, chunk.clone()));
        Ok(chunk)
    }

    /// The chunks in order (`Chunks()`), each read from its file when it is in one.
    pub fn chunks(&self) -> ResultChunks<'_> {
        ResultChunks {
            result: self,
            segment: 0,
            local: 0,
            reader: None,
        }
    }

    /// The value at `column` of row `row` (`GetValue`).
    pub fn get_value(&self, column: usize, row: usize) -> Result<Value> {
        assert!(row < self.count, "row {row} out of range ({} rows)", self.count);
        let segment = self.starts.partition_point(|&(first, _)| first <= row) - 1;
        let (first_row, first_chunk) = self.starts[segment];
        let row = row - first_row;
        match &self.segments[segment] {
            Segment::Memory(rows, _) => Ok(rows.get_value(column, row)),
            Segment::File { chunks, .. } => {
                let local = chunks.partition_point(|&(_, first)| first <= row) - 1;
                let chunk = self.read_chunk(first_chunk + local)?;
                Ok(chunk.get_value(column, row - chunks[local].1))
            }
            Segment::Dropped(_) => Err(dropped_row()),
        }
    }

    /// One row as values.
    pub fn row(&self, row: usize) -> Result<Vec<Value>> {
        (0..self.types.len()).map(|c| self.get_value(c, row)).collect()
    }

    /// Lets go of the rows in memory without freeing them, for a process that is about to exit: freeing millions
    /// of chunks one at a time takes seconds that the exit frees at once. The rows in temporary files are kept, so
    /// that the files are still removed when the result is dropped.
    pub fn forget_memory_rows(&mut self) {
        for segment in std::mem::take(&mut self.segments) {
            match segment {
                Segment::Memory(rows, _) => std::mem::forget(rows),
                file @ Segment::File { .. } => self.segments.push(file),
                Segment::Dropped(_) => {}
            }
        }
        // what is left no longer matches the counts: nothing is read from it again
        self.starts.clear();
        self.count = 0;
        self.chunks = 0;
    }

    /// The rows, all in memory: for a result that the caller keeps whole, which the 2 GiB cap of what does not
    /// spill applies to.
    pub fn into_memory(self) -> Result<ColumnDataCollection> {
        if self.segments.iter().any(|s| matches!(s, Segment::Dropped(_))) {
            return Err(dropped_row());
        }
        if !self.is_offloaded() {
            let mut rows = ColumnDataCollection::new(self.types);
            for segment in self.segments {
                if let Segment::Memory(segment, _) = segment {
                    rows.combine(segment);
                }
            }
            rows.flatten();
            return Ok(rows);
        }
        super::physical::check_buffered_rows(&self.types, self.count)?;
        let mut rows = ColumnDataCollection::new(self.types.clone());
        for chunk in self.chunks() {
            rows.append(&*chunk?);
        }
        Ok(rows)
    }
}

/// The chunks of a [`ResultCollection`] in order, with a reader of the file they are in.
pub struct ResultChunks<'a> {
    result: &'a ResultCollection,
    segment: usize,
    local: usize,
    reader: Option<StoredReader>,
}

impl<'a> Iterator for ResultChunks<'a> {
    type Item = Result<Cow<'a, DataChunk>>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let segment = self.result.segments.get(self.segment)?;
            if self.local >= segment.chunk_count() {
                self.segment += 1;
                self.local = 0;
                self.reader = None;
                continue;
            }
            let local = self.local;
            self.local += 1;
            return Some(match segment {
                Segment::Memory(rows, _) => Ok(flat_chunk(rows.chunk(local))),
                Segment::File { file, chunks, .. } => {
                    let reader = match &mut self.reader {
                        Some(reader) => reader,
                        None => match file.reader() {
                            Ok(reader) => self.reader.insert(reader),
                            Err(e) => return Some(Err(e)),
                        },
                    };
                    file.read_at(reader, chunks[local].0).map(Cow::Owned)
                }
                Segment::Dropped(_) => Err(dropped_row()),
            });
        }
    }
}

/// A piece of what a collector gathered for one morsel: rows in memory, or chunks of the gatherer's file.
#[derive(Debug)]
enum Piece {
    /// rows, and roughly what they take
    Memory(ColumnDataCollection, usize),
    /// the position of each chunk in the file and its rows
    File(Vec<(u64, usize)>),
}

/// What a result collector gathers on one thread: the rows of each morsel, in memory while `memory` lets them be
/// and in the gatherer's temporary file past that (`ColumnDataAppendState` of a buffer-managed collection).
#[derive(Debug, Default)]
pub struct Gatherer {
    batches: Vec<(usize, Vec<Piece>)>,
    file: Option<SpillFile>,
    /// by column, the dictionary the last chunk kept in memory selects from, if it was a dictionary vector: the
    /// chunks a scan reads from one dictionary share it, and keep it alive once
    dictionaries: Vec<Option<Vector>>,
}

impl Gatherer {
    /// Adds the rows of `chunk`, of morsel `batch`, in memory if `memory` has room for them, to the file otherwise.
    pub fn append(&mut self, batch: usize, chunk: &DataChunk, memory: &OperatorMemory) -> Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        if self.batches.last().is_none_or(|(last, _)| *last != batch) {
            self.batches.push((batch, Vec::new()));
        }
        // flat vectors hold the strings of their own rows, which the result keeps alive rather than copies, as a
        // buffer-managed collection takes over the blocks a scan made, and so are dictionaries that are not much
        // larger than the rows that select from them, or that the chunk before selected from as well, and constants
        // (a hive partition or the file name of a scan of files); a vector that selects a few rows of a larger one is
        // copied
        let kept = self.kept_bytes(chunk);
        let shared = kept.is_some();
        let bytes = kept.unwrap_or_else(|| estimated_bytes(chunk));
        let pieces = &mut self.batches.last_mut().expect("just pushed").1;
        if memory.try_grow(bytes) {
            if shared {
                self.dictionaries.resize(chunk.column_count(), None);
                for (last, column) in self.dictionaries.iter_mut().zip(chunk.columns()) {
                    *last = column.dictionary().map(|(_, child)| child.clone());
                }
            }
            if !matches!(pieces.last(), Some(Piece::Memory(..))) {
                pieces.push(Piece::Memory(ColumnDataCollection::new(chunk.types().to_vec()), 0));
            }
            let Some(Piece::Memory(rows, held)) = pieces.last_mut() else {
                unreachable!("just pushed");
            };
            if shared {
                rows.append_shared(chunk);
            } else {
                rows.append(chunk);
            }
            *held += bytes;
            return Ok(());
        }
        if self.file.is_none() {
            self.file = Some(current().spill_file(MemoryTag::ColumnData)?);
        }
        let file = self.file.as_mut().expect("just made");
        let position = file.position();
        file.write(chunk)?;
        if !matches!(pieces.last(), Some(Piece::File(_))) {
            pieces.push(Piece::File(Vec::new()));
        }
        let Some(Piece::File(positions)) = pieces.last_mut() else {
            unreachable!("just pushed");
        };
        positions.push((position, chunk.len()));
        Ok(())
    }

    /// What the rows of `chunk` keep alive when the result keeps its vectors as they are, or `None` if it copies
    /// them: their values, and the bytes of every string, short ones too, as a scan's buffer holds them all, where
    /// [`estimated_bytes`] counts only the strings a copy puts in a heap. A dictionary is counted with the first
    /// chunk that selects from it.
    fn kept_bytes(&self, chunk: &DataChunk) -> Option<usize> {
        let count = chunk.len();
        let mut bytes = count / 8;
        for (index, column) in chunk.columns().iter().enumerate() {
            bytes += match column.vector_type() {
                VectorType::Flat => column_bytes(column, count),
                VectorType::Constant
                    if !matches!(
                        column.physical_type(),
                        PhysicalType::List | PhysicalType::Struct | PhysicalType::Array
                    ) =>
                {
                    column_bytes(column, 1)
                }
                VectorType::Dictionary => {
                    let (_, child) = column.dictionary().expect("a dictionary vector");
                    if child.vector_type() != VectorType::Flat
                        || matches!(
                            child.physical_type(),
                            PhysicalType::List | PhysicalType::Struct | PhysicalType::Array
                        )
                    {
                        return None;
                    }
                    let selection = count * std::mem::size_of::<u32>();
                    let last = self.dictionaries.get(index).and_then(Option::as_ref);
                    if last.is_some_and(|last| last.same_values(child)) {
                        selection
                    } else if child.capacity() <= 2 * count {
                        selection + column_bytes(child, child.capacity())
                    } else {
                        return None;
                    }
                }
                _ => return None,
            };
        }
        Some(bytes)
    }

    /// The rows of each morsel, as results.
    pub fn finish(self, types: &[LogicalType]) -> Result<Vec<(usize, ResultCollection)>> {
        let file = self.file.map(SpillFile::into_stored).transpose()?.map(Arc::new);
        Ok(self
            .batches
            .into_iter()
            .map(|(batch, pieces)| {
                let mut result = ResultCollection::new(types.to_vec());
                for piece in pieces {
                    match piece {
                        Piece::Memory(rows, bytes) => result.push_memory(rows, bytes),
                        Piece::File(positions) => {
                            let file = file.as_ref().expect("a piece in a file has the file");
                            result.push_file(file, &positions);
                        }
                    }
                }
                (batch, result)
            })
            .collect())
    }
}

/// What a collector gathers on one thread of a result that keeps only its first and its last `keep` rows, and the
/// count of those between: all that a client needs that shows the two ends of a result. Each thread keeps the first and
/// the last `keep` of its own rows, which are all it can have of those of the result, whatever the others have.
#[derive(Debug)]
pub struct Ends {
    keep: usize,
    runs: Vec<EndsRun>,
}

/// The rows of morsels a thread took in ascending order: no row in the middle of a run is at an end of the result.
#[derive(Debug, Default)]
struct EndsRun {
    /// the morsel of the last rows
    batch: usize,
    count: usize,
    /// the first rows with their morsels, `keep` of them once there are as many
    first: Vec<(usize, DataChunk)>,
    first_rows: usize,
    /// the last chunks with their morsels: no more than it takes to hold `keep` rows
    last: VecDeque<(usize, DataChunk)>,
    last_rows: usize,
}

impl Ends {
    pub fn new(keep: usize) -> Self {
        Self { keep, runs: Vec::new() }
    }

    /// Counts the rows of `chunk`, of morsel `batch`, and keeps those that may be at an end of the result.
    pub fn append(&mut self, batch: usize, chunk: &DataChunk) {
        if chunk.is_empty() {
            return;
        }
        if self.runs.last().is_none_or(|run| batch < run.batch) {
            self.runs.push(EndsRun::default());
        }
        let run = self.runs.last_mut().expect("just pushed");
        run.batch = batch;
        run.count += chunk.len();
        if run.first_rows < self.keep {
            let rows = chunk.len().min(self.keep - run.first_rows);
            run.first.push((batch, chunk.range(0, rows)));
            run.first_rows += rows;
        }
        run.last.push_back((batch, chunk.clone()));
        run.last_rows += chunk.len();
        while let Some((_, oldest)) = run.last.front()
            && run.last_rows - oldest.len() >= self.keep
        {
            run.last_rows -= oldest.len();
            run.last.pop_front();
        }
    }

    /// Adds what another thread gathered.
    pub fn combine(&mut self, other: Ends) {
        self.runs.extend(other.runs);
    }

    /// The result: its first `keep` rows, its last `keep` of the others, and the count of those between. The rows are
    /// copied, so that it keeps none of the chunks they are from.
    pub fn finish(self, types: &[LogicalType]) -> ResultCollection {
        let keep = self.keep;
        let count: usize = self.runs.iter().map(|run| run.count).sum();
        let (mut first, mut last) = (Vec::new(), Vec::new());
        for run in self.runs {
            first.extend(run.first);
            last.extend(run.last);
        }
        // (stable: the chunks of a morsel stay in their order)
        first.sort_by_key(|&(batch, _)| batch);
        last.sort_by_key(|&(batch, _)| batch);

        let mut result = ResultCollection::new(types.to_vec());
        let mut head = ColumnDataCollection::new(types.to_vec());
        for (_, chunk) in &first {
            let rows = chunk.len().min(keep - head.len());
            if rows == 0 {
                break;
            }
            head.append(&chunk.range(0, rows));
        }
        let mut missing = (count - head.len()).min(keep);
        let dropped = count - head.len() - missing;
        let mut tail = Vec::new();
        for (_, chunk) in last.iter().rev() {
            if missing == 0 {
                break;
            }
            let rows = chunk.len().min(missing);
            tail.push(chunk.range(chunk.len() - rows, rows));
            missing -= rows;
        }
        let mut end = ColumnDataCollection::new(types.to_vec());
        for chunk in tail.iter().rev() {
            end.append(chunk);
        }
        result.combine(head.into());
        if dropped > 0 {
            result.push(Segment::Dropped(dropped));
        }
        result.combine(end.into());
        result
    }
}

/// What the first `count` rows of a flat vector keep alive when the result shares its buffers.
fn column_bytes(column: &Vector, count: usize) -> usize {
    match column.physical_type() {
        PhysicalType::Varchar => {
            let strings: usize = column.data::<StringT>().iter().take(count).map(StringT::len).sum();
            count * std::mem::size_of::<StringT>() + strings
        }
        PhysicalType::List | PhysicalType::Struct | PhysicalType::Array => count * 64,
        physical => count * physical.size().max(1),
    }
}

/// `chunk` with its dictionary and constant vectors made flat, for a reader of the result's chunks, which read the
/// values of a flat vector: the strings of a flat copy point into the vector's buffer, which it keeps alive.
fn flat_chunk(chunk: &DataChunk) -> Cow<'_, DataChunk> {
    if chunk
        .columns()
        .iter()
        .all(|column| column.vector_type() == VectorType::Flat)
    {
        return Cow::Borrowed(chunk);
    }
    let mut flat = chunk.clone();
    let count = flat.len();
    for column in flat.columns_mut() {
        column.flatten(count);
    }
    Cow::Owned(flat)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(values: std::ops::Range<i64>) -> DataChunk {
        let mut column = Vector::new(LogicalType::BIGINT, values.clone().count().max(1));
        let count = values.clone().count();
        for (row, value) in values.enumerate() {
            column.set_value(row, &Value::bigint(value)).unwrap();
        }
        DataChunk::from_columns(vec![column], count)
    }

    /// The rows `0..total` in chunks of `chunk_rows`, `batch_chunks` of them a morsel, which `threads` threads take in
    /// turn, the threads combined last to first.
    fn ends(total: i64, chunk_rows: i64, batch_chunks: i64, threads: usize, keep: usize) -> ResultCollection {
        let mut locals: Vec<Ends> = (0..threads).map(|_| Ends::new(keep)).collect();
        let mut start = 0;
        while start < total {
            let batch = (start / chunk_rows / batch_chunks) as usize;
            let end = (start + chunk_rows).min(total);
            locals[batch % threads].append(batch, &chunk(start..end));
            start = end;
        }
        let mut all = Ends::new(keep);
        for local in locals.into_iter().rev() {
            all.combine(local);
        }
        all.finish(&[LogicalType::BIGINT])
    }

    #[test]
    fn ends_are_the_first_and_last_rows() {
        for total in [0, 1, 6, 7, 8, 13, 14, 15, 100, 1000] {
            for chunk_rows in [1, 3, 7, 50] {
                for batch_chunks in [1, 4] {
                    for threads in [1, 3] {
                        let result = ends(total, chunk_rows, batch_chunks, threads, 7);
                        let total = total as usize;
                        assert_eq!(result.len(), total);
                        for row in 0..total {
                            let value = result.get_value(0, row);
                            if row < 7 || row + 7 >= total {
                                assert_eq!(value.unwrap(), Value::bigint(row as i64));
                            } else {
                                assert!(value.is_err(), "row {row} of {total} is kept");
                            }
                        }
                        assert_eq!(result.chunks().any(|chunk| chunk.is_err()), total > 14);
                        assert_eq!(result.into_memory().is_err(), total > 14);
                    }
                }
            }
        }
    }

    #[test]
    fn ends_of_morsels_out_of_order() {
        let mut ends = Ends::new(2);
        ends.append(5, &chunk(50..60));
        ends.append(1, &chunk(10..20));
        ends.append(7, &chunk(70..80));
        ends.append(0, &chunk(0..10));
        let result = ends.finish(&[LogicalType::BIGINT]);
        let value = |row| result.get_value(0, row).unwrap();
        assert_eq!(result.len(), 40);
        assert_eq!([value(0), value(1)], [0, 1].map(Value::bigint));
        assert_eq!([value(38), value(39)], [78, 79].map(Value::bigint));
    }
}
