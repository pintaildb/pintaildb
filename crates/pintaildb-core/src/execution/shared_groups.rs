//! The groups of an aggregate of many of them in tables that its threads share, a [`KeyTable`] for each partition of
//! their hashes. Where each thread has a table of its own, every one of them comes to have most of the groups, too many
//! for the caches, and the merge then puts as many together again. Here a thread only puts its rows apart by partition;
//! once a partition has enough of them waiting, the thread that brought the last adds them all to its table, which is
//! small enough for the caches. There is nothing to merge, and each group is in memory once.

use crate::function::aggregates::StateList;
use crate::function::slot_rows::{KeyShape, KeyTable, Keys, RowBlock, RowValues};
use parking_lot::{Mutex, MutexGuard};
use pintaildb_common::vector::{DataChunk, SelectionVector, Vector};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// How many partitions there are: of a million groups, each then has a table of some 100 KB for each 8 bytes of state.
pub(super) const PARTITIONS: usize = 256;

/// How many rows of a partition a thread collects before they wait for the table, which keeps the threads from its
/// lock and the rows of a thread for all partitions in the caches.
const BLOCK_ROWS: usize = 256;

/// The place of a row that a thread adds to a table of its own.
const NOWHERE: u32 = (PARTITIONS * BLOCK_ROWS) as u32;

/// How many blocks of a partition wait for the thread that adds them: a table goes from the caches of one core to
/// those of another each time, which a few rows are not worth.
const WAITING_BLOCKS: usize = 64;

/// How many bytes of texts a thread has for a partition before its rows wait for the table, however few they are, and
/// how many wait before they are added: long texts would take any amount of memory until the rows are enough.
const BLOCK_BYTES: usize = 16 << 10;
const WAITING_BYTES: usize = 512 << 10;

/// How many blocks of a partition wait where hardly any two rows are of the same group: a table would take several times
/// the memory of its rows, and each row a place in it that is in no cache, so that the rows wait for the end, when a
/// partition's table is made once and given out at once. After this many ([`SharedGroups::later`]), it is seen whether
/// the groups do come again, which the tables then put together.
const LATER_BLOCKS: usize = 1024;

/// From how many rows on, more than it has groups, a table gets those that waited to the end as [`KeyTable::add_packed`]
/// does: it would otherwise grow several times.
const FILLED_AT_ONCE_FROM: usize = 8 * BLOCK_ROWS;

/// Rows that have this many times as many groups go on to wait, as the table would hardly be smaller.
const LATER_ROWS_PER_GROUP: usize = 2;

/// A thread that brings this many full blocks of a partition within as many rows as [`BUSY_WINDOW`] has an own table for
/// it from then on: one group has a large part of the rows, and the threads would wait for the one that adds them. The
/// window is short, as rows may be of another kind later.
const BUSY_BLOCKS: u32 = 16;
const BUSY_WINDOW: usize = 128 * BLOCK_ROWS;

#[derive(Debug)]
pub(super) struct SharedGroups {
    partitions: Vec<Partition>,
    /// which partition the next thread that goes through all of them starts at, so that threads that do so at the same
    /// time don't wait for each other at every one
    turn: AtomicUsize,
    /// what the rows that wait and the tables take
    pub bytes: AtomicUsize,
    /// what of that was taken from the memory limit
    pub reserved: Mutex<usize>,
    /// whether threads are to look up the groups of their next rows themselves, as there is no more memory
    pub closed: AtomicBool,
    /// whether the rows of a partition wait for the end ([`LATER_BLOCKS`]) until its groups are seen to come again
    later: bool,
    /// how many groups a table gets room for once a full batch of rows goes into it
    groups: usize,
}

#[derive(Debug)]
struct Partition {
    waiting: Mutex<Waiting>,
    table: Mutex<KeyTable>,
}

#[derive(Debug)]
struct Waiting {
    blocks: Vec<RowBlock>,
    /// what their texts take
    bytes: usize,
    /// how many blocks wait before they are added
    most: usize,
}

impl Waiting {
    /// How many times as many rows wait as are to.
    fn enough(&self) -> usize {
        let blocks = self.blocks.len() / self.most;
        // (those that wait for the end do so with their texts, however long)
        match self.most > WAITING_BLOCKS {
            true => blocks,
            false => blocks.max(self.bytes / WAITING_BYTES),
        }
    }
}

/// A thread's own table of a partition, and the rows of a chunk that go there.
#[derive(Debug)]
struct OwnTable {
    table: KeyTable,
    rows: Vec<u32>,
}

/// The group that most rows of a thread's own table are of: its rows are told from the others at one look, and add up
/// in its state.
#[derive(Debug)]
struct Dominant {
    sign: Sign,
    partition: usize,
    /// as [`Keys::key`] gives it
    key: Vec<u64>,
    bytes: Vec<u8>,
}

/// What tells the rows of a [`Dominant`] group.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Sign {
    /// the entry of a stored dictionary: its id, and which one
    Entry(u64, u32),
    /// the word of a key of one number
    Number(u64),
}

/// The part of a chunk's rows that the [`Dominant`] group has at least for them to be taken out of it, which goes
/// through the others once more.
const DOMINANT_PART: usize = 4;

/// The rows of one thread on their way to [`SharedGroups`].
#[derive(Debug)]
pub(super) struct SharedRows {
    /// `BLOCK_ROWS` rows of `width` words for each partition, and one for the rows that go elsewhere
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
    /// blocks whose rows this thread added, for its next ones: their memory would otherwise go back to the system and be
    /// asked for again all the time
    spare: Vec<RowBlock>,
    /// the blocks each partition filled in this window, and the rows the window had so far ([`BUSY_BLOCKS`])
    filled: Vec<u32>,
    window: usize,
    /// the thread's own tables, of the partitions that have too many of its rows
    own: Vec<Option<Box<OwnTable>>>,
    /// the partitions that have one
    busy: Vec<usize>,
    dominant: Option<Dominant>,
}

impl SharedRows {
    /// Keeps `blocks`, whose rows were added, for the next rows.
    fn keep_spare(&mut self, blocks: impl IntoIterator<Item = RowBlock>) {
        for mut block in blocks {
            if self.spare.len() < 2 * WAITING_BLOCKS {
                block.words.clear();
                block.bytes.clear();
                // (not the room that a few long texts took)
                block.bytes.shrink_to(BLOCK_BYTES);
                self.spare.push(block);
            }
        }
    }
}

impl SharedGroups {
    /// Tables like `table`, which is small, whose rows wait for the end if `later`: where no group came twice so far, or
    /// so few that there are too many for tables of them all.
    ///
    /// Each is to have about `groups` groups, for which `reserved` bytes were taken from the memory limit in all. That is
    /// how many the rows can be of, not how many come: a filter may leave few rows. So a table gets that room only once a
    /// partition has a full batch of rows, and grows with its groups otherwise. (5 million slots for 100,000 rows of a
    /// filter took ten times as long as the rows.)
    pub fn new(table: KeyTable, later: bool, groups: usize, reserved: usize) -> Self {
        let bytes = table.bytes() * PARTITIONS;
        let partition = |table| Partition {
            waiting: Mutex::new(Waiting {
                blocks: Vec::new(),
                bytes: 0,
                most: if later { LATER_BLOCKS } else { WAITING_BLOCKS },
            }),
            table: Mutex::new(table),
        };
        let mut partitions: Vec<Partition> = (1..PARTITIONS).map(|_| partition(table.empty_like())).collect();
        partitions.push(partition(table));
        Self {
            partitions,
            turn: AtomicUsize::new(0),
            bytes: AtomicUsize::new(bytes),
            reserved: Mutex::new(reserved.max(bytes)),
            closed: AtomicBool::new(false),
            later,
            groups,
        }
    }

    /// Whether rows wait for the end, so that their tables are still to take memory.
    pub fn later(&self) -> bool {
        self.later
    }

    /// What a row with `values` values takes while it waits. (Texts are of 32 bytes, if any: more take no more than the
    /// bounds for them.)
    pub fn row_bytes(table: &KeyTable, values: usize) -> usize {
        let texts = if table.shape().texts() { 4 } else { 0 };
        (table.shape().words() + texts + values) * std::mem::size_of::<u64>()
    }

    /// What the rows on their way take at most, of `values` values each, with those `threads` threads have. Those that
    /// wait for the end are counted as they come ([`Self::bytes`]).
    pub fn waiting_bytes(table: &KeyTable, values: usize, threads: usize, later: bool) -> usize {
        let block = BLOCK_ROWS * Self::row_bytes(table, values + 1);
        // (twice as many wait for a few partitions at a time, and half as many for most)
        block * PARTITIONS * (threads + if later { 0 } else { WAITING_BLOCKS })
    }

    pub fn start_rows(&self) -> SharedRows {
        let table = self.partitions[0].table.lock();
        let (values, keys) = (table.row_values(), Keys::new(table.shape()));
        let width = table.shape().words() + values.width();
        SharedRows {
            words: vec![0; (PARTITIONS * BLOCK_ROWS + 1) * width],
            lens: vec![0; PARTITIONS],
            width,
            nulls: false,
            bytes: vec![Vec::new(); PARTITIONS],
            values,
            keys,
            places: Vec::new(),
            spare: Vec::new(),
            filled: vec![0; PARTITIONS],
            window: 0,
            own: (0..PARTITIONS).map(|_| None).collect(),
            busy: Vec::new(),
            dominant: None,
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
        let mut texts = Vec::new();
        let keys: Vec<&Vector> = keys.collect();
        // the rows of the dominant group and the others, whose texts are then the only ones read
        let mut apart = None;
        if let Some(Dominant {
            sign: Sign::Entry(dictionary, entry),
            ..
        }) = rows.dominant
            && let Some((codes, id)) = entries_of(&keys, count)
            && id == dictionary
        {
            apart = split_rows(codes, entry);
        }
        let mut few;
        let (keys, read) = match &apart {
            Some((_, others)) => {
                few = keys[0].clone();
                few.slice(&SelectionVector::from_vec(others.clone()), others.len());
                (vec![&few], others.len())
            }
            None => (keys, count),
        };
        if !rows.keys.read(keys.iter().copied(), read, &mut texts) {
            return false;
        }
        if !rows.values.read(inputs, count) {
            return false;
        }
        if let Some(Dominant {
            sign: Sign::Number(number),
            ..
        }) = rows.dominant
            && let Some(numbers) = rows.keys.numbers()
        {
            apart = split_rows(numbers, number);
            if let Some((_, others)) = &apart {
                rows.keys.keep(others);
            }
        }
        let all = count;
        let split = apart.is_some();
        let count = match apart {
            Some((of_dominant, others)) => {
                if let Some(Dominant {
                    partition, key, bytes, ..
                }) = &rows.dominant
                    && let Some(own) = &mut rows.own[*partition]
                {
                    let before = own.table.bytes();
                    own.table.add_to_group(key, bytes, &rows.values, &of_dominant);
                    self.bytes.fetch_add(own.table.bytes() - before, Ordering::Relaxed);
                }
                rows.values.keep(&others);
                others.len()
            }
            None => count,
        };
        if rows.values.has_nulls() && !rows.nulls {
            self.flush(rows);
            rows.nulls = true;
            rows.width += 1;
            rows.words = vec![0; (PARTITIONS * BLOCK_ROWS + 1) * rows.width];
        }
        rows.window += all;
        if rows.window >= BUSY_WINDOW {
            rows.window = 0;
            rows.filled.fill(0);
        }
        let mut start = 0;
        while start < count {
            start = self.add_until_full(rows, &texts, start, count);
        }
        for &partition in &rows.busy {
            if let Some(own) = &mut rows.own[partition]
                && !own.rows.is_empty()
            {
                // (nearly all rows of a partition that has too many are of one group, so that any of them tells it)
                let some = own.rows[own.rows.len() / 2] as usize;
                if !split && own.rows.len() >= count / DOMINANT_PART {
                    let sign = match rows.keys.numbers() {
                        Some(numbers) => Some(Sign::Number(numbers[some])),
                        None => entries_of(&keys, count).map(|(codes, id)| Sign::Entry(id, codes[some])),
                    };
                    if let Some(sign) = sign.filter(|&sign| rows.dominant.as_ref().is_none_or(|d| d.sign != sign)) {
                        let (key, bytes) = rows.keys.key(some, &texts);
                        rows.dominant = Some(Dominant {
                            sign,
                            partition,
                            key,
                            bytes,
                        });
                    }
                }
                let before = own.table.bytes();
                own.table.add_rows(&rows.keys, &texts, &rows.values, &own.rows);
                own.rows.clear();
                self.bytes.fetch_add(own.table.bytes() - before, Ordering::Relaxed);
            }
        }
        true
    }

    /// Adds rows `start..count`, whose long texts are `texts`, up to the first that fills a block, which then waits for
    /// its table: the next row.
    fn add_until_full(&self, rows: &mut SharedRows, texts: &[&[u8]], start: usize, count: usize) -> usize {
        rows.places.clear();
        let mut full = None;
        let any_own = !rows.busy.is_empty();
        for row in start..count {
            let partition = partition_of(rows.keys.hash(row));
            if any_own && let Some(own) = &mut rows.own[partition] {
                own.rows.push(row as u32);
                rows.places.push(NOWHERE);
                continue;
            }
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
        if !texts.is_empty() {
            let shape = rows.keys.shape();
            for &place in rows.places.iter().filter(|&&place| place != NOWHERE) {
                let key = &mut rows.words[place as usize * width..][..shape.words()];
                let bytes = &mut rows.bytes[place as usize / BLOCK_ROWS];
                shape.take_texts(key, texts, bytes);
            }
        }
        if let Some(partition) = full {
            self.flush_partition(rows, partition);
        }
        if !texts.is_empty() {
            for at in 0..rows.places.len() {
                let partition = rows.places[at] as usize / BLOCK_ROWS;
                if rows.places[at] != NOWHERE && rows.bytes[partition].len() >= BLOCK_BYTES {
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
        let mut block = rows.spare.pop().unwrap_or_default();
        block
            .words
            .extend_from_slice(&rows.words[start..start + len * rows.width]);
        block.nulls = rows.nulls;
        std::mem::swap(&mut block.bytes, &mut rows.bytes[partition]);
        if len == BLOCK_ROWS {
            rows.filled[partition] += 1;
            if rows.filled[partition] == BUSY_BLOCKS && rows.own[partition].is_none() {
                let mut table = self.partitions[partition].table.lock().empty_like();
                table.make_room(self.groups);
                self.bytes.fetch_add(table.bytes(), Ordering::Relaxed);
                let own = OwnTable {
                    table,
                    rows: Vec::new(),
                };
                rows.own[partition] = Some(Box::new(own));
                rows.busy.push(partition);
            }
        }
        let Partition { waiting, table } = &self.partitions[partition];
        if self.later {
            self.bytes.fetch_add(block.held_bytes(), Ordering::Relaxed);
        }
        let enough = {
            let mut waiting = waiting.lock();
            waiting.bytes += block.bytes.capacity();
            waiting.blocks.push(block);
            waiting.enough()
        };
        // a thread doesn't wait for another that adds rows to the table now, but leaves its own there, unless too many
        // come to be there
        let table = match enough {
            0 => None,
            1 => table.try_lock(),
            _ => Some(table.lock()),
        };
        if let Some(mut table) = table {
            let blocks = {
                let mut waiting = waiting.lock();
                if waiting.most > WAITING_BLOCKS {
                    // (another thread may have seen to it since)
                    if waiting.enough() == 0 {
                        return;
                    }
                    let (rows, groups) = table.groups_among(&waiting.blocks);
                    if groups * LATER_ROWS_PER_GROUP > rows {
                        waiting.most *= 2;
                        return;
                    }
                    waiting.most = WAITING_BLOCKS;
                }
                waiting.bytes = 0;
                std::mem::take(&mut waiting.blocks)
            };
            let before = table.bytes();
            table.make_room(self.groups);
            table.add_many(&blocks);
            self.bytes.fetch_add(table.bytes() - before, Ordering::Relaxed);
            drop(table);
            if self.later {
                let held: usize = blocks.iter().map(RowBlock::held_bytes).sum();
                self.bytes.fetch_sub(held, Ordering::Relaxed);
            }
            rows.keep_spare(blocks);
        }
    }

    /// All partitions, from another one for each call.
    fn in_turn(&self) -> impl Iterator<Item = usize> + use<> {
        let first = self.turn.fetch_add(PARTITIONS / 8 + 1, Ordering::Relaxed);
        (0..PARTITIONS).map(move |at| (first + at) % PARTITIONS)
    }

    /// Gives all that a thread has to those that wait.
    pub fn flush(&self, rows: &mut SharedRows) {
        for partition in self.in_turn() {
            self.flush_partition(rows, partition);
            if let Some(own) = rows.own[partition].take() {
                let mut table = self.partitions[partition].table.lock();
                let before = table.bytes();
                table.merge(&own.table);
                self.bytes.fetch_add(table.bytes() - before, Ordering::Relaxed);
                self.bytes.fetch_sub(own.table.bytes(), Ordering::Relaxed);
            }
        }
        rows.busy.clear();
        rows.dominant = None;
        rows.filled.fill(0);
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
        let mut texts = Vec::new();
        for chunk in chunks {
            let columns = (0..chunk.column_count()).map(|column| chunk.column(column));
            if !keys.read(columns, chunk.len(), &mut texts) {
                return false;
            }
        }
        let mut groups = vec![Vec::new(); PARTITIONS];
        for group in 0..keys.len() {
            groups[partition_of(keys.hash(group))].push(group as u32);
        }
        let add = |partition: usize, mut table: MutexGuard<KeyTable>| {
            let before = table.bytes();
            table.absorb(&keys, &texts, lists, &groups[partition]);
            self.bytes.fetch_add(table.bytes() - before, Ordering::Relaxed);
        };
        // the threads mostly do this at the same time: a table that another adds to now is for later
        let mut left = Vec::new();
        for partition in self.in_turn().filter(|&partition| !groups[partition].is_empty()) {
            match self.partitions[partition].table.try_lock() {
                Some(table) => add(partition, table),
                None => left.push(partition),
            }
        }
        for partition in left {
            add(partition, self.partitions[partition].table.lock());
        }
        true
    }

    /// The table of each partition, once no thread adds rows any more but those that wait are still to be added.
    pub fn into_partitions(self) -> impl Iterator<Item = FinishedPartition> {
        let spare = Arc::<SpareWords>::default();
        self.partitions.into_iter().map(move |partition| FinishedPartition {
            waiting: partition.waiting.into_inner().blocks,
            table: partition.table.into_inner(),
            spare: Arc::clone(&spare),
        })
    }
}

/// The memory of tables whose groups went out, for the next ones: that of a new table comes from the system a page at a
/// time, which took longer than filling it.
#[derive(Debug, Default)]
pub(super) struct SpareWords(Mutex<Vec<Vec<u64>>>);

impl SpareWords {
    pub fn keep(&self, table: KeyTable) {
        self.0.lock().push(table.into_words());
    }
}

/// A partition whose table is still to get the rows that wait for it.
pub(super) struct FinishedPartition {
    waiting: Vec<RowBlock>,
    table: KeyTable,
    spare: Arc<SpareWords>,
}

impl FinishedPartition {
    /// How many groups it has at most: as if no row that waits were of a group there is.
    pub fn most_groups(&self) -> usize {
        self.table.len()
            + self
                .waiting
                .iter()
                .map(|block| self.table.rows_of(block))
                .sum::<usize>()
    }

    /// What its table and the rows that wait take now.
    pub fn held_bytes(&self) -> usize {
        self.table.bytes() + self.waiting.iter().map(RowBlock::held_bytes).sum::<usize>()
    }

    /// About what reading its groups out takes at most besides that ([`PhysicalAggregate::split_shared`]): the table of
    /// them all, their values and states in vectors and in pieces, and their texts again.
    ///
    /// [`PhysicalAggregate::split_shared`]: super::physical::PhysicalAggregate
    pub fn bytes_to_read(&self) -> usize {
        let texts: usize = self.waiting.iter().map(|block| block.bytes.capacity()).sum();
        self.most_groups() * (3 * self.table.group_bytes() + 24) + 2 * texts
    }

    /// The table, with where its memory goes once it was read, if others can use it.
    pub fn into_table(self) -> (KeyTable, Option<Arc<SpareWords>>) {
        let mut table = self.table;
        // a table that has most of its groups already has no use for more memory
        let rows: usize = self.waiting.iter().map(|block| table.rows_of(block)).sum();
        let many = self.waiting.len() >= KeyTable::MANY_BLOCKS || rows > FILLED_AT_ONCE_FROM.max(table.len());
        if many && let Some(words) = self.spare.0.lock().pop() {
            table.take_spare(words);
        }
        match many {
            true => table.add_packed(&self.waiting),
            false => table.add_many(&self.waiting),
        }
        (table, many.then_some(self.spare))
    }
}

/// Whether the rows of a group that has nearly all can be told from the others without reading their keys ([`Sign`]):
/// those that don't have it are then few, and the only ones looked up.
pub(super) fn tells_dominant(shape: &KeyShape, keys: &[&Vector]) -> bool {
    match keys {
        [column] if shape.texts() => column.dictionary_hashes().is_some(),
        [_] => shape.words() == 1,
        _ => false,
    }
}

/// The entry that each of the `count` rows of a key of one column has in the column's stored dictionary, with the id of
/// that; `None` for other keys.
fn entries_of<'a>(keys: &[&'a Vector], count: usize) -> Option<(&'a [u32], u64)> {
    let [column] = keys else {
        return None;
    };
    let (entries, _, cache) = column.dictionary_hashes()?;
    Some((entries.indices()?.get(..count)?, cache.id()))
}

/// The rows whose sign is `sign`, and the others; `None` if those are few.
fn split_rows<T: Copy + PartialEq>(signs: &[T], sign: T) -> Option<(Vec<u32>, Vec<u32>)> {
    let found = signs.iter().filter(|&&of_row| of_row == sign).count();
    if found * DOMINANT_PART < signs.len() || found == 0 {
        return None;
    }
    // every row is written to both, and stays in one, so that there is no branch on the signs, which come in no order
    let (mut with, mut others) = (vec![0; found + 1], vec![0; signs.len() - found + 1]);
    let (mut next_with, mut next_other) = (0, 0);
    for (row, &of_row) in signs.iter().enumerate() {
        with[next_with] = row as u32;
        others[next_other] = row as u32;
        next_with += usize::from(of_row == sign);
        next_other += usize::from(of_row != sign);
    }
    with.truncate(next_with);
    others.truncate(next_other);
    Some((with, others))
}

/// The part of the `count` rows with the keys `keys` that one group has, as far as the partitions tell, or 0 where no
/// group has a large part, and the part that groups with more rows than chance gives a partition have together; `None` for
/// rows that can't be in shared tables.
pub(super) fn part_of_one_group<'a>(
    shape: &KeyShape,
    keys: impl Iterator<Item = &'a Vector>,
    count: usize,
) -> Option<(f64, f64)> {
    let mut read = Keys::new(shape);
    if !read.read(keys, count, &mut Vec::new()) {
        return None;
    }
    let mut rows = [0u32; PARTITIONS];
    for row in 0..read.len() {
        rows[partition_of(read.hash(row))] += 1;
    }
    let most = rows.into_iter().max()?;
    // (some partition has far more of a few rows than its part)
    let one = match most as usize > count / 8 + 32 {
        true => f64::from(most) / count as f64,
        false => 0.0,
    };
    let usual = count as f64 / PARTITIONS as f64;
    let many = usual + 5.0 * usual.sqrt() + 2.0;
    let heavy: f64 = (rows.iter().map(|&rows| f64::from(rows)))
        .filter(|&rows| rows > many)
        .map(|rows| rows - usual)
        .sum();
    Some((one, heavy / count.max(1) as f64))
}

/// The high bits of a hash, which [`KeyTable`] doesn't look at.
fn partition_of(hash: u64) -> usize {
    (hash >> (64 - PARTITIONS.trailing_zeros())) as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use pintaildb_common::types::LogicalType;

    /// The rows of a partition wait for the end while their groups are new, and go into its table once they come again.
    #[test]
    fn rows_wait_until_groups_come_again() {
        const ROWS: usize = 2048;
        const USED: usize = 16;
        let shape = KeyShape::new(&[LogicalType::BIGINT]).unwrap();
        // keys of few partitions, as it takes many rows in one
        let mut keys = Vec::new();
        let mut next = 0i64;
        while keys.len() < USED * (WAITING_BLOCKS + 8) * BLOCK_ROWS {
            let some = Vector::from_fn::<i64>(LogicalType::BIGINT, ROWS, |row| next + row as i64);
            let mut read = Keys::new(&shape);
            assert!(read.read([&some].into_iter(), ROWS, &mut Vec::new()));
            keys.extend(
                (0..ROWS)
                    .filter(|&row| partition_of(read.hash(row)) < USED)
                    .map(|row| next + row as i64),
            );
            next += ROWS as i64;
        }
        for times in [1, 4] {
            let table = KeyTable::new(std::iter::empty(), &[], shape.clone(), 0).unwrap();
            let mut shared = SharedGroups::new(table, true, 0, 0);
            for partition in &mut shared.partitions {
                partition.waiting.get_mut().most = WAITING_BLOCKS + 1;
            }
            let mut rows = shared.start_rows();
            let groups = keys.len() / times;
            for start in (0..keys.len()).step_by(ROWS) {
                let count = ROWS.min(keys.len() - start);
                let chunk = Vector::from_fn::<i64>(LogicalType::BIGINT, count, |row| keys[(start + row) % groups]);
                assert!(shared.add(&mut rows, [&chunk].into_iter(), std::iter::empty(), count));
            }
            shared.flush(&mut rows);
            let waits = shared.partitions[0].waiting.lock().most;
            let expected = if times == 1 {
                2 * (WAITING_BLOCKS + 1)
            } else {
                WAITING_BLOCKS
            };
            assert_eq!(waits, expected, "{times}");
            let empty = shared.partitions[0].table.lock().found().is_empty();
            assert_eq!(empty, times == 1);
            let found: usize = shared.into_partitions().map(|p| p.into_table().0.found().len()).sum();
            assert_eq!(found, groups, "{times}");
        }
    }

    /// Tables get room for the groups there may be only once a partition has a full batch of rows, as a filter may leave
    /// few rows of a large range; every group comes out once either way.
    #[test]
    fn tables_stay_small_for_few_rows() {
        const ROWS: usize = 2048;
        const EXPECTED: usize = 20_000;
        let shape = KeyShape::new(&[LogicalType::BIGINT]).unwrap();
        for full in [false, true] {
            let table = KeyTable::new(std::iter::empty(), &[], shape.clone(), 0).unwrap();
            let room = table.bytes_with(EXPECTED);
            let small = table.bytes() * PARTITIONS;
            let shared = SharedGroups::new(table, false, EXPECTED, room * PARTITIONS);
            assert_eq!(shared.bytes.load(Ordering::Relaxed), small);
            let mut rows = shared.start_rows();
            // (a tenth more than a batch of each partition, as they don't get the same number)
            let batches = WAITING_BLOCKS * BLOCK_ROWS * PARTITIONS / ROWS * 11 / 10;
            let chunks = if full { batches } else { 50 };
            for chunk in 0..chunks {
                let key = |row: usize| (chunk * ROWS + row) as i64;
                let keys = Vector::from_fn::<i64>(LogicalType::BIGINT, ROWS, key);
                assert!(shared.add(&mut rows, [&keys].into_iter(), std::iter::empty(), ROWS));
            }
            shared.flush(&mut rows);
            for partition in &shared.partitions {
                let bytes = partition.table.lock().bytes();
                match full {
                    true => assert!(bytes >= room, "{bytes} of {room}"),
                    false => assert_eq!(bytes * PARTITIONS, small),
                }
            }
            let found: usize = shared.into_partitions().map(|p| p.into_table().0.found().len()).sum();
            assert_eq!(found, chunks * ROWS);
        }
    }

    #[test]
    fn rows_are_split_by_their_sign() {
        let signs = [3, 1, 3, 3, 2, 1, 3];
        assert_eq!(split_rows(&signs, 3), Some((vec![0, 2, 3, 6], vec![1, 4, 5])));
        assert_eq!(split_rows(&signs, 1), Some((vec![1, 5], vec![0, 2, 3, 4, 6])));
        // too few, and none
        assert_eq!(split_rows(&signs, 2), None);
        assert_eq!(split_rows(&signs, 9), None);
        assert_eq!(split_rows(&[], 9), None);
        assert_eq!(split_rows(&[9; 3], 9), Some((vec![0, 1, 2], vec![])));
    }

    /// Rows of as many groups are spread over the partitions, and those of one group are in one, texts or not.
    #[test]
    fn rows_of_one_group_are_seen() {
        const ROWS: usize = 2048;
        let shape = |ty| KeyShape::new(&[ty]).unwrap();
        for part_of in [0, 3, 1] {
            let key = |row: usize| {
                if part_of > 0 && row.is_multiple_of(part_of) {
                    0
                } else {
                    row as i64
                }
            };
            let numbers = Vector::from_fn::<i64>(LogicalType::BIGINT, ROWS, key);
            let mut texts = Vector::new(LogicalType::VARCHAR, ROWS);
            (0..ROWS).for_each(|row| texts.set_str(row, format!("a text of some length {}", key(row)).as_bytes()));
            for (ty, keys) in [(LogicalType::BIGINT, &numbers), (LogicalType::VARCHAR, &texts)] {
                let (part, heavy) = part_of_one_group(&shape(ty), [keys].into_iter(), ROWS).unwrap();
                match part_of {
                    0 => assert_eq!((part, heavy), (0.0, 0.0)),
                    3 => assert!(
                        (0.33..0.37).contains(&part) && (0.32..0.35).contains(&heavy),
                        "{part} {heavy}"
                    ),
                    _ => assert!(part == 1.0 && heavy > 0.99, "{part} {heavy}"),
                }
            }
        }
    }
}
