// Ported from cpp-baseline/src/common/types/row/tuple_data_collection.cpp and
// tuple_data_scatter_gather.cpp @ rust-port-baseline
//
// In-memory only for now: rows live in fixed blocks that never move, so row pointers stay valid
// until the collection is reset or dropped. Spilling (pointer swizzling through the buffer
// manager) comes with the storage engine.
//
// Deviation from C++: the C++ baseline serializes LIST/ARRAY values into a per-row heap. Here each
// LIST/ARRAY column keeps an append-only side store (a vector of the column's values, plus their
// sort keys for matching), and the row's 8-byte slot holds the value's index in that store. The
// row format is never persisted, so only the behavior has to match; spilling will revisit this.

use super::layout::TupleDataLayout;
use crate::Result;
use crate::STANDARD_VECTOR_SIZE;
use crate::sort_key::{OrderModifiers, create_sort_keys};
use crate::types::{Interval, PhysicalType, StringT};
use crate::vector::{DataChunk, SelectionVector, StringBuffer, StringCopy, Vector};
use std::collections::HashMap;
use std::mem::MaybeUninit;
use std::ptr::NonNull;
use std::sync::Arc;

const BLOCK_SIZE: usize = 256 * 1024;

/// The address of a row in a [`TupleDataCollection`]. Hash tables store these. A `RowPtr` is
/// only valid while its collection is alive and has not been reset; reading through one is
/// therefore `unsafe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RowPtr(NonNull<u8>);

// SAFETY: a RowPtr is an address; every access through it goes through `unsafe` functions whose
// callers guarantee the row is alive and not mutated concurrently.
unsafe impl Send for RowPtr {}
// SAFETY: see above.
unsafe impl Sync for RowPtr {}

impl RowPtr {
    pub(crate) fn from_raw(ptr: *mut u8) -> RowPtr {
        RowPtr(NonNull::new(ptr).expect("row pointers are non-null"))
    }

    pub fn as_ptr(self) -> *mut u8 {
        self.0.as_ptr()
    }

    /// Asks for the start of the row to be brought into the cache, without waiting for it or reading it.
    #[inline(always)]
    pub fn prefetch(self) {
        crate::prefetch_at(self.0.as_ptr());
    }

    /// The aggregate state `i` of this row.
    ///
    /// # Safety
    ///
    /// The row must be alive and laid out with `layout`.
    pub unsafe fn aggregate_state(self, layout: &TupleDataLayout, i: usize) -> *mut u8 {
        // SAFETY: the offset lies within the row, which the caller guarantees is alive.
        unsafe { self.as_ptr().add(layout.aggregate_offset(i)) }
    }
}

/// Reads validity bit `column` of the row at `row`.
///
/// # Safety
///
/// `row` must point at a live row whose layout has at least `column + 1` validity bits.
#[inline]
pub(crate) unsafe fn row_is_valid(row: *const u8, column: usize) -> bool {
    // SAFETY: the validity bytes are at the start of the row.
    unsafe { *row.add(column / 8) & (1 << (column % 8)) != 0 }
}

/// The LIST/ARRAY values of one column, in insertion order (see the module comment).
pub(crate) struct ListStore {
    pub(crate) values: Vector,
    /// `create_sort_key(value, 'ASC NULLS LAST')` of each value, for the row matcher.
    pub(crate) keys: Vec<Vec<u8>>,
}

/// Side stores for the LIST/ARRAY columns of a layout and of its nested STRUCT layouts.
#[derive(Default)]
pub(crate) struct NestedStores {
    pub(crate) lists: HashMap<usize, ListStore>,
    pub(crate) structs: HashMap<usize, NestedStores>,
}

/// Sets the `width` bytes of validity flags at `flags` to all valid. A row's flags are a byte for up to eight
/// columns, which is written as one: a call of `write_bytes` for each row was a tenth of appending rows.
///
/// # Safety
/// `flags` must be valid for writes of `width` bytes.
#[inline]
unsafe fn set_valid(flags: *mut u8, width: usize) {
    if width == 1 {
        // SAFETY: the caller's `flags` is valid for a write of `width`, here one, byte.
        unsafe { flags.write(0xFF) };
    } else {
        // SAFETY: as above, for `width` bytes.
        unsafe { std::ptr::write_bytes(flags, 0xFF, width) };
    }
}

/// One block of rows, 8-byte aligned, held by the pointer its allocation gave. Row pointers into it are
/// all taken from that pointer, and the block is never reached through a `&` or `&mut` of all of it: one would end
/// (or make read-only) the row pointers given before it, under Stacked Borrows, which Miri checks.
/// Its memory is zeroed only for rows that need it ([`TupleDataCollection::zeroes`]).
struct RowBlock {
    ptr: NonNull<u64>,
    words: usize,
}

impl RowBlock {
    fn new(words: usize, zeroed: bool) -> Self {
        let block = if zeroed {
            Box::into_raw(vec![0u64; words].into_boxed_slice()).cast::<u64>()
        } else {
            Box::into_raw(Box::<[u64]>::new_uninit_slice(words)).cast::<u64>()
        };
        let ptr = NonNull::new(block).expect("a box is never null");
        Self { ptr, words }
    }

    /// Zeroes the block, as a new one is.
    fn zero(&mut self) {
        // SAFETY: `ptr` is the block's own allocation of `words` words, written through the pointer the row
        // pointers were taken from; the rows it had are no longer used (`TupleDataCollection::clear`).
        unsafe { std::ptr::write_bytes(self.ptr.as_ptr(), 0, self.words) };
    }

    /// The address of byte `offset` of the block, which must lie within it.
    fn at(&self, offset: usize) -> *mut u8 {
        assert!(offset < self.words * 8, "an offset past the end of the block");
        // SAFETY: `offset` is within the block (checked above).
        unsafe { self.ptr.as_ptr().cast::<u8>().add(offset) }
    }
}

impl Drop for RowBlock {
    fn drop(&mut self) {
        let words = self.ptr.as_ptr().cast::<MaybeUninit<u64>>();
        // SAFETY: `ptr` and `words` are those of the boxed slice `new` leaked, which is freed only here; a
        // `MaybeUninit<u64>` has the layout of a `u64`, and says nothing of whether the word was written.
        drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(words, self.words)) });
    }
}

// SAFETY: a block owns its memory as a `Box<[u64]>` would, and the collection that holds it is `Send` and `Sync`
// on the same terms as before: its rows are written through the row pointers it gives, as they were.
unsafe impl Send for RowBlock {}
// SAFETY: as for `Send`.
unsafe impl Sync for RowBlock {}

/// Rows stored in the C++ baseline's row format (`TupleDataCollection`): the input to hash tables,
/// aggregation and sorting.
pub struct TupleDataCollection {
    layout: TupleDataLayout,
    blocks: Vec<RowBlock>,
    /// how many of `blocks` have rows: the others are kept from before a [`Self::clear`], for the rows to come
    used_blocks: usize,
    /// the bytes of `blocks`, kept as blocks are added: [`Self::size_in_bytes`] is asked for with every chunk of
    /// rows a growing table takes, and summing its blocks each time cost more the more it had
    block_bytes: usize,
    rows_in_last: usize,
    rows_per_block: usize,
    count: usize,
    /// whether blocks are zeroed for the rows to come: aggregate states start as zeros, and a STRUCT leaves the bytes
    /// of its NULLs' fields alone. Of other rows `append` writes all that is read, the value of a NULL too, so that
    /// zeroing them first would only write them twice
    zeroes: bool,
    strings: Arc<StringBuffer>,
    nested: NestedStores,
}

impl std::fmt::Debug for TupleDataCollection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "TupleDataCollection({} rows, {} blocks)",
            self.count, self.used_blocks
        )
    }
}

impl TupleDataCollection {
    pub fn new(layout: TupleDataLayout) -> Result<Self> {
        Self::with_block_size(layout, BLOCK_SIZE)
    }

    /// A collection whose blocks take about `block_bytes` each, at least a row.
    fn with_block_size(layout: TupleDataLayout, block_bytes: usize) -> Result<Self> {
        let rows_per_block = (block_bytes / layout.row_width().max(1)).max(1);
        Ok(Self {
            zeroes: layout.aggregate_count() > 0 || has_nested(&layout),
            layout,
            blocks: Vec::new(),
            used_blocks: 0,
            block_bytes: 0,
            rows_in_last: 0,
            rows_per_block,
            count: 0,
            strings: Arc::default(),
            nested: NestedStores::default(),
        })
    }

    pub fn layout(&self) -> &TupleDataLayout {
        &self.layout
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The bytes of its blocks and of its strings (`SizeInBytes`), for memory accounting: the values of its LIST
    /// and ARRAY columns are not counted.
    pub fn size_in_bytes(&self) -> usize {
        self.block_bytes + self.strings.allocated()
    }

    /// Reserves space for `count` rows and returns their addresses, in order; the rows' bytes are zeroed if
    /// [`Self::zeroes`] says so, and not to be read before they are written otherwise.
    fn allocate_rows(&mut self, count: usize) -> Vec<RowPtr> {
        let mut rows = Vec::with_capacity(count);
        self.allocate_rows_into(count, &mut rows);
        rows
    }

    /// [`Self::allocate_rows`] onto the end of `rows`.
    fn allocate_rows_into(&mut self, count: usize, rows: &mut Vec<RowPtr>) {
        let width = self.layout.row_width();
        let count_before = rows.len();
        let count_after = count_before + count;
        while rows.len() < count_after {
            if self.used_blocks == 0 || self.rows_in_last == self.rows_per_block {
                if self.used_blocks == self.blocks.len() {
                    let words = (self.rows_per_block * width).div_ceil(8);
                    self.blocks.push(RowBlock::new(words.max(1), self.zeroes));
                    self.block_bytes += words.max(1) * 8;
                }
                self.used_blocks += 1;
                self.rows_in_last = 0;
            }
            let block = &self.blocks[self.used_blocks - 1];
            let taken = (count_after - rows.len()).min(self.rows_per_block - self.rows_in_last);
            // each offset + row_width fits within the block, which was sized for rows_per_block rows
            rows.extend(
                (self.rows_in_last..self.rows_in_last + taken)
                    .map(|row| RowPtr(NonNull::new(block.at(row * width)).expect("block pointers are non-null"))),
            );
            self.rows_in_last += taken;
        }
        self.count += count;
    }

    /// Appends the rows of `chunk` (whose columns must match the layout's types) and returns
    /// their addresses, in order (`TupleDataCollection::Append`). Aggregate states are zeroed.
    pub fn append(&mut self, chunk: &DataChunk) -> Vec<RowPtr> {
        assert_eq!(chunk.types(), self.layout.types(), "appended chunk has the wrong types");
        let rows = self.allocate_rows(chunk.len());
        let strings = self.strings.clone();
        for row in &rows {
            // SAFETY: freshly allocated rows of this layout.
            unsafe { set_valid(row.as_ptr(), self.layout.flag_width()) };
        }
        for (column, vector) in chunk.columns().iter().enumerate() {
            // SAFETY: the rows were just allocated with this collection's layout.
            unsafe {
                scatter(
                    &self.layout,
                    column,
                    vector,
                    &rows,
                    chunk.len(),
                    &strings,
                    &mut self.nested,
                )
            };
        }
        rows
    }

    /// Every row address, in insertion order.
    pub fn row_pointers(&self) -> Vec<RowPtr> {
        let mut out = Vec::with_capacity(self.count);
        let width = self.layout.row_width();
        for (b, block) in self.blocks[..self.used_blocks].iter().enumerate() {
            let rows = if b + 1 == self.used_blocks {
                self.rows_in_last
            } else {
                self.rows_per_block
            };
            for r in 0..rows {
                // r < rows, so the offset lies within the block
                let ptr = block.at(r * width);
                out.push(RowPtr(NonNull::new(ptr).expect("block pointers are non-null")));
            }
        }
        out
    }

    /// The addresses of rows `range`, in insertion order.
    fn row_pointers_in(&self, range: std::ops::Range<usize>) -> Vec<RowPtr> {
        assert!(range.end <= self.count, "rows past the end of the collection");
        range.map(|row| self.row_pointer(row)).collect()
    }

    /// Where row `row` of the collection is, in insertion order.
    fn row_pointer(&self, row: usize) -> RowPtr {
        assert!(row < self.count, "a row past the end of the collection");
        let block = &self.blocks[row / self.rows_per_block];
        // every block but the last used is full, so the row lies within its block
        RowPtr(
            NonNull::new(block.at(row % self.rows_per_block * self.layout.row_width()))
                .expect("block pointers are non-null"),
        )
    }

    /// The values of rows `ids` of the collection (by their place in it, in insertion order) into `target` from
    /// its row `at` on: a flat chunk of the collection's types, with room for them, whose rows from `at` on are not
    /// NULL yet (as [`DataChunk::with_capacity`] makes them). Its strings are those of the collection, which `target`
    /// keeps alive. For a layout without nested values, as [`PartitionedRows`] has.
    pub fn gather_rows_into(&self, ids: &[u32], target: &mut DataChunk, at: usize) {
        assert!(!has_nested(&self.layout), "rows of nested values gathered at an offset");
        let rows: Vec<RowPtr> = ids.iter().map(|&id| self.row_pointer(id as usize)).collect();
        for column in 0..self.layout.types().len() {
            // SAFETY: the rows are rows of this collection, which `row_pointer` checked, of a layout without nested
            // values.
            unsafe {
                gather_flat(
                    &self.layout,
                    column,
                    &rows,
                    target.column_mut(column),
                    at,
                    &self.strings,
                )
            };
        }
    }

    /// The values of rows `range`, in insertion order, as one chunk; its strings are those of the collection, which
    /// the chunk keeps alive.
    pub fn gather_range(&self, range: std::ops::Range<usize>) -> DataChunk {
        let rows = self.row_pointers_in(range);
        let types = self.layout.types().to_vec();
        let mut chunk = DataChunk::with_capacity(&types, rows.len().max(1));
        for column in 0..types.len() {
            // SAFETY: the rows are rows of this collection.
            unsafe { self.gather(&rows, column, chunk.column_mut(column)) };
        }
        chunk.set_len(rows.len());
        chunk
    }

    /// Reads column `column` of `rows` into `target` (`TupleDataCollection::Gather`). `target`
    /// becomes a flat vector of `rows.len()` values.
    ///
    /// # Safety
    ///
    /// Every row must belong to this collection (so it is alive and uses its layout).
    pub unsafe fn gather(&self, rows: &[RowPtr], column: usize, target: &mut Vector) {
        target.prepare_flat(rows.len());
        // SAFETY: forwarded to the caller.
        unsafe { gather(&self.layout, column, rows, target, &self.strings, &self.nested) };
    }

    /// Reads every row back as chunks of up to [`STANDARD_VECTOR_SIZE`] rows.
    pub fn scan(&self) -> impl Iterator<Item = DataChunk> + '_ {
        let rows = self.row_pointers();
        let types = self.layout.types().to_vec();
        (0..rows.len().div_ceil(STANDARD_VECTOR_SIZE)).map(move |c| {
            let batch = &rows[c * STANDARD_VECTOR_SIZE..((c + 1) * STANDARD_VECTOR_SIZE).min(rows.len())];
            let mut chunk = DataChunk::with_capacity(&types, batch.len().max(1));
            for column in 0..types.len() {
                // SAFETY: the rows came from row_pointers() of this collection.
                unsafe { self.gather(batch, column, chunk.column_mut(column)) };
            }
            chunk.set_len(batch.len());
            chunk
        })
    }

    /// Forgets every row and keeps the blocks for the rows to come, as new ones are: a collection filled
    /// and emptied over and over asks for its memory once. Previously returned [`RowPtr`]s must not be used.
    pub fn clear(&mut self) {
        if self.zeroes {
            self.blocks[..self.used_blocks].iter_mut().for_each(RowBlock::zero);
        }
        self.used_blocks = 0;
        self.rows_in_last = 0;
        self.count = 0;
        if self.strings.allocated() > 0 {
            self.strings = Arc::default();
        }
        self.nested = NestedStores::default();
    }

    /// Frees every row. Previously returned [`RowPtr`]s become dangling.
    pub fn reset(&mut self) {
        self.blocks.clear();
        self.block_bytes = 0;
        self.used_blocks = 0;
        self.rows_in_last = 0;
        self.count = 0;
        self.strings = Arc::default();
        self.nested = NestedStores::default();
    }

    pub(crate) fn nested(&self) -> &NestedStores {
        &self.nested
    }
}

/// The rows of one layout in partitions, a collection each, that the rows of a chunk go to together, each to the
/// partition given for it (`PartitionedTupleData`): their long strings are in one buffer, which all partitions share.
/// Only for a layout without LIST, ARRAY or STRUCT columns, whose values a collection keeps on its own.
pub struct PartitionedRows {
    parts: Vec<TupleDataCollection>,
    strings: Arc<StringBuffer>,
}

impl std::fmt::Debug for PartitionedRows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PartitionedRows({} partitions)", self.parts.len())
    }
}

impl PartitionedRows {
    /// The bytes a block of a partition takes: less than a collection's, as a table has many partitions (up to 256),
    /// and each has a block that is not full.
    const BLOCK_SIZE: usize = 16 * 1024;

    /// `partitions` partitions of rows of `layout`; `None` for a layout with nested columns.
    pub fn new(layout: &TupleDataLayout, partitions: usize) -> Result<Option<Self>> {
        if has_nested(layout) || partitions == 0 {
            return Ok(None);
        }
        let strings = Arc::<StringBuffer>::default();
        let parts = (0..partitions)
            .map(|_| {
                let mut part = TupleDataCollection::with_block_size(layout.clone(), Self::BLOCK_SIZE)?;
                part.strings = strings.clone();
                Ok(part)
            })
            .collect::<Result<_>>()?;
        Ok(Some(Self { parts, strings }))
    }

    /// How many partitions it has.
    pub fn partitions(&self) -> usize {
        self.parts.len()
    }

    /// Reads column `column` of `rows` into `target`, as [`TupleDataCollection::gather`] does.
    ///
    /// # Safety
    ///
    /// Every row must be a row of one of the partitions.
    pub unsafe fn gather(&self, rows: &[RowPtr], column: usize, target: &mut Vector) {
        // SAFETY: the rows are rows of partitions of one layout, with no nested values, whose strings are all in the
        // buffer the first partition has too (caller).
        unsafe { self.parts[0].gather(rows, column, target) };
    }

    /// How many rows partition `partition` has.
    pub fn len_of(&self, partition: usize) -> usize {
        self.parts[partition].len()
    }

    /// A partition, whose layout every partition has, for what reads rows of any of them by their layout alone
    /// ([`super::RowMatcher::match_rows`]): none has nested values.
    pub fn any_partition(&self) -> &TupleDataCollection {
        &self.parts[0]
    }

    /// The bytes of the partitions' blocks and of their strings, counted once.
    pub fn size_in_bytes(&self) -> usize {
        self.parts.iter().map(|part| part.block_bytes).sum::<usize>() + self.strings.allocated()
    }

    /// Appends each row of `chunk` to the partition `partition_of` gives for it and returns their addresses, in the
    /// order of the rows.
    pub fn append(&mut self, chunk: &DataChunk, partition_of: &[u32]) -> Vec<RowPtr> {
        let layout = self.parts[0].layout.clone();
        assert_eq!(chunk.types(), layout.types(), "appended chunk has the wrong types");
        assert_eq!(chunk.len(), partition_of.len(), "a partition for each row");
        let count = chunk.len();
        // the rows of each partition at once, one after another in `slots`, then each row its partition's next
        let mut counts = vec![0usize; self.parts.len()];
        for &partition in partition_of {
            counts[partition as usize] += 1;
        }
        let mut slots = Vec::with_capacity(count);
        let mut next = Vec::with_capacity(self.parts.len());
        for (part, &taken) in self.parts.iter_mut().zip(&counts) {
            next.push(slots.len());
            part.allocate_rows_into(taken, &mut slots);
        }
        let rows: Vec<RowPtr> = partition_of
            .iter()
            .map(|&partition| {
                let at = &mut next[partition as usize];
                *at += 1;
                slots[*at - 1]
            })
            .collect();
        for row in &rows {
            // SAFETY: freshly allocated rows of this layout.
            unsafe { set_valid(row.as_ptr(), layout.flag_width()) };
        }
        // no column is nested, so no value goes to a collection's own stores
        let mut nested = NestedStores::default();
        for (column, vector) in chunk.columns().iter().enumerate() {
            // SAFETY: the rows were just allocated in partitions of this layout, and the strings of all of them are in
            // `self.strings`.
            unsafe { scatter(&layout, column, vector, &rows, count, &self.strings, &mut nested) };
        }
        rows
    }

    /// The partitions, as collections of their rows, which keep the strings they share alive.
    pub fn into_partitions(self) -> Vec<TupleDataCollection> {
        self.parts
    }
}

/// Writes column `column` of `vector` into `rows` (`TupleDataScatter`).
///
/// # Safety
///
/// Every row must be alive and laid out with `layout`, with its validity bytes initialized.
unsafe fn scatter(
    layout: &TupleDataLayout,
    column: usize,
    vector: &Vector,
    rows: &[RowPtr],
    count: usize,
    strings: &StringBuffer,
    nested: &mut NestedStores,
) {
    let offset = layout.offsets()[column];
    let ty = &layout.types()[column];
    if matches!(ty.physical_type(), PhysicalType::List | PhysicalType::Array) {
        let mut flat = vector.clone();
        flat.flatten(count);
        let store = nested.lists.entry(column).or_insert_with(|| ListStore {
            values: Vector::new(ty.clone(), 0),
            keys: Vec::new(),
        });
        let mut keys = create_sort_keys(&[(&flat, OrderModifiers::ASC_NULLS_LAST)], count)
            .expect("every type has sort keys")
            .into_iter();
        let mut valid_rows = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            let key = keys.next().expect("one key per row");
            // SAFETY: rows are alive (caller); the 8-byte slot lies within the row.
            unsafe {
                if flat.is_valid(i) {
                    let index = store.keys.len() as u64;
                    row.as_ptr().add(offset).cast::<u64>().write_unaligned(index);
                    store.keys.push(key);
                    valid_rows.push(i as u32);
                } else {
                    set_invalid(row.as_ptr(), column);
                }
            }
        }
        let start = store.keys.len() - valid_rows.len();
        let n = valid_rows.len();
        store.values.copy_from(
            &flat,
            &SelectionVector::from_vec(valid_rows),
            n,
            start,
            StringCopy::Deep,
        );
        return;
    }
    if ty.physical_type() == PhysicalType::Struct {
        let mut flat = vector.clone();
        flat.flatten(count);
        let child_layout = layout.struct_layout(column);
        // SAFETY: the struct occupies child_layout.row_width() bytes at `offset` in each row.
        let child_rows = unsafe { nested_rows(rows, offset) };
        for (i, row) in rows.iter().enumerate() {
            // SAFETY: rows are alive (caller) and the bytes are in bounds.
            unsafe {
                set_valid(child_rows[i].as_ptr(), child_layout.flag_width());
                if !flat.is_valid(i) {
                    set_invalid(row.as_ptr(), column);
                }
            }
        }
        for (c, child) in flat.struct_children().iter().enumerate() {
            // SAFETY: child rows are nested rows of child_layout.
            unsafe {
                scatter(
                    child_layout,
                    c,
                    child,
                    &child_rows,
                    count,
                    strings,
                    nested.structs.entry(column).or_default(),
                )
            };
        }
        return;
    }
    let u = vector.to_unified(count);
    macro_rules! write {
        ($t:ty) => {{
            let data = u.data::<$t>();
            for (i, row) in rows.iter().enumerate() {
                let idx = u.sel.get(i);
                // SAFETY: `offset + size_of::<$t>()` lies within the row; rows need not be aligned.
                unsafe {
                    if u.validity.is_valid(idx) {
                        row.as_ptr().add(offset).cast::<$t>().write_unaligned(data[idx]);
                    } else {
                        // (a reader may load the value before it looks whether the row has one)
                        row.as_ptr().add(offset).cast::<$t>().write_unaligned(<$t>::default());
                        set_invalid(row.as_ptr(), column);
                    }
                }
            }
        }};
    }
    match ty.physical_type() {
        PhysicalType::Bool => write!(bool),
        PhysicalType::Int8 => write!(i8),
        PhysicalType::Int16 => write!(i16),
        PhysicalType::Int32 => write!(i32),
        PhysicalType::Int64 => write!(i64),
        PhysicalType::Int128 => write!(i128),
        PhysicalType::UInt8 => write!(u8),
        PhysicalType::UInt16 => write!(u16),
        PhysicalType::UInt32 => write!(u32),
        PhysicalType::UInt64 => write!(u64),
        PhysicalType::UInt128 => write!(u128),
        PhysicalType::Float => write!(f32),
        PhysicalType::Double => write!(f64),
        PhysicalType::Interval => write!(Interval),
        PhysicalType::Varchar => {
            // the long strings copied into the collection's own buffer under one lock of it, not one per string
            let mut writer = strings.writer();
            let data = u.data::<StringT>();
            for (i, row) in rows.iter().enumerate() {
                let idx = u.sel.get(i);
                // SAFETY: as above; an inlined string has its bytes in itself, and any other is copied into `strings`,
                // which lives as long as the rows.
                unsafe {
                    if u.validity.is_valid(idx) {
                        let string = data[idx];
                        let string = if string.is_inlined() {
                            string
                        } else {
                            writer.add(u.str_at(i))
                        };
                        row.as_ptr().add(offset).cast::<StringT>().write_unaligned(string);
                    } else {
                        row.as_ptr()
                            .add(offset)
                            .cast::<StringT>()
                            .write_unaligned(StringT::default());
                        set_invalid(row.as_ptr(), column);
                    }
                }
            }
        }
        other => unreachable!("{other} vectors hold no values"),
    }
}

/// The nested rows of a STRUCT column stored at `offset` in each of `rows`.
///
/// # Safety
///
/// `offset` must lie within every row.
unsafe fn nested_rows(rows: &[RowPtr], offset: usize) -> Vec<RowPtr> {
    rows.iter()
        // SAFETY: forwarded to the caller.
        .map(|r| RowPtr::from_raw(unsafe { r.as_ptr().add(offset) }))
        .collect()
}

/// Clears validity bit `column`.
///
/// # Safety
///
/// `row` must point at a live row with at least `column + 1` validity bits.
unsafe fn set_invalid(row: *mut u8, column: usize) {
    // SAFETY: forwarded to the caller.
    unsafe { *row.add(column / 8) &= !(1 << (column % 8)) };
}

/// Reads column `column` of `rows` into the flat vector `target`, which has room for them.
///
/// # Safety
///
/// Every row must be alive and laid out with `layout`; its long strings must live in `strings`.
unsafe fn gather(
    layout: &TupleDataLayout,
    column: usize,
    rows: &[RowPtr],
    target: &mut Vector,
    strings: &Arc<StringBuffer>,
    nested: &NestedStores,
) {
    let offset = layout.offsets()[column];
    let ty = layout.types()[column].clone();
    if matches!(ty.physical_type(), PhysicalType::List | PhysicalType::Array) {
        // SAFETY: forwarded to the caller.
        let valid: Vec<bool> = rows
            .iter()
            .map(|r| !layout.can_have_null() || unsafe { row_is_valid(r.as_ptr(), column) })
            .collect();
        // with no valid row there may be no value in the store for a NULL row's 0 to read
        if let Some(store) = nested.lists.get(&column).filter(|_| valid.iter().any(|&v| v)) {
            let sel: Vec<u32> = rows
                .iter()
                .zip(&valid)
                .map(|(r, v)| {
                    if *v {
                        // SAFETY: the slot of a valid row holds an index written by scatter.
                        unsafe { r.as_ptr().add(offset).cast::<u64>().read_unaligned() as u32 }
                    } else {
                        0
                    }
                })
                .collect();
            target.copy_from(
                &store.values,
                &SelectionVector::from_vec(sel),
                rows.len(),
                0,
                StringCopy::Reference,
            );
        }
        for (i, v) in valid.iter().enumerate() {
            if !v {
                target.set_null(i, true);
            }
        }
        return;
    }
    if ty.physical_type() == PhysicalType::Struct {
        for (i, row) in rows.iter().enumerate() {
            // SAFETY: forwarded to the caller.
            let valid = !layout.can_have_null() || unsafe { row_is_valid(row.as_ptr(), column) };
            if !valid {
                target.set_null(i, true);
            }
        }
        let child_layout = layout.struct_layout(column);
        // SAFETY: the struct occupies child_layout.row_width() bytes at `offset` in each row.
        let child_rows = unsafe { nested_rows(rows, offset) };
        for (c, child) in target.struct_children_mut().iter_mut().enumerate() {
            child.prepare_flat(rows.len());
            // SAFETY: nested rows of child_layout.
            unsafe {
                gather(
                    child_layout,
                    c,
                    &child_rows,
                    child,
                    strings,
                    nested.structs.get(&column).unwrap_or(&NestedStores::default()),
                )
            };
        }
        return;
    }
    // SAFETY: forwarded to the caller; the column is neither a list, an array nor a struct.
    unsafe { gather_flat(layout, column, rows, target, 0, strings) };
}

/// Whether `layout` has a column of lists, arrays or structs, whose values are kept apart from the rows.
fn has_nested(layout: &TupleDataLayout) -> bool {
    layout.types().iter().any(|ty| {
        matches!(
            ty.physical_type(),
            PhysicalType::List | PhysicalType::Array | PhysicalType::Struct
        )
    })
}

/// Reads column `column` of `rows`, of no list, array or struct, into the flat vector `target` from its row `at` on,
/// which has room for them and whose rows from there are not NULL.
///
/// # Safety
///
/// Every row must be alive and laid out with `layout`; its long strings must live in `strings`.
unsafe fn gather_flat(
    layout: &TupleDataLayout,
    column: usize,
    rows: &[RowPtr],
    target: &mut Vector,
    at: usize,
    strings: &Arc<StringBuffer>,
) {
    let offset = layout.offsets()[column];
    let ty = layout.types()[column].clone();
    if layout.can_have_null() {
        for (i, row) in rows.iter().enumerate() {
            // SAFETY: forwarded to the caller.
            if !unsafe { row_is_valid(row.as_ptr(), column) } {
                target.set_null(at + i, true);
            }
        }
    }
    macro_rules! read {
        ($t:ty) => {{
            let out = &mut target.data_mut::<$t>()[at..at + rows.len()];
            for (slot, row) in out.iter_mut().zip(rows) {
                // SAFETY: in-bounds unaligned read of a value the scatter wrote, for a NULL too (or zeroes).
                *slot = unsafe { row.as_ptr().add(offset).cast::<$t>().read_unaligned() };
            }
        }};
    }
    match ty.physical_type() {
        PhysicalType::Bool => read!(bool),
        PhysicalType::Int8 => read!(i8),
        PhysicalType::Int16 => read!(i16),
        PhysicalType::Int32 => read!(i32),
        PhysicalType::Int64 => read!(i64),
        PhysicalType::Int128 => read!(i128),
        PhysicalType::UInt8 => read!(u8),
        PhysicalType::UInt16 => read!(u16),
        PhysicalType::UInt32 => read!(u32),
        PhysicalType::UInt64 => read!(u64),
        PhysicalType::UInt128 => read!(u128),
        PhysicalType::Float => read!(f32),
        PhysicalType::Double => read!(f64),
        PhysicalType::Interval => read!(Interval),
        PhysicalType::Varchar => {
            target.keep_buffer_alive(strings);
            // SAFETY: the strings are inlined or point into `strings`, now kept alive by target.
            let out = unsafe { &mut target.string_data_mut()[at..at + rows.len()] };
            for (slot, row) in out.iter_mut().zip(rows) {
                // SAFETY: in-bounds unaligned read; zeroed bytes are a valid empty string.
                *slot = unsafe { row.as_ptr().add(offset).cast::<StringT>().read_unaligned() };
            }
        }
        other => unreachable!("{other} vectors hold no values"),
    }
}

/// Reads one non-nested value of column `column` from a row, for the row matcher.
///
/// # Safety
///
/// `row` must be alive and laid out with `layout`, and `T` must be the column's storage type.
#[inline]
pub(crate) unsafe fn load<T: Copy>(layout: &TupleDataLayout, row: RowPtr, column: usize) -> T {
    // SAFETY: forwarded to the caller.
    unsafe { row.as_ptr().add(layout.offsets()[column]).cast::<T>().read_unaligned() }
}
