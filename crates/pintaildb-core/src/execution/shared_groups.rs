//! The groups of an aggregate of many of them in tables that its threads share, a [`KeyTable`] for each partition of
//! their hashes. Where each thread has a table of its own, every one of them comes to have most of the groups, too many
//! for the caches, and the merge then puts as many together again. Here a thread only puts its rows apart by partition;
//! once a partition has enough of them waiting, the thread that brought the last adds them all to its table, which is
//! small enough for the caches. There is nothing to merge, and each group is in memory once.

use crate::function::aggregates::StateList;
use crate::function::slot_rows::{KeyTable, Keys, RowBlock, RowValues};
use parking_lot::Mutex;
use pintaildb_common::vector::{DataChunk, Vector};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// How many partitions there are: of a million groups, each then has a table of some 100 KB for each 8 bytes of state.
pub(super) const PARTITIONS: usize = 256;

/// How many rows of a partition a thread collects before they wait for the table, which keeps the threads from its
/// lock and the rows of a thread for all partitions in the caches.
const BLOCK_ROWS: usize = 256;

/// How many blocks of a partition wait for the thread that adds them: a table goes from the caches of one core to
/// those of another each time, which a few rows are not worth.
const WAITING_BLOCKS: usize = 64;

/// How many bytes of texts a thread has for a partition before its rows wait for the table, however few they are, and
/// how many wait before they are added: long texts would take any amount of memory until the rows are enough.
const BLOCK_BYTES: usize = 16 << 10;
const WAITING_BYTES: usize = 512 << 10;

#[derive(Debug)]
pub(super) struct SharedGroups {
    partitions: Vec<Partition>,
    /// what the rows that wait and the tables take
    pub bytes: AtomicUsize,
    /// what of that was taken from the memory limit
    pub reserved: Mutex<usize>,
    /// whether threads are to look up the groups of their next rows themselves, as there is no more memory
    pub closed: AtomicBool,
}

#[derive(Debug)]
struct Partition {
    waiting: Mutex<Waiting>,
    table: Mutex<KeyTable>,
}

#[derive(Debug, Default)]
struct Waiting {
    blocks: Vec<RowBlock>,
    /// what their texts take
    bytes: usize,
}

/// The rows of one thread on their way to [`SharedGroups`].
#[derive(Debug)]
pub(super) struct SharedRows {
    /// `BLOCK_ROWS` rows of `width` words for each partition
    words: Vec<u64>,
    /// the rows each partition has there
    lens: Vec<u32>,
    width: usize,
    /// whether the rows have a word for their NULLs, from the first chunk with one on
    nulls: bool,
    /// the bytes of the texts in the keys each partition has there
    bytes: Vec<Vec<u8>>,
    values: RowValues,
    keys: Keys,
    /// the partition and the place in `words` of the rows being added
    places: Vec<u32>,
}

impl SharedGroups {
    /// Tables like `table`.
    pub fn new(table: KeyTable) -> Self {
        let bytes = table.bytes() * PARTITIONS;
        let partition = |table| Partition {
            waiting: Mutex::default(),
            table: Mutex::new(table),
        };
        let mut partitions: Vec<Partition> = (1..PARTITIONS).map(|_| partition(table.empty_like())).collect();
        partitions.push(partition(table));
        Self {
            partitions,
            bytes: AtomicUsize::new(bytes),
            reserved: Mutex::new(bytes),
            closed: AtomicBool::new(false),
        }
    }

    /// What the rows on their way take at most, of `values` values each, with those `threads` threads have.
    pub fn waiting_bytes(table: &KeyTable, values: usize, threads: usize) -> usize {
        // (texts of 32 bytes, if any: more take no more than the bounds for them)
        let texts = if table.shape().texts() { 4 } else { 0 };
        let block = BLOCK_ROWS * (table.shape().words() + texts + values + 1) * std::mem::size_of::<u64>();
        block * PARTITIONS * (WAITING_BLOCKS + threads)
    }

    pub fn start_rows(&self) -> SharedRows {
        let table = self.partitions[0].table.lock();
        let (values, keys) = (table.row_values(), Keys::new(table.shape()));
        let width = table.shape().words() + values.width();
        SharedRows {
            words: vec![0; PARTITIONS * BLOCK_ROWS * width],
            lens: vec![0; PARTITIONS],
            width,
            nulls: false,
            bytes: vec![Vec::new(); PARTITIONS],
            values,
            keys,
            places: Vec::new(),
        }
    }

    /// Adds `count` rows with the keys `keys` and the values `inputs` by aggregate. False, with nothing done, for a
    /// chunk that has to be looked up another way.
    pub fn add<'a>(
        &self,
        rows: &mut SharedRows,
        keys: impl Iterator<Item = &'a Vector>,
        inputs: impl Iterator<Item = Option<&'a Vector>>,
        count: usize,
    ) -> bool {
        rows.keys.clear();
        if !rows.keys.read(keys, count) {
            return false;
        }
        if !rows.values.read(inputs, count) {
            return false;
        }
        if rows.values.has_nulls() && !rows.nulls {
            self.flush(rows);
            rows.nulls = true;
            rows.width += 1;
            rows.words = vec![0; PARTITIONS * BLOCK_ROWS * rows.width];
        }
        let mut start = 0;
        while start < count {
            start = self.add_until_full(rows, start, count);
        }
        true
    }

    /// Adds rows `start..count` up to the first that fills a block, which then waits for its table: the next row.
    fn add_until_full(&self, rows: &mut SharedRows, start: usize, count: usize) -> usize {
        rows.places.clear();
        let mut full = None;
        for row in start..count {
            let partition = partition_of(rows.keys.hash(row));
            let len = &mut rows.lens[partition];
            rows.places.push((partition * BLOCK_ROWS) as u32 + *len);
            *len += 1;
            if *len as usize == BLOCK_ROWS {
                full = Some(partition);
                break;
            }
        }
        let end = start + rows.places.len();
        let width = rows.width;
        let columns = rows.keys.columns().chain(rows.values.columns());
        for (column, values) in columns.enumerate() {
            for (&place, &value) in rows.places.iter().zip(&values[start..end]) {
                rows.words[place as usize * width + column] = value;
            }
        }
        if rows.nulls {
            for (&place, row) in rows.places.iter().zip(start..end) {
                rows.words[place as usize * width + width - 1] = rows.values.null_bits(row);
            }
        }
        if !rows.keys.bytes().is_empty() {
            let shape = rows.keys.shape();
            for &place in &rows.places {
                let key = &mut rows.words[place as usize * width..][..shape.words()];
                let bytes = &mut rows.bytes[place as usize / BLOCK_ROWS];
                shape.move_texts(key, rows.keys.bytes(), bytes);
            }
        }
        if let Some(partition) = full {
            self.flush_partition(rows, partition);
        }
        if !rows.keys.bytes().is_empty() {
            for at in 0..rows.places.len() {
                let partition = rows.places[at] as usize / BLOCK_ROWS;
                if rows.bytes[partition].len() >= BLOCK_BYTES {
                    self.flush_partition(rows, partition);
                }
            }
        }
        end
    }

    /// Gives what a thread has of `partition` to those that wait, and adds those once they are many.
    fn flush_partition(&self, rows: &mut SharedRows, partition: usize) {
        let len = std::mem::take(&mut rows.lens[partition]) as usize;
        if len == 0 {
            return;
        }
        let start = partition * BLOCK_ROWS * rows.width;
        let block = RowBlock {
            words: rows.words[start..start + len * rows.width].to_vec(),
            nulls: rows.nulls,
            bytes: rows.bytes[partition].as_slice().to_vec(),
        };
        // (as much room as it took stays for the next ones, but not what a few long texts took)
        rows.bytes[partition].clear();
        rows.bytes[partition].shrink_to(BLOCK_BYTES);
        let waiting = {
            let mut waiting = self.partitions[partition].waiting.lock();
            waiting.bytes += block.bytes.len();
            waiting.blocks.push(block);
            if waiting.blocks.len() < WAITING_BLOCKS && waiting.bytes < WAITING_BYTES {
                return;
            }
            std::mem::take(&mut *waiting)
        };
        self.add_blocks(partition, &waiting.blocks);
    }

    fn add_blocks(&self, partition: usize, blocks: &[RowBlock]) {
        let mut table = self.partitions[partition].table.lock();
        let before = table.bytes();
        for block in blocks {
            table.add(block);
        }
        self.bytes.fetch_add(table.bytes() - before, Ordering::Relaxed);
    }

    /// Gives all that a thread has to those that wait.
    pub fn flush(&self, rows: &mut SharedRows) {
        for partition in 0..PARTITIONS {
            self.flush_partition(rows, partition);
        }
    }

    /// Puts groups in that a thread looked up itself, their values in `chunks` and their states, by aggregate, in
    /// `lists`. False, with nothing done, if they can't be here.
    pub fn absorb(&self, chunks: &[DataChunk], lists: &[StateList]) -> bool {
        let mut keys = {
            let table = self.partitions[0].table.lock();
            if !table.takes(lists) {
                return false;
            }
            Keys::new(table.shape())
        };
        for chunk in chunks {
            if !keys.read(
                (0..chunk.column_count()).map(|column| chunk.column(column)),
                chunk.len(),
            ) {
                return false;
            }
        }
        let mut groups = vec![Vec::new(); PARTITIONS];
        for group in 0..keys.len() {
            groups[partition_of(keys.hash(group))].push(group as u32);
        }
        for (partition, groups) in self.partitions.iter().zip(groups) {
            if !groups.is_empty() {
                let mut table = partition.table.lock();
                let before = table.bytes();
                table.absorb(&keys, lists, &groups);
                self.bytes.fetch_add(table.bytes() - before, Ordering::Relaxed);
            }
        }
        true
    }

    /// The table of each partition, once no thread adds rows any more but those that wait are still to be added.
    pub fn into_partitions(self) -> impl Iterator<Item = FinishedPartition> {
        self.partitions.into_iter().map(|partition| FinishedPartition {
            waiting: partition.waiting.into_inner().blocks,
            table: partition.table.into_inner(),
        })
    }
}

/// A partition whose table is still to get the rows that wait for it.
pub(super) struct FinishedPartition {
    waiting: Vec<RowBlock>,
    table: KeyTable,
}

impl FinishedPartition {
    pub fn into_table(self) -> KeyTable {
        let mut table = self.table;
        for block in self.waiting {
            table.add(&block);
        }
        table
    }
}

/// The high bits of a hash, which [`KeyTable`] doesn't look at.
fn partition_of(hash: u64) -> usize {
    (hash >> (64 - PARTITIONS.trailing_zeros())) as usize
}
