//! Rows that an operator works on by partition, in files past the memory limit: each file has all rows of its
//! partitions, by a hash of the partition's columns. A row has its place in the input with it, so that a file's rows
//! are read back in the order they came in, whatever threads wrote them.

use super::expression_executor::execute;
use super::temporary::{ChunkQueue, PartitionedSpill, SpillFile, estimated_bytes};
use super::workers;
use crate::planner::expression::BoundExpr;
use pintaildb_common::hash::{hash_bytes, murmur64};
use pintaildb_common::memory_tag::MemoryTag;
use pintaildb_common::sort_key::{OrderModifiers, PARALLEL_SORT_ROWS, SortKeys, SortedRows};
use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::{ChunkRows, DataChunk, Vector};
use pintaildb_common::{Result, STANDARD_VECTOR_SIZE};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// How many files the rows go to: the most, and the fewest, with a small limit and when spilling is forced, as tests do
/// with few rows.
const PARTS: usize = 256;
const FEWEST_PARTS: usize = 16;

/// What is left of the limit for the vector of rows that each file gathers before they are written: one in so many.
const GATHERED_SHARE: usize = 8;

/// How many files those of one file go to where it is too large, and how often that is done.
const SPLIT_PARTS: usize = 16;
const MAX_LEVEL: u32 = 3;

/// How many chunks are split at a time, so that a file gets more than a few rows of them at once.
const SPLIT_CHUNKS: usize = 32;

/// Writes rows to the file of their partition.
#[derive(Debug)]
pub struct RowSpill {
    /// of the rows, then of their place in the input
    types: Vec<LogicalType>,
    partitions: Vec<BoundExpr>,
    level: u32,
    files: PartitionedSpill,
    sizes: Vec<PartSize>,
}

/// The rows of a file, and what they take in memory.
#[derive(Debug, Default)]
struct PartSize {
    rows: AtomicUsize,
    bytes: AtomicUsize,
    /// the hash of a partition in it, and whether there is another
    partition: OnceLock<u64>,
    several: AtomicBool,
}

impl PartSize {
    fn add_partition(&self, hash: u64) {
        if *self.partition.get_or_init(|| hash) != hash {
            self.several.store(true, Ordering::Relaxed);
        }
    }
}

impl RowSpill {
    /// For rows of `types`, by the values of `partitions`, which are the same each time they are computed, within a memory
    /// `limit`.
    pub fn new(types: &[LogicalType], partitions: Vec<BoundExpr>, tag: MemoryTag, limit: usize, forced: bool) -> Self {
        let mut types = types.to_vec();
        types.push(LogicalType::UHUGEINT);
        // from the types alone, not from the rows: how many files there are decides the order of the rows
        let row: usize = types.iter().map(|ty| ty.physical_type().size().max(1)).sum();
        let gathered = limit / GATHERED_SHARE / (row * STANDARD_VECTOR_SIZE);
        let parts = match forced {
            true => FEWEST_PARTS,
            false => (gathered / FEWEST_PARTS * FEWEST_PARTS).clamp(FEWEST_PARTS, PARTS),
        };
        Self::with_parts(types, partitions, tag, 0, parts)
    }

    fn with_parts(
        types: Vec<LogicalType>,
        partitions: Vec<BoundExpr>,
        tag: MemoryTag,
        level: u32,
        parts: usize,
    ) -> Self {
        Self {
            types,
            partitions,
            level,
            files: PartitionedSpill::new(parts, tag),
            sizes: (0..parts).map(|_| PartSize::default()).collect(),
        }
    }

    /// Writes chunks of rows, each with the place of its first in the input: its others follow.
    pub fn write(&self, chunks: impl Iterator<Item = (u128, DataChunk)>) -> Result<()> {
        self.write_placed(chunks.map(|(place, chunk)| {
            let mut places = Vector::new(LogicalType::UHUGEINT, chunk.len().max(1));
            for (row, value) in places.data_mut::<u128>().iter_mut().take(chunk.len()).enumerate() {
                *value = place + row as u128;
            }
            let mut columns = chunk.columns().to_vec();
            columns.push(places);
            Ok(DataChunk::from_columns(columns, chunk.len()))
        }))
    }

    /// [`Self::write`] of chunks whose last column is the place of each row.
    fn write_placed(&self, chunks: impl Iterator<Item = Result<DataChunk>>) -> Result<()> {
        let mut group = Vec::with_capacity(SPLIT_CHUNKS);
        for chunk in chunks {
            let chunk = chunk?;
            if chunk.is_empty() {
                continue;
            }
            group.push(chunk);
            if group.len() == SPLIT_CHUNKS {
                self.split(std::mem::take(&mut group))?;
            }
        }
        self.split(group)
    }

    fn split(&self, chunks: Vec<DataChunk>) -> Result<()> {
        if chunks.is_empty() {
            return Ok(());
        }
        pintaildb_common::interrupt::check()?;
        let mut parts: Vec<Vec<u32>> = vec![Vec::new(); self.sizes.len()];
        for (at, chunk) in chunks.iter().enumerate() {
            let columns = self
                .partitions
                .iter()
                .map(|partition| execute(partition, chunk))
                .collect::<Result<Vec<Vector>>>()?;
            // the keys that the window tells its partitions apart by
            let columns: Vec<(&Vector, OrderModifiers)> = columns
                .iter()
                .map(|column| (column, OrderModifiers::ASC_NULLS_LAST))
                .collect();
            let mut keys = SortKeys::default();
            keys.append(&columns, chunk.len())?;
            for row in 0..chunk.len() {
                let hash = hash_bytes(&keys[row]);
                let part = self.part_of(hash);
                parts[part].push(ChunkRows::id(at, row));
                self.sizes[part].add_partition(hash);
            }
        }
        let rows = ChunkRows::new(chunks, &self.types, false);
        for (part, ids) in parts.iter().enumerate().filter(|(_, ids)| !ids.is_empty()) {
            let size = &self.sizes[part];
            size.rows.fetch_add(ids.len(), Ordering::Relaxed);
            for chunk in rows.gather(ids) {
                // the NULL flags of all of a file's rows are added up at the end: what they round to must not depend on how
                // the rows came here, or files would be split at one time and not at another
                let besides = chunk.len() * size_of::<u128>() + chunk.len() / 8;
                let bytes = estimated_bytes(&chunk).saturating_sub(besides);
                size.bytes.fetch_add(bytes, Ordering::Relaxed);
                self.files.write(part, &chunk)?;
            }
        }
        Ok(())
    }

    /// The file of a partition whose key has `hash`: other bits of it at each level.
    fn part_of(&self, hash: u64) -> usize {
        let mixed = murmur64(hash ^ u64::from(self.level + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        (mixed >> 32) as usize % self.sizes.len()
    }

    /// The files that rows went to.
    pub fn finish(self) -> Result<Vec<SpilledRows>> {
        let files = self.files.take()?;
        let parts = files.into_iter().zip(self.sizes).filter_map(|(file, size)| {
            let rows = size.rows.into_inner();
            Some(SpilledRows {
                file: file?,
                rows,
                bytes: size.bytes.into_inner() + rows / 8,
                level: self.level,
                several: size.several.into_inner(),
            })
        });
        Ok(parts.collect())
    }
}

/// A file with all rows of some partitions.
#[derive(Debug)]
pub struct SpilledRows {
    file: SpillFile,
    rows: usize,
    bytes: usize,
    level: u32,
    /// whether they are of more than one partition
    several: bool,
}

impl SpilledRows {
    pub fn len(&self) -> usize {
        self.rows
    }

    /// What the rows take in memory.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Whether [`Self::split`] may make smaller files of it.
    pub fn can_split(&self) -> bool {
        self.several && self.level < MAX_LEVEL
    }

    /// Whether all rows are of one partition.
    pub fn is_one_partition(&self) -> bool {
        !self.several
    }

    /// The rows as they are in the file, each with its place in the input in a last column.
    pub fn into_placed(self) -> Result<ChunkQueue> {
        self.file.into_queue()
    }

    /// The rows by other bits of the hash of their partition, in more files. If most of them stay together, they are
    /// likely of one partition, and that file is not split again.
    pub fn split(self, types: &[LogicalType], partitions: &[BoundExpr], tag: MemoryTag) -> Result<Vec<Self>> {
        let mut types = types.to_vec();
        types.push(LogicalType::UHUGEINT);
        let spill = RowSpill::with_parts(types, partitions.to_vec(), tag, self.level + 1, SPLIT_PARTS);
        let mut reader = self.file.into_reader()?;
        spill.write_placed(std::iter::from_fn(|| reader.next_chunk().transpose()))?;
        drop(reader);
        let mut parts = spill.finish()?;
        for part in &mut parts {
            if part.rows > self.rows / 4 * 3 {
                part.level = MAX_LEVEL;
            }
        }
        Ok(parts)
    }

    /// The rows, in the order of the input, read by up to `threads` threads.
    pub fn read(self, threads: usize) -> Result<Vec<DataChunk>> {
        let threads = if self.rows >= PARALLEL_SORT_ROWS { threads } else { 1 };
        let queue = self.file.into_queue()?;
        let mut read = workers::until(threads, |_| {
            pintaildb_common::interrupt::check()?;
            let mut chunk = queue.next_chunk()?;
            if let Some((_, chunk)) = &mut chunk {
                chunk.flatten();
            }
            Ok(chunk)
        })?;
        drop(queue);
        read.sort_unstable_by_key(|&(index, _)| index);
        let mut chunks: Vec<DataChunk> = read.into_iter().map(|(_, chunk)| chunk).collect();
        let (mut in_order, mut last) = (true, 0);
        for chunk in &chunks {
            for &place in &chunk.column(chunk.column_count() - 1).data::<u128>()[..chunk.len()] {
                in_order &= last <= place;
                last = place;
            }
        }
        if !in_order {
            let types = chunks[0].types().to_vec();
            let by_place = [(types.len() - 1, OrderModifiers::ASC_NULLS_LAST)];
            let parallel = threads > 1;
            let sort = || SortedRows::new(chunks, &types, &by_place, parallel);
            let sorted = if parallel { workers::install(sort) } else { sort() }?;
            let gathered = workers::parts(threads, sorted.len().div_ceil(WRITTEN_ROWS), |part| {
                let start = part * WRITTEN_ROWS;
                Ok(sorted.gather(start..sorted.len().min(start + WRITTEN_ROWS)))
            })?;
            chunks = gathered.into_iter().flatten().collect();
        }
        let without_place = |chunk: DataChunk| {
            let columns = chunk.columns();
            DataChunk::from_columns(columns[..columns.len() - 1].to_vec(), chunk.len())
        };
        Ok(chunks.into_iter().map(without_place).collect())
    }
}

/// How many rows a thread gathers before it writes them, at most: a group that is split at once.
pub const WRITTEN_ROWS: usize = SPLIT_CHUNKS * STANDARD_VECTOR_SIZE;
