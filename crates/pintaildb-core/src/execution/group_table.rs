// Ported from cpp-baseline/src/execution/aggregate_hashtable.cpp (`GroupedAggregateHashTable`) and
// cpp-baseline/src/include/pintaildb/execution/ht_entry.hpp @ rust-port-baseline
//
//! The groups of an aggregate in a hash table over rows of the row format: a row's groups are found by the hash
//! of their columns and a comparison of the columns with the rows of the table, so no key of all of them is made.
//! The states of the aggregates stay apart, by the id of a group (its place in the order groups came in).
//!
//! An entry is C++'s `ht_entry_t`: the upper 16 bits of the hash as a salt, and here the group's id plus one in
//! the lower 48 bits, where C++ has a pointer to the row; 0 is an empty entry.

use std::sync::Arc;

use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::comparison::ComparisonType;
use pintaildb_common::hash::{NULL_HASH, combine_hash, hash_vector};
use pintaildb_common::row::{PartitionedRows, RowMatcher, RowPtr, RowValidity, TupleDataCollection, TupleDataLayout};
use pintaildb_common::types::{LogicalType, LogicalTypeId, PhysicalType};
use pintaildb_common::vector::{DataChunk, DictionaryHashes, SelectionVector, Vector};
use pintaildb_common::{Result, STANDARD_VECTOR_SIZE};

use crate::planner::logical::PerfectHashGroup;

const SALT_SHIFT: u32 = 48;
const ID_MASK: u64 = (1 << SALT_SHIFT) - 1;

/// The entries a table starts with (`GroupedAggregateHashTable::InitialCapacity`).
const INITIAL_CAPACITY: usize = 4096;

/// The most bits the slots of a [`DirectIndex`] take, so that its ids stay a few megabytes at most.
const MAX_DIRECT_BITS: u32 = 20;

/// How many rows ahead a lookup asks for the entry it will read, so that the reads of a table larger than the
/// caches overlap rather than wait one by one.
const PREFETCH_DISTANCE: usize = 32;
/// How many groups [`GroupTable::enter_all`] enters between checks of the query's interrupt.
const INTERRUPT_EVERY: usize = 1 << 16;

/// The partition of `partitions`, a power of two, that a group of hash `hash` goes to when the groups of tables are
/// put together by partition.
pub fn partition_of_hash(hash: u64, partitions: usize) -> usize {
    (hash >> 32) as usize & (partitions - 1)
}

/// The groups of an aggregate: their values in rows, their hashes, and a table of entries that finds them.
#[derive(Debug)]
pub struct GroupTable {
    data: TupleDataCollection,
    /// For a table whose groups go to partitions when it fills ([`Self::partition_rows`]): the rows of its groups, in
    /// place of `data`, already in the partition of their hash, where they stay when the table is cleared, until
    /// [`Self::take_partitions`] (`PartitionedTupleData` of `GroupedAggregateHashTable`).
    partitions: Option<PartitionedRows>,
    /// by the id of a group, its row and its hash
    rows: Vec<RowPtr>,
    hashes: Vec<u64>,
    entries: Vec<u64>,
    matcher: RowMatcher,
    /// Whether two values of the groups with one hash are one value: the groups are one column of integers of at most
    /// 64 bits, whose hash (`murmur64`, steps that can each be undone) differs for every value. Only a NULL has the
    /// hash of a value, [`NULL_HASH`]. A lookup then compares hashes, and reads no row.
    hash_is_key: bool,
    /// what [`Self::find_or_create`] works in, kept so that a chunk allocates none of it
    scratch: Scratch,
    /// for groups of small integer ranges, the groups by the slot their values make
    direct: Option<DirectIndex>,
    /// for groups of several integers whose ranges the plan does not tell, the same by the ranges of the rows so far
    learned: LearnedIndex,
    /// for groups that are columns of a join's build rows, the groups by build row
    joined: Option<JoinedIndex>,
    /// Whether no group is in `entries` yet: every group so far came from [`Self::find_or_create_runs`] with a
    /// value above those before it, so that no lookup was needed to tell it was new. The first chunk that is not
    /// in that order puts the groups in the entries ([`Self::index`]), and lookups go on from there.
    unindexed: bool,
    /// for an unindexed table with groups, the value of the last one
    last_key: i128,
    /// The groups that came in that order and were never looked up, in stretches that each start after a
    /// [`Self::cut`]: only their values, as columns. They get their hashes and rows when a lookup needs them
    /// ([`Self::store_ordered`]); a table that has them has no rows.
    ordered: Vec<Stretch>,
    /// how many groups `ordered` has
    ordered_len: usize,
    /// whether the next new group starts a stretch
    cut: bool,
}

/// The ids of the groups of a stretch of a table, with its first and its last value.
pub type OrderedStretch = (std::ops::Range<usize>, (i128, i128));

/// Groups of an unindexed table that came one after another: from the id `start` on, with the values `first` to
/// `last`.
#[derive(Debug)]
struct Stretch {
    start: usize,
    first: i128,
    last: i128,
    values: ColumnDataCollection,
}

/// The groups of a table by the offsets of their values from the minima of their ranges, side by side in the bits
/// of a slot (`PhysicalPerfectHashAggregate`): a row whose values are in their ranges finds its group by its slot,
/// with no hash and no comparison. It has only ids the table gave out, so a slot without one finds its group in the
/// table as any row does. The ranges come from statistics, so a value out of them means the statistics were wrong:
/// that is an error, as it is in C++ (`PerfectAggregateHashTable::AddChunk`).
#[derive(Debug)]
struct DirectIndex {
    ranges: Vec<PerfectHashGroup>,
    /// by slot, the id of its group plus one; 0 for a slot that has none yet
    ids: Vec<u32>,
}

/// The groups of a table by the rows of the build sides of joins that their values come from
/// (`AggregateDictionaryState`, of one column): the group of a build row, or of a combination of rows of several build
/// sides, is looked up the first time a row has it. It has only ids the table gave out.
#[derive(Debug)]
struct JoinedIndex {
    /// the dictionaries of the columns, held so that no other can take their place
    caches: Vec<Arc<DictionaryHashes>>,
    /// per column, the first one that selects by the same indices, itself if none before it does: the columns that are
    /// their own stand for the build sides
    sides: Vec<usize>,
    /// by build row, the id of its group plus one; 0 for a row that has none yet. Of several build sides, by the
    /// combination of their rows, the last side's running fastest.
    ids: Vec<u32>,
}

/// The most combinations of rows of several build sides that a [`JoinedIndex`] has ids for.
const MAX_COMBINATIONS: usize = 1 << 16;

/// A [`DirectIndex`] of ranges that grow with the rows that come, for as long as it is worth its while.
#[derive(Debug, Default)]
struct LearnedIndex {
    index: Option<DirectIndex>,
    /// whether the groups are looked up by their hash from here on
    off: bool,
    /// how many times the ranges were made or grew
    changes: u32,
    /// the rows looked for, and those whose slot had no group
    asked: usize,
    missed: usize,
}

impl LearnedIndex {
    /// The most bits its slots take: its ids are a megabyte at most.
    const MAX_BITS: u32 = 18;
    /// The most times its ranges change. Each takes up twice the values it did at least, so a few columns stay below.
    const MAX_CHANGES: u32 = 32;
    /// The rows after which it goes if the slots of a quarter of them had no group.
    const TRIAL_ROWS: usize = 1 << 15;

    /// Ranges that also take the values of `groups`, or none if those would need too many bits.
    fn grown(&self, groups: &DataChunk) -> Option<Vec<PerfectHashGroup>> {
        let before = self.index.as_ref().map(|index| &index.ranges);
        let mut ranges = Vec::with_capacity(groups.column_count());
        for (at, column) in groups.columns().iter().enumerate() {
            let (type_min, values) = integer_range(column, groups.len())?;
            let before = before.map(|ranges| ranges[at]);
            let range = match (values, before) {
                (None, before) => before.unwrap_or(PerfectHashGroup { min: 0, bits: 1 }),
                (Some((min, max)), Some(before))
                    if min >= before.min && max <= before.min + (1i128 << before.bits) - 2 =>
                {
                    before
                }
                (Some((min, max)), before) => {
                    let last = before.map(|before| before.min + (1i128 << before.bits) - 2);
                    let low = before.map_or(min, |before| before.min.min(min));
                    let high = last.map_or(max, |last| last.max(max));
                    // offsets 1 to `2^bits - 1` for the values, with room where they grew
                    let bits = 128 - (high - low + 1).leading_zeros();
                    if bits > Self::MAX_BITS {
                        return None;
                    }
                    let room = (1i128 << bits) - 1 - (high - low + 1);
                    let below = match before {
                        Some(before) if min >= before.min => 0,
                        Some(_) => room,
                        None => room / 2,
                    };
                    PerfectHashGroup {
                        min: (low - below).max(type_min),
                        bits,
                    }
                }
            };
            ranges.push(range);
        }
        (ranges.iter().map(|range| range.bits).sum::<u32>() <= Self::MAX_BITS).then_some(ranges)
    }
}

/// The least value of the type of an integer `column`, and the least and greatest of its first `count` rows, if one is
/// not NULL. `None` for another type.
fn integer_range(column: &Vector, count: usize) -> Option<(i128, Option<(i128, i128)>)> {
    let format = column.to_unified(count);
    macro_rules! range {
        ($t:ty) => {{
            let data = format.data::<$t>();
            let (mut min, mut max) = (<$t>::MAX, <$t>::MIN);
            for row in 0..count {
                let index = format.sel.get(row);
                if format.validity.is_valid(index) {
                    min = min.min(data[index]);
                    max = max.max(data[index]);
                }
            }
            let values = (min <= max).then(|| (i128::from(min), i128::from(max)));
            Some((i128::from(<$t>::MIN), values))
        }};
    }
    match column.physical_type() {
        PhysicalType::Int8 => range!(i8),
        PhysicalType::Int16 => range!(i16),
        PhysicalType::Int32 => range!(i32),
        PhysicalType::Int64 => range!(i64),
        PhysicalType::UInt8 => range!(u8),
        PhysicalType::UInt16 => range!(u16),
        PhysicalType::UInt32 => range!(u32),
        PhysicalType::UInt64 => range!(u64),
        _ => None,
    }
}

/// No slot: groups of types the ranges do not fit.
const NO_SLOT: u32 = u32::MAX;

impl DirectIndex {
    /// The slot of each row of `groups`, or [`NO_SLOT`]: per column `bits` bits of the value's offset from the
    /// minimum plus one, where 0 is NULL. An error for a value out of its range.
    fn slots(&self, groups: &DataChunk) -> Result<Vec<u32>> {
        perfect_hash_slots(&self.ranges, groups)
    }

    /// [`Self::slots`], and whether every value was in its range.
    fn slots_in_range(&self, groups: &DataChunk) -> (Vec<u32>, bool) {
        slots_in_range(&self.ranges, groups)
    }
}

/// The slot of each row of `groups` by the ranges of a perfect hash aggregate: per column `bits` bits of the value's
/// offset from the minimum plus one, where 0 is NULL. An error for a value out of its range, which statistics said
/// none is (`PerfectAggregateHashTable::AddChunk`).
pub(crate) fn perfect_hash_slots(ranges: &[PerfectHashGroup], groups: &DataChunk) -> Result<Vec<u32>> {
    let (slots, in_range) = slots_in_range(ranges, groups);
    if !in_range {
        let bits: u32 = ranges.iter().map(|range| range.bits).sum();
        return Err(pintaildb_common::Error::new(
            pintaildb_common::ErrorKind::DataCorruption,
            format!(
                "Perfect hash aggregate: aggregate group exceeded total groups {}.",
                1u64 << bits
            ),
        ));
    }
    Ok(slots)
}

/// [`perfect_hash_slots`], and whether every value was in its range.
fn slots_in_range(ranges: &[PerfectHashGroup], groups: &DataChunk) -> (Vec<u32>, bool) {
    let count = groups.len();
    let mut slots = vec![0u32; count];
    // the first column in the highest bits, so that slots are in the order of the groups' values
    // (`PerfectAggregateHashTable::AddChunk`)
    let mut shift: u32 = ranges.iter().map(|range| range.bits).sum();
    let mut out_of_range = false;
    for (column, range) in groups.columns().iter().zip(ranges) {
        shift -= range.bits;
        let format = column.to_unified(count);
        // the values offsets 1 to `2^bits - 1` stand for, in the column's type: an offset is the difference
        // of two of them, which the type holds
        let last = range.min + (1i128 << range.bits) - 2;
        macro_rules! offsets {
            ($t:ty) => {{
                let data = format.data::<$t>();
                let Ok(min) = <$t>::try_from(range.min) else {
                    return (vec![NO_SLOT; count], true);
                };
                let max = <$t>::try_from(last).unwrap_or(<$t>::MAX);
                let all_valid = format.validity.all_valid();
                // the rows as they are, none NULL: a loop without a lookup for each row
                if all_valid && matches!(format.sel, SelectionVector::Identity) {
                    let mut outside = false;
                    for (slot, &value) in slots.iter_mut().zip(&data[..count]) {
                        let inside = (min..=max).contains(&value);
                        outside |= !inside;
                        // under 2^20 apart, so their difference in 64 bits is exact, wrapped or not; worked out
                        // for every row, and thrown away for one outside
                        let offset = ((value as i64).wrapping_sub(min as i64) as u32).wrapping_add(1) << shift;
                        *slot = if inside { *slot | offset } else { NO_SLOT };
                    }
                    out_of_range |= outside;
                } else {
                    for (row, slot) in slots.iter_mut().enumerate() {
                        let index = format.sel.get(row);
                        if !all_valid && !format.validity.is_valid(index) {
                            continue;
                        }
                        let value = data[index];
                        if (min..=max).contains(&value) {
                            // under 2^20 apart, so their difference in 64 bits is exact, wrapped or not
                            *slot |= ((value as i64).wrapping_sub(min as i64) as u32 + 1) << shift;
                        } else {
                            *slot = NO_SLOT;
                            out_of_range = true;
                        }
                    }
                }
            }};
        }
        match column.physical_type() {
            PhysicalType::Int8 => offsets!(i8),
            PhysicalType::Int16 => offsets!(i16),
            PhysicalType::Int32 => offsets!(i32),
            PhysicalType::Int64 => offsets!(i64),
            PhysicalType::UInt8 => offsets!(u8),
            PhysicalType::UInt16 => offsets!(u16),
            PhysicalType::UInt32 => offsets!(u32),
            PhysicalType::UInt64 => offsets!(u64),
            _ => return (vec![NO_SLOT; count], true),
        }
    }
    (slots, !out_of_range)
}

/// The values of the groups of `slots` ([`perfect_hash_slots`]), a column of type `types[i]` per range: the inverse
/// of the slots (`PerfectAggregateHashTable::Scan`, `ReconstructGroupVector`).
pub(crate) fn perfect_hash_values(ranges: &[PerfectHashGroup], types: &[LogicalType], slots: &[u32]) -> Vec<Vector> {
    let mut shift: u32 = ranges.iter().map(|range| range.bits).sum();
    let mut columns = Vec::with_capacity(ranges.len());
    for (range, ty) in ranges.iter().zip(types) {
        shift -= range.bits;
        let mut column = Vector::new(ty.clone(), slots.len());
        let mask = (1u32 << range.bits) - 1;
        macro_rules! values {
            ($t:ty) => {{
                let data = column.data_mut::<$t>();
                for (value, &slot) in data.iter_mut().zip(slots) {
                    let offset = (slot >> shift) & mask;
                    // in range by how the slot was made; 0, NULL, gives the minimum and is masked out below
                    *value = (range.min + i128::from(offset.max(1)) - 1) as $t;
                }
            }};
        }
        match ty.physical_type() {
            PhysicalType::Int8 => values!(i8),
            PhysicalType::Int16 => values!(i16),
            PhysicalType::Int32 => values!(i32),
            PhysicalType::Int64 => values!(i64),
            PhysicalType::UInt8 => values!(u8),
            PhysicalType::UInt16 => values!(u16),
            PhysicalType::UInt32 => values!(u32),
            PhysicalType::UInt64 => values!(u64),
            other => unreachable!("perfect hash group of {other}"),
        }
        let validity = column.validity_mut();
        for (row, &slot) in slots.iter().enumerate() {
            if (slot >> shift) & mask == 0 {
                validity.set_invalid(row);
            }
        }
        columns.push(column);
    }
    columns
}

/// The buffers of a lookup, by row of the chunk or of the rows still looked for.
#[derive(Debug, Default)]
struct Scratch {
    slots: Vec<usize>,
    remaining: Vec<u32>,
    compare: Vec<u32>,
    compare_ids: Vec<(u32, usize)>,
    missed: Vec<u32>,
    candidates: Vec<RowPtr>,
    candidate_ids: Vec<usize>,
    /// the first rows of the runs of a chunk ([`GroupTable::find_or_create_runs`])
    leaders: Vec<u32>,
    /// by row of the chunk, which of `leaders` it follows
    runs: Vec<u32>,
}

impl GroupTable {
    /// Whether groups of these types are what equal keys of `create_row_keys` are: a VARIANT is equal by what it
    /// means and a BIT by its bits, which comparing their bytes doesn't tell, so they keep the keys.
    pub fn supports(types: &[LogicalType]) -> bool {
        fn supported(ty: &LogicalType) -> bool {
            match ty.id() {
                LogicalTypeId::Variant | LogicalTypeId::Bit => false,
                LogicalTypeId::Struct => ty.struct_children().iter().all(|(_, child)| supported(child)),
                _ => ty.child_type().is_none_or(supported),
            }
        }
        !types.is_empty() && types.iter().all(supported)
    }

    pub fn new(types: Vec<LogicalType>) -> Result<Self> {
        let layout = TupleDataLayout::new(types, Vec::new(), RowValidity::CanHaveNull);
        let matcher = RowMatcher::new(&layout, vec![ComparisonType::NotDistinctFrom; layout.column_count()])?;
        let hash_is_key = match layout.types() {
            [ty] => {
                use PhysicalType::*;
                matches!(
                    ty.physical_type(),
                    Bool | Int8 | Int16 | Int32 | Int64 | UInt8 | UInt16 | UInt32 | UInt64
                )
            }
            _ => false,
        };
        Ok(Self {
            data: TupleDataCollection::new(layout)?,
            partitions: None,
            rows: Vec::new(),
            hashes: Vec::new(),
            entries: vec![0; INITIAL_CAPACITY],
            matcher,
            hash_is_key,
            scratch: Scratch::default(),
            direct: None,
            learned: LearnedIndex::default(),
            joined: None,
            unindexed: true,
            last_key: 0,
            ordered: Vec::new(),
            ordered_len: 0,
            cut: false,
        })
    }

    /// A table of the groups `values`, each once, in rows with their hashes: none of them looked up yet.
    pub fn from_values(types: Vec<LogicalType>, values: &[DataChunk]) -> Result<Self> {
        let mut table = Self::new(types)?;
        for chunk in values {
            table.store(chunk)?;
        }
        Ok(table)
    }

    /// The rows of `chunk` as the next groups, in rows with their hashes.
    fn store(&mut self, chunk: &DataChunk) -> Result<()> {
        let hashes = Self::hash(chunk)?;
        self.hashes.extend(hashes);
        self.push_rows(chunk);
        Ok(())
    }

    /// The rows of `values` as those of the groups after the last that has one, whose hashes are already in
    /// `hashes`: into the partitions of the hashes, when the table has them.
    fn push_rows(&mut self, values: &DataChunk) {
        let first = self.rows.len();
        let rows = match &mut self.partitions {
            Some(partitions) => {
                let count = partitions.partitions();
                let partition_of: Vec<u32> = self.hashes[first..first + values.len()]
                    .iter()
                    .map(|&hash| partition_of_hash(hash, count) as u32)
                    .collect();
                partitions.append(values, &partition_of)
            }
            None => self.data.append(values),
        };
        self.rows.extend(rows);
    }

    /// From now on the rows of new groups go to `partitions` partitions by their hash, and stay there when the table
    /// is cleared, so that a table that fills and empties over and over need not copy its groups out each time. Only
    /// for a table without groups, and groups without nested columns; whether it does.
    pub fn partition_rows(&mut self, partitions: usize) -> Result<bool> {
        if self.partitions.is_none() && self.is_empty() {
            self.partitions = PartitionedRows::new(self.data.layout(), partitions)?;
        }
        Ok(self.partitions.is_some())
    }

    /// Whether the rows of its groups go to partitions ([`Self::partition_rows`]).
    pub fn has_partitions(&self) -> bool {
        self.partitions.is_some()
    }

    /// How many rows partition `partition` has, of the groups since [`Self::partition_rows`].
    pub fn partition_len(&self, partition: usize) -> usize {
        self.partitions
            .as_ref()
            .map_or(0, |partitions| partitions.len_of(partition))
    }

    /// The partitions of the rows of its groups, as collections, for a table without groups now, which goes on
    /// without them; `None` for a table without partitions.
    pub fn take_partitions(&mut self) -> Option<Vec<TupleDataCollection>> {
        assert!(self.is_empty(), "the rows of groups the table still has");
        self.partitions.take().map(PartitionedRows::into_partitions)
    }

    /// What the rows of its groups are read through: their partitions, or `data`.
    fn rows_source(&self) -> &TupleDataCollection {
        self.partitions
            .as_ref()
            .map_or(&self.data, PartitionedRows::any_partition)
    }

    /// The groups that were never looked up into rows with their hashes, as those of a lookup are: for what reads
    /// the rows or the hashes of the groups ([`Self::hashes`], [`Self::gather`]).
    pub fn store_ordered(&mut self) -> Result<()> {
        self.ordered_len = 0;
        for stretch in std::mem::take(&mut self.ordered) {
            for (n, chunk) in stretch.values.chunks().enumerate() {
                // a stretch may hold many chunks: the query's interrupt is checked as they go in (see `enter_all`)
                if n % 32 == 31 {
                    crate::execution::interrupt::check()?;
                }
                self.store(chunk)?;
            }
        }
        Ok(())
    }

    /// The groups that follow are not known to go on from those so far: the rows of another part of the input,
    /// whose values may leave out those another thread reads. They start a stretch of their own.
    pub fn cut(&mut self) {
        self.cut = true;
    }

    /// For a table whose groups all came in the order of their one value, each above the one before it, with no
    /// lookup: its stretches, as the ids of their groups with the first and the last value. `None` for a table
    /// without groups or with groups that were looked up.
    pub fn ordered_stretches(&self) -> Option<Vec<OrderedStretch>> {
        if self.ordered.is_empty() {
            return None;
        }
        let stretch = |stretch: &Stretch| {
            let ids = stretch.start..stretch.start + stretch.values.len();
            (ids, (stretch.first, stretch.last))
        };
        Some(self.ordered.iter().map(stretch).collect())
    }

    /// [`Self::ordered_stretches`] with the values of the groups of each, which leave the table: it has no group
    /// after it.
    pub fn take_ordered(&mut self) -> Option<Vec<(OrderedStretch, Vec<DataChunk>)>> {
        let stretches = self.ordered_stretches()?;
        self.ordered_len = 0;
        let values = std::mem::take(&mut self.ordered)
            .into_iter()
            .map(|stretch| stretch.values.chunks().cloned().collect());
        Some(stretches.into_iter().zip(values).collect())
    }

    /// Finds groups by their slot in `ranges` from here on, in [`Self::find_or_create_direct`]: for integer groups
    /// with a range each, whose slots take few enough bits. Nothing changes for a table that does already, or whose
    /// groups are not such.
    pub fn enable_direct(&mut self, ranges: &[PerfectHashGroup]) {
        if self.direct.is_some() {
            return;
        }
        let types = self.data.layout().types();
        let bits: u32 = ranges.iter().map(|range| range.bits).sum();
        let integers = types.iter().all(|ty| {
            matches!(
                ty.physical_type(),
                PhysicalType::Int8
                    | PhysicalType::Int16
                    | PhysicalType::Int32
                    | PhysicalType::Int64
                    | PhysicalType::UInt8
                    | PhysicalType::UInt16
                    | PhysicalType::UInt32
                    | PhysicalType::UInt64
            )
        });
        if ranges.len() != types.len() || bits > MAX_DIRECT_BITS || !integers {
            return;
        }
        self.direct = Some(DirectIndex {
            ranges: ranges.to_vec(),
            ids: vec![0; 1 << bits],
        });
    }

    /// [`Self::find_or_create`] for a table with a [`DirectIndex`]: rows whose slot has a group have it, and the
    /// others, hashed, look for theirs in the table, whose slots then have them. `None` for a table without one.
    pub fn find_or_create_direct(&mut self, groups: &DataChunk) -> Result<Option<(Vec<usize>, Vec<u32>)>> {
        let Some(mut direct) = self.direct.take() else {
            return Ok(None);
        };
        let found = direct
            .slots(groups)
            .and_then(|slots| self.find_by_slots(groups, &slots, &mut direct));
        self.direct = Some(direct);
        let (ids, new_rows, _) = found?;
        Ok(Some((ids, new_rows)))
    }

    /// [`Self::find_or_create_direct`] of groups of several integers, by ranges made from the rows. `None`, with nothing
    /// done, for other groups, and where those take too many slots or most rows are of new groups.
    pub fn find_or_create_learned(&mut self, groups: &DataChunk) -> Result<Option<(Vec<usize>, Vec<u32>)>> {
        if self.learned.off || groups.column_count() < 2 || groups.is_empty() {
            return Ok(None);
        }
        let mut learned = std::mem::take(&mut self.learned);
        let mut slots = learned.index.as_ref().map(|index| index.slots_in_range(groups));
        if !matches!(slots, Some((_, true))) {
            learned.changes += 1;
            let ranges = learned
                .grown(groups)
                .filter(|_| learned.changes <= LearnedIndex::MAX_CHANGES);
            let Some(ranges) = ranges else {
                self.learned.off = true;
                return Ok(None);
            };
            let bits: u32 = ranges.iter().map(|range| range.bits).sum();
            let index = DirectIndex {
                ranges,
                ids: vec![0; 1 << bits],
            };
            slots = Some(index.slots_in_range(groups));
            learned.index = Some(index);
        }
        let (Some((slots, true)), Some(index)) = (slots, &mut learned.index) else {
            unreachable!("ranges made for the rows have them");
        };
        // an error leaves an index without ids
        let (ids, new_rows, missed) = self.find_by_slots(groups, &slots, index)?;
        learned.asked += groups.len();
        learned.missed += missed;
        learned.off = learned.asked >= LearnedIndex::TRIAL_ROWS && learned.missed * 4 > learned.asked;
        if learned.off {
            learned.index = None;
        }
        self.learned = learned;
        Ok(Some((ids, new_rows)))
    }

    /// The groups of rows with these `slots` in `index`, the first rows of new ones, and how many rows' slots had none.
    fn find_by_slots(
        &mut self,
        groups: &DataChunk,
        slots: &[u32],
        index: &mut DirectIndex,
    ) -> Result<(Vec<usize>, Vec<u32>, usize)> {
        let mut ids = vec![0usize; slots.len()];
        let mut misses: Vec<u32> = Vec::new();
        for (row, (id, &slot)) in ids.iter_mut().zip(slots).enumerate() {
            match index.ids.get(slot as usize) {
                Some(&known) if known != 0 => *id = known as usize - 1,
                _ => misses.push(row as u32),
            }
        }
        if misses.is_empty() {
            return Ok((ids, Vec::new(), 0));
        }
        let mut missed = groups.clone();
        missed.slice(&SelectionVector::from_vec(misses.clone()), misses.len());
        let hashes = Self::hash(&missed)?;
        let (found, new_rows) = self.find_or_create(&missed, &hashes)?;
        for (&row, &id) in misses.iter().zip(&found) {
            ids[row as usize] = id;
            if let (Some(entry), Ok(id)) = (index.ids.get_mut(slots[row as usize] as usize), u32::try_from(id + 1)) {
                *entry = id;
            }
        }
        let new_rows = new_rows.into_iter().map(|index| misses[index as usize]).collect();
        Ok((ids, new_rows, misses.len()))
    }

    /// Room for `groups` groups in all, so that a table that is to get them grows once rather than doubling its
    /// way there (`GroupedAggregateHashTable::Resize` to the size of a partition).
    pub fn reserve(&mut self, groups: usize) -> Result<()> {
        self.resize(groups * 2)?;
        self.rows.reserve(groups.saturating_sub(self.rows.len()));
        self.hashes.reserve(groups.saturating_sub(self.hashes.len()));
        Ok(())
    }

    /// No groups, with the room it has for those to come: a table that fills and empties over and over (a
    /// thread's, whose groups go to their partitions) keeps its entries and its rows' memory. Rows in partitions
    /// stay there ([`Self::take_partitions`]).
    pub fn clear(&mut self) {
        self.data.clear();
        self.rows.clear();
        self.hashes.clear();
        self.ordered.clear();
        self.ordered_len = 0;
        self.cut = false;
        // an unindexed table has written no entry
        if !std::mem::replace(&mut self.unindexed, true) {
            self.entries.fill(0);
        }
        if let Some(direct) = &mut self.direct {
            direct.ids.fill(0);
        }
        if let Some(index) = &mut self.learned.index {
            index.ids.fill(0);
        }
        if let Some(joined) = &mut self.joined {
            joined.ids.fill(0);
        }
    }

    /// How many entries it has: twice the groups it holds before it grows.
    pub fn capacity(&self) -> usize {
        self.entries.len()
    }

    /// How many groups it has.
    pub fn len(&self) -> usize {
        self.rows.len() + self.ordered_len
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// What it takes of memory (`GetSizeInBytes`): its rows and their strings, the entries, and per group its row
    /// pointer and hash. An unindexed table counts the entries its groups take once they are looked up, which any
    /// chunk can ask for, and groups never looked up the rows they then take.
    pub fn size_in_bytes(&self) -> usize {
        let groups = self.len();
        let entries = match self.unindexed {
            true => self.entries.len().max((groups * 2).next_power_of_two()),
            false => self.entries.len(),
        };
        self.row_bytes() + (entries + 2 * groups) * std::mem::size_of::<u64>()
    }

    /// What the rows of its groups take, with their strings: of [`Self::size_in_bytes`], all but the entries and
    /// the hashes.
    pub fn row_bytes(&self) -> usize {
        self.data.size_in_bytes()
            + self.partitions.as_ref().map_or(0, PartitionedRows::size_in_bytes)
            + self.ordered_len * self.data.layout().row_width()
    }

    /// The hash of the groups of each row of `groups` (`VectorOperations::Hash` and `CombineHash`).
    pub fn hash(groups: &DataChunk) -> Result<Vec<u64>> {
        let count = groups.len();
        let mut columns = groups.columns().iter();
        let first = columns.next().expect("a group column");
        let mut hashes = hash_vector(first, count)?;
        for column in columns {
            combine_hash(&mut hashes, column, count)?;
        }
        hashes.flatten(count);
        Ok(hashes.data::<u64>()[..count].to_vec())
    }

    fn mask(&self) -> usize {
        self.entries.len() - 1
    }

    fn salt(hash: u64) -> u64 {
        hash >> SALT_SHIFT
    }

    /// The group of each row of `groups`, whose hashes are `hashes`, made where there is none yet
    /// (`FindOrCreateGroupsInternal`); and the rows that made one, in the order of their ids.
    pub fn find_or_create(&mut self, groups: &DataChunk, hashes: &[u64]) -> Result<(Vec<usize>, Vec<u32>)> {
        self.index()?;
        let count = groups.len();
        // room for every row to be new, at a load of at most a half (`ResizeThreshold`)
        if (self.rows.len() + count) * 2 > self.entries.len() {
            self.resize((self.rows.len() + count) * 2)?;
        }
        let mask = self.mask();
        // room for every row to be a new group, so that pushing one never moves the hashes
        self.hashes.reserve(count);
        let mut ids = vec![0usize; count];
        let mut new_rows: Vec<u32> = Vec::with_capacity(count);
        if self.hash_is_key && !hashes.contains(&NULL_HASH) {
            self.find_or_create_by_hash(hashes, &mut ids, &mut new_rows);
            self.append_rows(groups, &new_rows);
            return Ok((ids, new_rows));
        }
        let mut scratch = std::mem::take(&mut self.scratch);
        let Scratch {
            slots,
            remaining,
            compare,
            compare_ids,
            missed,
            candidates,
            candidate_ids,
            leaders: _,
            runs: _,
        } = &mut scratch;
        slots.clear();
        slots.extend(hashes.iter().map(|&hash| hash as usize & mask));
        remaining.clear();
        remaining.extend(0..count as u32);
        // the row each row is compared with, by the row of `groups`; those not compared are never read
        candidates.clear();
        candidate_ids.resize(count, 0);
        while !remaining.is_empty() {
            compare.clear();
            compare_ids.clear();
            let first_new = new_rows.len();
            for (i, &row) in remaining.iter().enumerate() {
                if let Some(&ahead) = remaining.get(i + PREFETCH_DISTANCE) {
                    super::prefetch(&self.entries[slots[ahead as usize]]);
                }
                let r = row as usize;
                let salt = Self::salt(hashes[r]);
                let mut slot = slots[r];
                loop {
                    let entry = self.entries[slot];
                    if entry == 0 {
                        // an empty entry: the row is a new group, which rows after it can find at once
                        // the groups so far, those this round made included
                        let id = self.hashes.len();
                        self.entries[slot] = (salt << SALT_SHIFT) | (id as u64 + 1);
                        self.hashes.push(hashes[r]);
                        new_rows.push(row);
                        ids[r] = id;
                        break;
                    }
                    if entry >> SALT_SHIFT == salt {
                        compare.push(row);
                        compare_ids.push((row, (entry & ID_MASK) as usize - 1));
                        break;
                    }
                    slot = (slot + 1) & mask;
                }
                slots[r] = slot;
            }
            // the rows of the new groups, once
            self.append_rows(groups, &new_rows[first_new..]);
            if compare.is_empty() {
                break;
            }
            if candidates.is_empty() {
                candidates.resize(count, self.rows[0]);
            }
            for &(row, id) in compare_ids.iter() {
                self.rows[id].prefetch();
                candidates[row as usize] = self.rows[id];
                candidate_ids[row as usize] = id;
            }
            missed.clear();
            // SAFETY: each candidate is a row of `self.data`, or of the partitions, whose layout has no nested values;
            // they are alive and not reset while `self` is
            unsafe {
                self.matcher
                    .match_rows(self.rows_source(), groups, candidates, compare, Some(missed))
            };
            for &row in compare.iter() {
                ids[row as usize] = candidate_ids[row as usize];
            }
            // those that differ go on from the next entry
            for &row in missed.iter() {
                slots[row as usize] = (slots[row as usize] + 1) & mask;
            }
            std::mem::swap(remaining, missed);
        }
        self.scratch = scratch;
        Ok((ids, new_rows))
    }

    /// [`Self::find_or_create`] of groups whose columns all come from the build sides of joins: only build rows, or
    /// combinations of those of a few small build sides, that no row had before are hashed and looked up. `None` for
    /// other groups, with nothing done, and for those of one integer, which are found by their hash alone.
    pub fn find_or_create_joined(&mut self, groups: &DataChunk) -> Result<Option<(Vec<usize>, Vec<u32>)>> {
        let count = groups.len();
        if self.hash_is_key || self.len() + count >= u32::MAX as usize {
            return Ok(None);
        }
        let mut columns: Vec<(&Arc<DictionaryHashes>, &[u32])> = Vec::with_capacity(groups.column_count());
        for column in groups.columns() {
            let Some((sel, _, cache)) = column.dictionary_hashes() else {
                return Ok(None);
            };
            let Some(indices) = sel.indices() else {
                return Ok(None);
            };
            columns.push((cache, &indices[..count]));
        }
        if columns.is_empty() {
            return Ok(None);
        }
        let same = |a: usize, b: usize| {
            let ((a, a_rows), (b, b_rows)) = (columns[a], columns[b]);
            a.rows() == b.rows() && (std::ptr::eq(a_rows, b_rows) || a_rows == b_rows)
        };
        // columns that select by the same indices in one chunk may not in the next
        let known = self.joined.as_ref().is_some_and(|joined| {
            joined.caches.len() == columns.len()
                && joined.caches.iter().zip(&columns).all(|(a, (b, _))| Arc::ptr_eq(a, b))
                && joined
                    .sides
                    .iter()
                    .enumerate()
                    .all(|(at, &side)| at == side || same(at, side))
        });
        if !known {
            let mut sides: Vec<usize> = Vec::with_capacity(columns.len());
            let mut combinations = 1usize;
            for (at, (cache, _)) in columns.iter().enumerate() {
                let side = (0..at).find(|&before| sides[before] == before && same(at, before));
                sides.push(side.unwrap_or(at));
                if side.is_none() {
                    combinations = combinations.saturating_mul(cache.rows());
                }
            }
            if combinations > MAX_COMBINATIONS && sides.iter().any(|&side| side != 0) {
                return Ok(None);
            }
            self.joined = Some(JoinedIndex {
                caches: columns.iter().map(|(cache, _)| Arc::clone(cache)).collect(),
                sides,
                ids: vec![0; combinations],
            });
        }
        let mut joined = self.joined.take().expect("set above");
        let combined: Vec<u32>;
        let build_rows = if joined.sides.iter().all(|&side| side == 0) {
            columns[0].1
        } else {
            let mut slots = vec![0u32; count];
            for (_, &(cache, indices)) in columns.iter().enumerate().filter(|&(at, _)| joined.sides[at] == at) {
                let rows = cache.rows() as u32;
                for (slot, &index) in slots.iter_mut().zip(indices) {
                    *slot = *slot * rows + index;
                }
            }
            combined = slots;
            &combined[..]
        };
        // the first row of each build row that has no group yet, marked until it gets one
        let mut firsts: Vec<u32> = Vec::new();
        for (row, &build_row) in build_rows.iter().enumerate() {
            let id = &mut joined.ids[build_row as usize];
            if *id == 0 {
                *id = u32::MAX;
                firsts.push(row as u32);
            }
        }
        let mut new_rows = Vec::new();
        if !firsts.is_empty() {
            let mut values = groups.clone();
            values.slice(&SelectionVector::from_vec(firsts.clone()), firsts.len());
            // an error leaves no index behind, so none of the marks
            let hashes = Self::hash(&values)?;
            let (ids, new) = self.find_or_create(&values, &hashes)?;
            for (&row, id) in firsts.iter().zip(ids) {
                joined.ids[build_rows[row as usize] as usize] = id as u32 + 1;
            }
            new_rows.extend(new.into_iter().map(|at| firsts[at as usize]));
        }
        let ids = build_rows
            .iter()
            .map(|&build_row| joined.ids[build_row as usize] as usize - 1)
            .collect();
        self.joined = Some(joined);
        Ok(Some((ids, new_rows)))
    }

    /// Rows `added` of `groups`, in ascending order, as the rows of the next groups.
    fn append_rows(&mut self, groups: &DataChunk, added: &[u32]) {
        if added.is_empty() {
            return;
        }
        if added.len() == groups.len() {
            // every row of the chunk, in its order: the chunk as it is
            self.push_rows(groups);
        } else {
            let mut values = groups.clone();
            values.slice(&SelectionVector::from_vec(added.to_vec()), added.len());
            self.push_rows(&values);
        }
    }

    /// Every row of `groups` as a group of its own, looked up nowhere (`AddChunk` with `LookupsSkipped`): a group the
    /// table has already gets a second one, which whatever puts the groups together again finds by its hash. Its ids,
    /// and the rows that made a group, all of them.
    pub fn append_unlooked(&mut self, groups: &DataChunk) -> Result<(Vec<usize>, Vec<u32>)> {
        if self.ordered_len > 0 {
            self.store_ordered()?;
        }
        let count = groups.len();
        let first = self.rows.len();
        let hashes = Self::hash(groups)?;
        // a table that has entries puts the new groups in them too, without comparing: a lookup that follows finds
        // one of the groups of a value
        if !self.unindexed && (self.rows.len() + count) * 2 > self.entries.len() {
            self.resize((self.rows.len() + count) * 2)?;
        }
        self.hashes.extend_from_slice(&hashes);
        self.push_rows(groups);
        if !self.unindexed {
            let mask = self.mask();
            for (i, &hash) in hashes.iter().enumerate() {
                let mut slot = hash as usize & mask;
                while self.entries[slot] != 0 {
                    slot = (slot + 1) & mask;
                }
                self.entries[slot] = (Self::salt(hash) << SALT_SHIFT) | ((first + i) as u64 + 1);
            }
        }
        Ok(((first..first + count).collect(), (0..count as u32).collect()))
    }

    /// The lookups of [`Self::find_or_create`] where the hash of a row tells its group (`hash_is_key`), none of them
    /// [`NULL_HASH`]: the group of each row into `ids`, and the rows that made one into `new_rows`. The table has room
    /// for every row to make one.
    fn find_or_create_by_hash(&mut self, hashes: &[u64], ids: &mut [usize], new_rows: &mut Vec<u32>) {
        let mask = self.mask();
        for (row, (&hash, id)) in hashes.iter().zip(ids).enumerate() {
            if let Some(&ahead) = hashes.get(row + PREFETCH_DISTANCE) {
                super::prefetch(&self.entries[ahead as usize & mask]);
            }
            let salt = Self::salt(hash);
            let mut slot = hash as usize & mask;
            *id = loop {
                let entry = self.entries[slot];
                if entry == 0 {
                    let id = self.hashes.len();
                    self.entries[slot] = (salt << SALT_SHIFT) | (id as u64 + 1);
                    self.hashes.push(hash);
                    new_rows.push(row as u32);
                    break id;
                }
                let id = (entry & ID_MASK) as usize - 1;
                if entry >> SALT_SHIFT == salt && self.hashes[id] == hash {
                    break id;
                }
                slot = (slot + 1) & mask;
            };
        }
    }

    /// [`Self::find_or_create`] of rows not hashed yet, looking up only the first row of each run of rows with the
    /// same group: rows in the order of their groups (a table read in the order of its key) have the group of the
    /// row before them, which a comparison of their values tells. Only those first rows are hashed and looked up,
    /// as a chunk of their own. One group column of integers only, and only when runs leave out at least a quarter
    /// of the rows; other rows are hashed and looked up each.
    pub fn find_or_create_runs(&mut self, groups: &DataChunk) -> Result<(Vec<usize>, Vec<u32>)> {
        let count = groups.len();
        let mut leaders = std::mem::take(&mut self.scratch.leaders);
        let mut runs = std::mem::take(&mut self.scratch.runs);
        let mut order = None;
        let found = run_leaders(groups, &mut leaders, &mut runs, &mut order);
        // values that never go down, the first not below the last group's: each run but a first that goes on
        // from the last group is a group the table doesn't have, with no lookup
        let ascending = order.filter(|&(first, _, _)| {
            self.unindexed && self.rows.is_empty() && (self.ordered_len == 0 || first >= self.last_key)
        });
        if let (true, Some((first, second, last))) = (found, ascending) {
            let known = usize::from(self.ordered_len > 0 && first == self.last_key);
            let base = self.ordered_len - known;
            let mut new_rows = leaders[known..].to_vec();
            if !new_rows.is_empty() {
                if self.cut || self.ordered.is_empty() {
                    // the first new group: the second run when the first goes on from the last group
                    self.ordered.push(Stretch {
                        start: self.ordered_len,
                        first: if known == 1 { second } else { first },
                        last,
                        values: ColumnDataCollection::new(self.data.layout().types().to_vec()),
                    });
                    self.cut = false;
                }
                let stretch = self.ordered.last_mut().expect("pushed above");
                // only their values, side by side: no hash and no row until a lookup asks
                if new_rows.len() == count {
                    stretch.values.append(groups);
                } else {
                    // the selection takes the rows and gives them back, so that they are not copied for it
                    let rows = std::sync::Arc::new(new_rows);
                    let mut firsts = groups.clone();
                    firsts.slice(&SelectionVector::Explicit(std::sync::Arc::clone(&rows)), rows.len());
                    stretch.values.append(&firsts);
                    drop(firsts);
                    new_rows = std::sync::Arc::try_unwrap(rows).unwrap_or_else(|shared| shared.to_vec());
                }
                stretch.last = last;
                self.ordered_len += new_rows.len();
            }
            self.last_key = last;
            let ids = runs.iter().map(|&run| base + run as usize).collect();
            self.scratch.leaders = leaders;
            self.scratch.runs = runs;
            return Ok((ids, new_rows));
        }
        if !found || leaders.len() * 4 > count * 3 {
            self.scratch.leaders = leaders;
            self.scratch.runs = runs;
            let hashes = Self::hash(groups)?;
            return self.find_or_create(groups, &hashes);
        }
        let leaders = std::sync::Arc::new(leaders);
        let mut firsts = groups.clone();
        firsts.slice(
            &SelectionVector::Explicit(std::sync::Arc::clone(&leaders)),
            leaders.len(),
        );
        let hashes = Self::hash(&firsts)?;
        let found = self.find_or_create(&firsts, &hashes);
        drop(firsts);
        // the selection is gone with the chunk, so the rows are this table's again for the next chunk
        let leaders = std::sync::Arc::try_unwrap(leaders).unwrap_or_else(|shared| shared.to_vec());
        let result = found.map(|(run_ids, mut new_rows)| {
            // the rows of a run have the group of its first, by the run of each row: runs are a few rows each and
            // of any length, so a loop over the runs would guess their ends wrong
            let ids = runs.iter().map(|&run| run_ids[run as usize]).collect();
            for row in &mut new_rows {
                *row = leaders[*row as usize];
            }
            (ids, new_rows)
        });
        self.scratch.leaders = leaders;
        self.scratch.runs = runs;
        result
    }

    /// The group of each row of `groups` that has one, without making any (`LookupGroups`).
    pub fn find(&mut self, groups: &DataChunk, hashes: &[u64]) -> Result<Vec<Option<usize>>> {
        self.index()?;
        let count = groups.len();
        let mask = self.mask();
        let mut ids = vec![None; count];
        let mut slots: Vec<usize> = hashes.iter().map(|&hash| hash as usize & mask).collect();
        let mut remaining: Vec<u32> = (0..count as u32).collect();
        let mut candidates: Vec<RowPtr> = Vec::new();
        let mut candidate_ids = vec![0usize; count];
        while !remaining.is_empty() && !self.rows.is_empty() {
            let mut compare = Vec::new();
            let mut compare_ids = Vec::new();
            for (i, &row) in remaining.iter().enumerate() {
                if let Some(&ahead) = remaining.get(i + PREFETCH_DISTANCE) {
                    super::prefetch(&self.entries[slots[ahead as usize]]);
                }
                let r = row as usize;
                let salt = Self::salt(hashes[r]);
                let mut slot = slots[r];
                loop {
                    let entry = self.entries[slot];
                    if entry == 0 {
                        break;
                    }
                    if entry >> SALT_SHIFT == salt {
                        compare.push(row);
                        compare_ids.push((row, (entry & ID_MASK) as usize - 1));
                        break;
                    }
                    slot = (slot + 1) & mask;
                }
                slots[r] = slot;
            }
            if compare.is_empty() {
                break;
            }
            if candidates.is_empty() {
                candidates = vec![self.rows[0]; count];
            }
            for &(row, id) in &compare_ids {
                candidates[row as usize] = self.rows[id];
                candidate_ids[row as usize] = id;
            }
            let mut matched = compare;
            let mut missed = Vec::new();
            // SAFETY: each candidate is a row of `self.data`, or of the partitions, whose layout has no nested values;
            // they are alive and not reset while `self` is
            unsafe {
                self.matcher
                    .match_rows(self.rows_source(), groups, &candidates, &mut matched, Some(&mut missed))
            };
            for row in matched {
                ids[row as usize] = Some(candidate_ids[row as usize]);
            }
            for &row in &missed {
                slots[row as usize] = (slots[row as usize] + 1) & mask;
            }
            remaining = missed;
        }
        Ok(ids)
    }

    /// A table of at least `wanted` entries, a power of two, with every group in it again (`Resize`).
    fn resize(&mut self, wanted: usize) -> Result<()> {
        let capacity = wanted.next_power_of_two().max(INITIAL_CAPACITY);
        if capacity <= self.entries.len() {
            return Ok(());
        }
        self.entries = vec![0; capacity];
        if !self.unindexed {
            self.enter_all()?;
        }
        Ok(())
    }

    /// Every group into `entries`, which have none. A table of hundreds of millions of groups takes a while, so
    /// the query's interrupt is checked as it goes, every [`INTERRUPT_EVERY`] groups: a stopped query stops here,
    /// not when the whole table is in (`InterruptCheck`). An entry left out then is never read: the query ends.
    fn enter_all(&mut self) -> Result<()> {
        let mask = self.mask();
        for (id, &hash) in self.hashes.iter().enumerate() {
            if id % INTERRUPT_EVERY == INTERRUPT_EVERY - 1 {
                crate::execution::interrupt::check()?;
            }
            // the hashes come in no order: in a large table each entry is somewhere else in memory
            if let Some(&ahead) = self.hashes.get(id + PREFETCH_DISTANCE) {
                super::prefetch(&self.entries[ahead as usize & mask]);
            }
            let mut slot = hash as usize & mask;
            while self.entries[slot] != 0 {
                slot = (slot + 1) & mask;
            }
            self.entries[slot] = (Self::salt(hash) << SALT_SHIFT) | (id as u64 + 1);
        }
        Ok(())
    }

    /// The groups of an unindexed table into its entries, for the lookups that follow.
    fn index(&mut self) -> Result<()> {
        if !std::mem::take(&mut self.unindexed) {
            return Ok(());
        }
        self.store_ordered()?;
        if self.rows.is_empty() {
            return Ok(());
        }
        if self.rows.len() * 2 > self.entries.len() {
            self.entries = vec![0; (self.rows.len() * 2).next_power_of_two()];
        }
        self.enter_all()
    }

    /// The values of the groups, in the order of their ids.
    pub fn scan(&self) -> impl Iterator<Item = DataChunk> + '_ {
        let ordered = self.ordered.iter().flat_map(|stretch| stretch.values.chunks().cloned());
        // rows in partitions are in the order of their partitions there, and are read in that of their ids
        let (data, partitioned) = match self.partitions {
            Some(_) => (None, Some(self.rows.len())),
            None => (Some(self.data.scan()), None),
        };
        let partitioned = partitioned.into_iter().flat_map(move |groups| {
            (0..groups).step_by(STANDARD_VECTOR_SIZE).map(move |start| {
                let ids: Vec<usize> = (start..(start + STANDARD_VECTOR_SIZE).min(groups)).collect();
                self.gather(&ids)
            })
        });
        ordered.chain(data.into_iter().flatten()).chain(partitioned)
    }

    /// Whether some of its groups came in order and have no hash or row yet ([`Self::store_ordered`]).
    pub fn has_ordered(&self) -> bool {
        !self.ordered.is_empty()
    }

    /// The hash of each group, by its id; of a table whose groups are in rows ([`Self::store_ordered`]).
    pub fn hashes(&self) -> &[u64] {
        debug_assert!(self.ordered.is_empty(), "groups without hashes");
        &self.hashes
    }

    /// The values of the groups `ids`, in that order (`TupleDataCollection::Gather`); of a table whose groups are in
    /// rows ([`Self::store_ordered`]).
    pub fn gather(&self, ids: &[usize]) -> DataChunk {
        debug_assert!(self.ordered.is_empty(), "groups without rows");
        let rows: Vec<RowPtr> = ids.iter().map(|&id| self.rows[id]).collect();
        let types = self.data.layout().types().to_vec();
        let mut chunk = DataChunk::with_capacity(&types, rows.len().max(1));
        for column in 0..types.len() {
            match &self.partitions {
                // SAFETY: the rows are rows of the partitions, alive while `self` is
                Some(partitions) => unsafe { partitions.gather(&rows, column, chunk.column_mut(column)) },
                // SAFETY: the rows are rows of `self.data`, alive while `self` is
                None => unsafe { self.data.gather(&rows, column, chunk.column_mut(column)) },
            }
        }
        chunk.set_len(rows.len());
        chunk
    }
}

/// For one group column of integers, the rows whose value differs from the row before them (a NULL is one value,
/// as rows of NULL are one group), starting with the first, into `leaders`, and into `runs` which of them each row
/// follows; `false` for other groups. `order` gets the first value, that of the second run (the first again when
/// there is one run) and the last value where the values, side by side without NULLs, never go down.
fn run_leaders(
    groups: &DataChunk,
    leaders: &mut Vec<u32>,
    runs: &mut Vec<u32>,
    order: &mut Option<(i128, i128, i128)>,
) -> bool {
    if groups.column_count() != 1 || groups.is_empty() {
        return false;
    }
    let count = groups.len();
    let column = groups.column(0);
    let format = column.to_unified(count);
    leaders.clear();
    runs.clear();
    runs.resize(count, 0);
    macro_rules! leaders {
        ($t:ty) => {{
            let data = format.data::<$t>();
            // a mask can be there with no NULL in it (`count_valid`), as after a cast
            if matches!(format.sel, SelectionVector::Identity) && format.validity.count_valid(count) == count {
                // values side by side without NULLs: every row is written as a leader, and stays one where its
                // value differs, so the loop has no branch on the values
                leaders.resize(count, 0);
                let mut found = 1;
                let mut ascending = true;
                for ((row, pair), run) in data[..count].windows(2).enumerate().zip(&mut runs[1..]) {
                    leaders[found] = row as u32 + 1;
                    found += usize::from(pair[0] != pair[1]);
                    ascending &= pair[0] <= pair[1];
                    *run = found as u32 - 1;
                }
                leaders.truncate(found);
                let second = leaders.get(1).map_or(0, |&row| row as usize);
                if let (true, Ok(first), Ok(second), Ok(last)) = (
                    ascending,
                    i128::try_from(data[0]),
                    i128::try_from(data[second]),
                    i128::try_from(data[count - 1]),
                ) {
                    *order = Some((first, second, last));
                }
            } else {
                let value = |row: usize| {
                    let index = format.sel.get(row);
                    format.validity.is_valid(index).then(|| data[index])
                };
                leaders.reserve(count);
                leaders.push(0);
                let mut previous = value(0);
                for row in 1..count {
                    let current = value(row);
                    if current != previous {
                        leaders.push(row as u32);
                        previous = current;
                    }
                    runs[row] = leaders.len() as u32 - 1;
                }
            }
            true
        }};
    }
    match column.physical_type() {
        PhysicalType::Int8 => leaders!(i8),
        PhysicalType::Int16 => leaders!(i16),
        PhysicalType::Int32 => leaders!(i32),
        PhysicalType::Int64 => leaders!(i64),
        PhysicalType::Int128 => leaders!(i128),
        PhysicalType::UInt8 => leaders!(u8),
        PhysicalType::UInt16 => leaders!(u16),
        PhysicalType::UInt32 => leaders!(u32),
        PhysicalType::UInt64 => leaders!(u64),
        PhysicalType::UInt128 => leaders!(u128),
        _ => false,
    }
}

#[cfg(test)]
mod tests;
