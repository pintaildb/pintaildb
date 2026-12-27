// Ported from `ColumnData::Scan` and `ColumnScanState` of cpp-baseline/src/storage/table/column_data.cpp, and the
// `ScanPartial` / `Skip` functions of the compressions it reads (cpp-baseline/src/storage/compression/) @ rust-port-baseline
//
//! A column of a row group read a vector at a time. The reader keeps where it is: the segment it is in, that
//! segment's pinned block and what was read of it once (a DICT_FSST dictionary's lengths and symbol table), and
//! decodes only the rows of each vector. So a scan holds a vector of each column, not the row group.
//!
//! Bit-packed, uncompressed, constant and RLE numbers, ALP and ALPRD floats, and DICT_FSST strings, are read this way,
//! which is what files of the default compression have, and so are LISTs (MAPs), ARRAYs and STRUCTs (UNIONs) of them and
//! of each other: of their elements and fields, those of the rows that are read. Elements and fields of other
//! compressions, and those that are BOOLEANs or INTERVALs, are decoded whole the first time and copied from there. Other
//! columns (other compressions, VARIANT and spatial GEOMETRY and nested columns with them) are decoded whole the first
//! time, as before, and handed out a vector at a time.

use super::buffer_manager::BufferManager;
use super::compression::{
    ALP_VECTOR_BYTES, ALP_VECTOR_SIZE, AlpFloat, AlprdHeader, COMPRESSION_ALP, COMPRESSION_ALPRD,
    COMPRESSION_BITPACKING, COMPRESSION_CONSTANT, COMPRESSION_RLE, COMPRESSION_UNCOMPRESSED, DictFsstSegment,
    RleSegment, StringRows, alp_vector_ranges, decode_alp_vector, decode_alprd_vector, scan_bitpacking_rows,
    select_bitpacking_rows,
};
use super::table_data::{
    PersistentColumn, check_rows, dictionary_column, fixed_width, numbers_as_in_file, scan_table_column,
    scan_validity_column, segment,
};
use crate::catalog::{ColumnVectors, GroupVectors};
use pintaildb_common::types::ListEntry;
use pintaildb_common::types::{LogicalType, LogicalTypeId, PhysicalType};
use pintaildb_common::vector::{DataChunk, DictionaryHashes, SelectionVector, StringCopy, Vector, VectorCache};
use pintaildb_common::{Result, STANDARD_VECTOR_SIZE};
use std::ops::Range;
use std::sync::Arc;

use super::block_manager::{corrupt, corrupted};

/// A column of a row group, or a field in it that is read without the others.
pub(super) struct StoredColumn {
    whole: Arc<PersistentColumn>,
    /// the way to the field through the STRUCTs it is in; empty for the whole column
    field: Vec<usize>,
}

impl StoredColumn {
    pub(super) fn new(whole: Arc<PersistentColumn>, field: Vec<usize>) -> Result<Self> {
        let mut at = &*whole;
        for &place in &field {
            at = at
                .children
                .get(place)
                .ok_or_else(|| corrupt("a STRUCT column has too few fields"))?;
        }
        Ok(Self { whole, field })
    }

    /// The STRUCTs that the field is in, from the outermost; none of a whole column.
    pub(super) fn around(&self) -> impl Iterator<Item = &PersistentColumn> {
        let mut at = &*self.whole;
        self.field.iter().map(move |&place| {
            let around = at;
            at = &at.children[place];
            around
        })
    }
}

impl std::ops::Deref for StoredColumn {
    type Target = PersistentColumn;

    fn deref(&self) -> &PersistentColumn {
        // (`new` has gone the same way)
        self.field.iter().fold(&*self.whole, |at, &place| &at.children[place])
    }
}

/// `ColumnScanState` of a persistent column of a row group.
pub(super) struct ColumnReader {
    buffer: Arc<BufferManager>,
    column: StoredColumn,
    ty: LogicalType,
    /// whether it has ENUMs, whose numbers are checked
    holds_enums: bool,
    rows: usize,
    /// the rows of the group that are read, all or those of a part of it
    part: Range<usize>,
    /// the next row of the group to read
    next: usize,
    /// per row whether it has a value; `None` when the statistics say no row is NULL
    validity: Option<Vec<bool>>,
    data: Data,
    /// the buffer of the numbers it read last, for the next ones once the scan is done with them
    cache: VectorCache,
}

enum Data {
    /// numbers whose bytes are those of the file, from bit-packed, uncompressed, constant and RLE segments
    Fixed {
        width: usize,
        at: SegmentAt,
        current: Option<FixedSegment>,
        /// groups of the bit-packed segment decoded, those the last rows read were in
        scratch: Vec<u8>,
        /// which groups `scratch` has
        decoded: Range<usize>,
    },
    /// strings of DICT_FSST segments, as a dictionary vector per vector
    Dictionary {
        at: SegmentAt,
        current: Option<Box<DictFsstSegment>>,
        /// the strings of the current segment's dictionary, once a vector read most of a vector's rows
        /// with the cache of what is worked out of them, such as their hashes or groups
        entries: Option<(Vector, Arc<DictionaryHashes>)>,
    },
    /// floats of ALP and ALPRD segments, decoded an ALP vector at a time
    Alp {
        width: usize,
        at: SegmentAt,
        current: Option<AlpSegment>,
    },
    /// ARRAYs of `size` elements
    Array { size: usize, elements: Box<Elements> },
    /// LISTs, by where each one ends in the column of their elements
    List {
        ends: Box<ListEnds>,
        elements: Box<Elements>,
    },
    /// STRUCTs, by their fields
    Struct(Vec<Elements>),
    /// elements or fields that are decoded at once, the first time some of them are read: all `rows` of them
    WholeChild { rows: usize, values: Option<Vector> },
    /// the column decoded at once, the first time it is read
    Whole(Option<Vector>),
}

/// Where the LISTs of a column end in the column of their elements: what the file has of each row.
struct ListEnds {
    /// what reads them, as numbers
    data: Data,
    /// the rows whose ends `ends` has: those of the window read last, and the row before it
    rows: Range<usize>,
    ends: Vec<u64>,
    /// what the ends are read into
    scratch: Vector,
    /// how many elements the lists of the row group have
    elements: usize,
}

impl ListEnds {
    /// Has the ends of rows `rows`, and of the row before them, at hand. The rows come after those of the call before, or
    /// are among them.
    fn read(&mut self, buffer: &BufferManager, column: &PersistentColumn, rows: Range<usize>) -> Result<()> {
        // (row 0 has none before it: its list starts at element 0)
        let from = rows.start.saturating_sub(1);
        if self.rows.start <= from && rows.end <= self.rows.end {
            return Ok(());
        }
        if rows.start < self.rows.end {
            return Err(corrupt("a column read backwards"));
        }
        let before = match self.ends.last() {
            Some(&end) if self.rows.end == rows.start => Some(end),
            _ => None,
        };
        let skipped = self.check_skipped(buffer, column, from)?;
        // the row before is read again only where it was not the last one read
        let first = if before.is_some() { rows.start } else { from };
        let count = rows.end - first;
        if self.scratch.capacity() < count {
            self.scratch = Vector::new(LogicalType::UBIGINT, count.next_power_of_two());
        }
        self.data
            .fill_numbers(buffer, column, first, count, &mut self.scratch, 0)?;
        self.ends.clear();
        self.ends.extend(before);
        self.ends.extend_from_slice(&self.scratch.data::<u64>()[..count]);
        self.rows = from..rows.end;
        // checked here, before any memory is made for the elements they promise
        if !self.ends.is_sorted() || self.ends.first().is_some_and(|&end| rows.start > 0 && end < skipped) {
            return Err(corrupted(
                "Corrupted LIST column: later offset is smaller than the preceding offset",
            ));
        }
        if self.ends.last().is_some_and(|&end| end > self.elements as u64) {
            return Err(corrupted(
                "Corrupted LIST column: offset exceeds the child column count",
            ));
        }
        Ok(())
    }

    /// Whether the lists skipped on the way to row `to` end in order, by the last one of each vector: a damaged column is
    /// reported as it is where all of it is read (`ListColumnData::Skip`). Returns where the last list looked at ends.
    fn check_skipped(&mut self, buffer: &BufferManager, column: &PersistentColumn, to: usize) -> Result<u64> {
        let mut last = self.ends.last().copied().unwrap_or(0);
        for vector in self.rows.end / STANDARD_VECTOR_SIZE..to / STANDARD_VECTOR_SIZE {
            if self.scratch.capacity() == 0 {
                self.scratch = Vector::new(LogicalType::UBIGINT, STANDARD_VECTOR_SIZE);
            }
            let row = (vector + 1) * STANDARD_VECTOR_SIZE - 1;
            self.data.fill_numbers(buffer, column, row, 1, &mut self.scratch, 0)?;
            let end = self.scratch.data::<u64>()[0];
            if end < last {
                return Err(corrupted(
                    "Corrupted LIST column: later offset is smaller than the preceding offset",
                ));
            }
            last = end;
        }
        Ok(last)
    }

    /// Where the list of row `row` starts, of the rows [`Self::read`] last.
    fn start_of(&self, row: usize) -> usize {
        match row {
            0 => 0,
            _ => self.ends[row - 1 - self.rows.start] as usize,
        }
    }

    /// The elements of the lists of rows `rows`, which are among those [`Self::read`] last.
    fn elements_of(&self, rows: Range<usize>) -> Range<usize> {
        self.start_of(rows.start)..self.start_of(rows.end)
    }
}

/// What a reader of nested values keeps of the column of their elements, or of a field (`child_states` of the
/// `ColumnScanState`).
struct Elements {
    /// per element of the row group whether it has a value; `None` when the statistics say no element is NULL
    validity: Option<Vec<bool>>,
    data: Data,
}

/// An ALP or ALPRD segment being read (`AlpScanState`, `AlpRDScanState`): where its vectors are, and the last one
/// decoded that a read used only part of.
struct AlpSegment {
    block: Arc<Vec<u8>>,
    offset: usize,
    /// that of an ALPRD segment
    alprd: Option<AlprdHeader>,
    /// each vector's rows and bytes in the segment
    vectors: Vec<(usize, Range<usize>)>,
    /// the vector the scratch holds
    decoded: Option<usize>,
    doubles: Vec<f64>,
    floats: Vec<f32>,
    /// the integers of the vector being decoded
    encoded: Vec<u8>,
}

/// The scratch of an [`AlpSegment`] for floats of a type.
trait AlpScratch: AlpFloat {
    fn scratch(segment: &mut AlpSegment) -> &mut Vec<Self>;
}

impl AlpScratch for f64 {
    fn scratch(segment: &mut AlpSegment) -> &mut Vec<Self> {
        &mut segment.doubles
    }
}

impl AlpScratch for f32 {
    fn scratch(segment: &mut AlpSegment) -> &mut Vec<Self> {
        &mut segment.floats
    }
}

impl AlpSegment {
    /// The segment of `pointer`, of `F`s.
    fn open<F: AlpFloat>(buffer: &BufferManager, pointer: &super::table_data::DataPointer) -> Result<Self> {
        let block = segment(buffer, pointer)?;
        let (bytes, count) = (&block[pointer.offset..], pointer.tuple_count);
        let (alprd, vectors) = if pointer.compression == COMPRESSION_ALPRD {
            let header = AlprdHeader::of::<F>(bytes)?;
            let vectors = header.vector_ranges(bytes, count)?;
            (Some(header), vectors)
        } else {
            (None, alp_vector_ranges(bytes, count)?)
        };
        Ok(Self {
            block,
            offset: pointer.offset,
            alprd,
            vectors,
            decoded: None,
            doubles: Vec::new(),
            floats: Vec::new(),
            encoded: vec![0; ALP_VECTOR_BYTES],
        })
    }

    /// The values of the segment's rows `rows` into `out`: a vector they cover whole is decoded where it goes, one
    /// they cover in part into the scratch, which keeps it for the next read.
    fn fill<F: AlpScratch>(&mut self, rows: Range<usize>, out: &mut [F]) -> Result<()> {
        let mut row = rows.start;
        let mut filled = 0;
        while row < rows.end {
            let index = row / ALP_VECTOR_SIZE;
            let (vector_rows, bytes) = self
                .vectors
                .get(index)
                .cloned()
                .ok_or_else(|| corrupt("a row past the vectors of an ALP segment"))?;
            let first = index * ALP_VECTOR_SIZE;
            let n = rows.end.min(first + vector_rows) - row;
            let block = Arc::clone(&self.block);
            let vector = &block[self.offset..][bytes];
            let target = &mut out[filled..filled + n];
            if row == first && n == vector_rows {
                decode_floats(vector, self.alprd.as_ref(), target, &mut self.encoded)?;
            } else {
                if self.decoded != Some(index) {
                    // (what the scratch holds is overwritten, also by a vector that turns out damaged)
                    self.decoded = None;
                    let mut encoded = std::mem::take(&mut self.encoded);
                    let mut scratch = std::mem::take(F::scratch(self));
                    scratch.resize(vector_rows, F::default());
                    let decoded = decode_floats(vector, self.alprd.as_ref(), &mut scratch, &mut encoded);
                    self.encoded = encoded;
                    *F::scratch(self) = scratch;
                    decoded?;
                    self.decoded = Some(index);
                }
                target.copy_from_slice(&F::scratch(self)[row - first..row - first + n]);
            }
            row += n;
            filled += n;
        }
        Ok(())
    }
}

/// The values of a vector of an ALP segment, or of an ALPRD one with this header, into `out`, which has room for them.
fn decode_floats<F: AlpFloat>(
    vector: &[u8],
    alprd: Option<&AlprdHeader>,
    out: &mut [F],
    encoded: &mut [u8],
) -> Result<()> {
    match alprd {
        Some(header) => decode_alprd_vector(vector, header, out),
        None => decode_alp_vector(vector, out.len(), out, encoded),
    }
}

/// The segment a reader is in, and the row of the group it starts at.
#[derive(Debug, Default)]
struct SegmentAt {
    segment: usize,
    start: usize,
}

enum FixedSegment {
    BitPacked(Arc<Vec<u8>>, usize),
    Uncompressed(Arc<Vec<u8>>, usize),
    Constant([u8; 16]),
    Rle(Box<RleSegment>),
}

impl FixedSegment {
    /// The segment of `pointer`, its block pinned.
    fn open(buffer: &BufferManager, pointer: &super::table_data::DataPointer, width: usize) -> Result<Self> {
        Ok(match pointer.compression {
            COMPRESSION_RLE => Self::Rle(Box::new(RleSegment::open(
                segment(buffer, pointer)?,
                pointer.offset,
                pointer.tuple_count,
                width,
            )?)),
            COMPRESSION_CONSTANT => Self::Constant(pointer.statistics.min.map_or([0u8; 16], |min| min)),
            COMPRESSION_UNCOMPRESSED => Self::Uncompressed(segment(buffer, pointer)?, pointer.offset),
            _ => Self::BitPacked(segment(buffer, pointer)?, pointer.offset),
        })
    }
}

/// Makes the rows of a vector of numbers NULL whose place in `valid` is false, from its first row on.
fn set_nulls(vector: &mut Vector, valid: &[bool]) {
    set_nulls_from(vector, 0, valid);
}

/// [`set_nulls`] of the rows from `first` on.
fn set_nulls_from(vector: &mut Vector, first: usize, valid: &[bool]) {
    set_nulls_by(vector, first, valid.len(), |at| {
        let valid = &valid[at];
        valid
            .try_into()
            .map_or_else(|_| bits_one_by_one(valid.iter().copied()), bits_of)
    });
}

/// [`set_nulls`] of rows `rows` (ascending) of `valid`, each moved by `row_of`, which keeps rows in a row in a row.
fn set_nulls_of_rows(vector: &mut Vector, rows: &[u32], valid: &[bool], row_of: impl Fn(u32) -> usize) {
    set_nulls_by(vector, 0, rows.len(), |at| {
        let rows = &rows[at];
        // most often a filter left all of them, and their marks are beside each other
        if rows.len() == 8 && rows[7] - rows[0] == 7 {
            let first = row_of(rows[0]);
            return bits_of(valid[first..first + 8].try_into().expect("8 rows"));
        }
        bits_one_by_one(rows.iter().map(|&row| valid[row_of(row)]))
    });
}

/// Makes those of the `rows` rows from `first` on of a vector of numbers NULL whose bit `valid` leaves out: it gives
/// those of the 8 rows (or fewer at the end) it is asked for, counted from `first`, the first lowest.
fn set_nulls_by(vector: &mut Vector, first: usize, rows: usize, valid: impl Fn(Range<usize>) -> u64) {
    for start in (0..rows).step_by(64) {
        let end = (start + 64).min(rows);
        let mut nulls = 0u64;
        for at in (start..end).step_by(8) {
            let these = at..(at + 8).min(end);
            let all = u64::MAX >> (64 - these.len());
            nulls |= (valid(these) ^ all) << (at - start);
        }
        // (a vector without NULLs gets no mask, which its readers look at first)
        if nulls != 0 {
            let (word, shift) = ((first + start) / 64, (first + start) % 64);
            let entries = vector.validity_mut().entries_mut();
            entries[word] &= !(nulls << shift);
            // those that go into the word after
            if shift > 0 && nulls >> (64 - shift) != 0 {
                entries[word + 1] &= !(nulls >> (64 - shift));
            }
        }
    }
}

/// A bit for each of 8 marks, the first lowest: the product moves the lowest bit of byte `i` to bit `56 + i`.
fn bits_of(marks: [bool; 8]) -> u64 {
    u64::from_le_bytes(marks.map(u8::from)).wrapping_mul(0x0102_0408_1020_4080) >> 56
}

/// [`bits_of`] fewer marks, or marks that are not beside each other.
fn bits_one_by_one(marks: impl Iterator<Item = bool>) -> u64 {
    marks
        .enumerate()
        .fold(0, |bits, (at, mark)| bits | u64::from(mark) << at)
}

impl SegmentAt {
    /// Moves on to the segment that has row `row`; whether that is another one than before.
    fn seek(&mut self, column: &PersistentColumn, row: usize) -> Result<bool> {
        let mut moved = false;
        loop {
            let pointer = column
                .pointers
                .get(self.segment)
                .ok_or_else(|| corrupt("a row past the segments of a column"))?;
            if row < self.start + pointer.tuple_count {
                return Ok(moved);
            }
            self.start += pointer.tuple_count;
            self.segment += 1;
            moved = true;
        }
    }

    /// The rows from `row` on that are in this segment.
    fn left(&self, column: &PersistentColumn, row: usize) -> usize {
        self.start + column.pointers[self.segment].tuple_count - row
    }
}

/// Which of the `rows` rows of `column` have a value; `None` if all have.
fn open_validity(buffer: &BufferManager, column: &PersistentColumn, rows: usize) -> Result<Option<Vec<bool>>> {
    let validity = column
        .validity
        .as_ref()
        .ok_or_else(|| corrupt("a column has no validity"))?;
    // the statistics of the validity segments say whether there are NULLs to read
    if validity.pointers.iter().all(|p| !p.statistics.has_null) {
        check_rows(validity, rows)?;
        return Ok(None);
    }
    scan_validity_column(buffer, validity, rows).map(Some)
}

impl Data {
    /// What to read a column of `rows` rows with, before its first row, and which of the rows have a value; `None` for
    /// one that is read whole.
    fn open(
        buffer: &BufferManager,
        column: &PersistentColumn,
        reading: Reading,
        rows: usize,
    ) -> Result<Option<(Option<Vec<bool>>, Self)>> {
        let data = match reading {
            Reading::Whole => return Ok(None),
            Reading::Fixed(width) => Self::Fixed {
                width,
                at: SegmentAt::default(),
                current: None,
                scratch: Vec::new(),
                decoded: 0..0,
            },
            Reading::Alp(width) => Self::Alp {
                width,
                at: SegmentAt::default(),
                current: None,
            },
            Reading::Dictionary => Self::Dictionary {
                at: SegmentAt::default(),
                current: None,
                entries: None,
            },
            Reading::Array(size, elements) => {
                let element_rows = rows.checked_mul(size).ok_or_else(|| corrupt("an array is too large"))?;
                let Some((validity, data)) = Self::open(buffer, &column.children[0], *elements, element_rows)? else {
                    return Ok(None);
                };
                Self::Array {
                    size,
                    elements: Box::new(Elements { validity, data }),
                }
            }
            Reading::List(elements) => {
                let ends = || Self::Fixed {
                    width: 8,
                    at: SegmentAt::default(),
                    current: None,
                    scratch: Vec::new(),
                    decoded: 0..0,
                };
                check_rows(column, rows)?;
                // the last list ends where the elements of the row group do
                let mut last = Vector::new(LogicalType::UBIGINT, 1);
                if rows > 0 {
                    ends().fill_numbers(buffer, column, rows - 1, 1, &mut last, 0)?;
                }
                let element_rows =
                    usize::try_from(last.data::<u64>()[0]).map_err(|_| corrupt("a list has too many elements"))?;
                let Some((validity, data)) = Self::open(buffer, &column.children[0], *elements, element_rows)? else {
                    return Ok(None);
                };
                Self::List {
                    ends: Box::new(ListEnds {
                        data: ends(),
                        rows: 0..0,
                        ends: Vec::new(),
                        scratch: Vector::new(LogicalType::UBIGINT, 0),
                        elements: element_rows,
                    }),
                    elements: Box::new(Elements { validity, data }),
                }
            }
            Reading::Struct(fields) => {
                let mut children = Vec::with_capacity(fields.len());
                for (field, child) in fields.into_iter().zip(&column.children) {
                    let Some((validity, data)) = Self::open(buffer, child, field, rows)? else {
                        return Ok(None);
                    };
                    children.push(Elements { validity, data });
                }
                Self::Struct(children)
            }
            // (its NULLs come with its values)
            Reading::WholeChild => return Ok(Some((None, Self::WholeChild { rows, values: None }))),
        };
        // (an ARRAY and a STRUCT have no segments of their own)
        if !matches!(data, Self::Array { .. } | Self::Struct(_)) {
            check_rows(column, rows)?;
        }
        Ok(Some((open_validity(buffer, column, rows)?, data)))
    }

    /// Rows `first..first + count` of `column` into the rows of `vector` from `at` on, which are valid before; the
    /// elements of LISTs go after those its child has. The rows come after those read before. `validity` says which rows
    /// of `column` have a value.
    #[allow(clippy::too_many_arguments, reason = "a column, its rows and where they go")]
    fn fill(
        &mut self,
        buffer: &BufferManager,
        column: &PersistentColumn,
        validity: Option<&[bool]>,
        first: usize,
        count: usize,
        vector: &mut Vector,
        at: usize,
    ) -> Result<()> {
        if count == 0 {
            return Ok(());
        }
        let valid = validity.map(|validity| &validity[first..first + count]);
        match self {
            Self::Array { size, elements } => {
                let size = *size;
                elements.fill(
                    buffer,
                    &column.children[0],
                    first * size..(first + count) * size,
                    vector.array_child_mut(),
                    at * size,
                )?;
            }
            Self::Struct(fields) => {
                let children = vector.struct_children_mut();
                for ((field, column), child) in fields.iter_mut().zip(&column.children).zip(children) {
                    field.fill(buffer, column, first..first + count, child, at)?;
                }
            }
            Self::List { ends, elements } => {
                ends.read(buffer, column, first..first + count)?;
                let from = ends.elements_of(first..first + count);
                let filled = vector.list_size();
                // each list starts where the one before it ends
                let mut start = from.start;
                let entries = &mut vector.data_mut::<ListEntry>()[at..at + count];
                for (row, entry) in (first..).zip(entries) {
                    let end = ends.start_of(row + 1);
                    *entry = ListEntry {
                        offset: (filled + start - from.start) as u64,
                        length: (end - start) as u64,
                    };
                    start = end;
                }
                vector.set_list_size(filled + from.len());
                elements.fill(buffer, &column.children[0], from, vector.list_child_mut(), filled)?;
                if let Some(valid) = valid {
                    set_nulls_from(vector, at, valid);
                }
                return Ok(());
            }
            Self::Dictionary {
                at: segment,
                current,
                entries,
            } => {
                *entries = None;
                let ty = vector.logical_type().clone();
                let rows = dictionary_rows((buffer, column, &ty), validity, (segment, current), first, count, None)?;
                // the strings themselves stay where they were decoded, which the vector keeps alive
                vector.copy_range_from(&rows, 0, count, at, StringCopy::Reference);
                return Ok(());
            }
            Self::WholeChild { rows, values } => {
                let values = match values {
                    Some(values) => values,
                    None => values.insert(scan_table_column(buffer, column, vector.logical_type(), *rows)?),
                };
                vector.copy_range_from(values, first, count, at, StringCopy::Reference);
                return Ok(());
            }
            Self::Fixed { .. } | Self::Alp { .. } => {
                self.fill_numbers(buffer, column, first, count, vector, at)?;
                if let Some(valid) = valid {
                    set_nulls_from(vector, at, valid);
                }
                return Ok(());
            }
            Self::Whole(_) => unreachable!("a column read whole"),
        }
        // the elements of a NULL ARRAY and the fields of a NULL STRUCT are NULL too
        for (row, _) in valid.into_iter().flatten().enumerate().filter(|(_, valid)| !**valid) {
            vector.set_null(at + row, true);
        }
        Ok(())
    }

    /// How many values rows `rows` of `column` have, a string as [`VALUES_PER_STRING`], those of nested ones counted in
    /// their innermost elements, and of a STRUCT as many as a field of it has on average. The rows come after those read
    /// before.
    fn value_count(&mut self, buffer: &BufferManager, column: &PersistentColumn, rows: Range<usize>) -> Result<usize> {
        match self {
            _ if rows.is_empty() => Ok(0),
            Self::Array { size, elements } => {
                let elements_of = rows.start * *size..rows.end * *size;
                elements.data.value_count(buffer, &column.children[0], elements_of)
            }
            Self::List { ends, elements } => {
                ends.read(buffer, column, rows.clone())?;
                let elements_of = ends.elements_of(rows);
                elements.data.value_count(buffer, &column.children[0], elements_of)
            }
            Self::Struct(fields) => {
                let mut total = 0;
                for (field, column) in fields.iter_mut().zip(&column.children) {
                    total += field.data.value_count(buffer, column, rows.clone())?;
                }
                Ok(total / fields.len().max(1))
            }
            Self::Dictionary { .. } => Ok(rows.len() * VALUES_PER_STRING),
            _ => Ok(rows.len()),
        }
    }

    /// The values of rows `first..first + count` of `column`, of numbers, into the rows of `vector` from `at` on.
    /// Whether they are all of one RLE run.
    fn fill_numbers(
        &mut self,
        buffer: &BufferManager,
        column: &PersistentColumn,
        first: usize,
        count: usize,
        vector: &mut Vector,
        at: usize,
    ) -> Result<bool> {
        let mut one_run = false;
        let mut filled = 0;
        match self {
            Self::Fixed {
                width,
                at: segment_at,
                current,
                scratch,
                decoded,
            } => {
                let width = *width;
                let target = &mut vector.number_bytes_mut()[at * width..(at + count) * width];
                while filled < count {
                    let row = first + filled;
                    if segment_at.seek(column, row)? {
                        *current = None;
                        *decoded = 0..0;
                    }
                    let pointer = &column.pointers[segment_at.segment];
                    let n = (count - filled).min(segment_at.left(column, row));
                    let local = row - segment_at.start;
                    let out = &mut target[filled * width..(filled + n) * width];
                    let segment_now = match current {
                        Some(segment_now) => segment_now,
                        None => current.insert(FixedSegment::open(buffer, pointer, width)?),
                    };
                    match segment_now {
                        FixedSegment::Constant(value) => {
                            for slot in out.chunks_exact_mut(width) {
                                slot.copy_from_slice(&value[..width]);
                            }
                        }
                        FixedSegment::Uncompressed(block, offset) => {
                            let bytes = block
                                .get(*offset + local * width..*offset + (local + n) * width)
                                .ok_or_else(|| {
                                    corrupted(
                                        "Corrupted fixed-size segment: array count extends past the end of the segment",
                                    )
                                })?;
                            out.copy_from_slice(bytes);
                        }
                        FixedSegment::Rle(rle) => {
                            rle.scan(local..local + n, out)?;
                            one_run = n == count && rle.one_run(&(local..local + n));
                        }
                        FixedSegment::BitPacked(block, offset) => scan_bitpacking_rows(
                            &block[*offset..],
                            pointer.tuple_count,
                            width,
                            local..local + n,
                            scratch,
                            decoded,
                            out,
                        )?,
                    }
                    filled += n;
                }
            }
            Self::Alp {
                width,
                at: segment_at,
                current,
            } => {
                let width = *width;
                while filled < count {
                    let row = first + filled;
                    if segment_at.seek(column, row)? {
                        *current = None;
                    }
                    let n = (count - filled).min(segment_at.left(column, row));
                    let local = row - segment_at.start;
                    let segment_now = match current {
                        Some(segment_now) => segment_now,
                        None => {
                            let pointer = &column.pointers[segment_at.segment];
                            current.insert(match width {
                                8 => AlpSegment::open::<f64>(buffer, pointer)?,
                                _ => AlpSegment::open::<f32>(buffer, pointer)?,
                            })
                        }
                    };
                    let target = at + filled..at + filled + n;
                    match width {
                        8 => segment_now.fill(local..local + n, &mut vector.data_mut::<f64>()[target])?,
                        _ => segment_now.fill(local..local + n, &mut vector.data_mut::<f32>()[target])?,
                    }
                    filled += n;
                }
            }
            _ => unreachable!("a column of numbers"),
        }
        Ok(one_run)
    }
}

impl Elements {
    /// [`Data::fill`] of rows `rows` of `column`.
    fn fill(
        &mut self,
        buffer: &BufferManager,
        column: &PersistentColumn,
        rows: Range<usize>,
        vector: &mut Vector,
        at: usize,
    ) -> Result<()> {
        let validity = self.validity.as_deref();
        self.data
            .fill(buffer, column, validity, rows.start, rows.len(), vector, at)
    }
}

/// Rows `first..first + count` of a column of DICT_FSST strings, or with `keep` only those of them (ascending offsets):
/// a dictionary vector of its own, with the strings these rows have. `at` is where the reader is, with its segment.
fn dictionary_rows(
    (buffer, column, ty): (&BufferManager, &PersistentColumn, &LogicalType),
    validity: Option<&[bool]>,
    (at, current): (&mut SegmentAt, &mut Option<Box<DictFsstSegment>>),
    first: usize,
    count: usize,
    keep: Option<&[u32]>,
) -> Result<Vector> {
    let kept = keep.map_or(count, <[u32]>::len);
    // the room for the text is made once the first segment is open, below
    let mut entries = StringRows::with_capacities(kept + 1, 0);
    // entry 0 is the NULL
    entries.push_empty(1);
    let mut selection: Vec<u32> = Vec::with_capacity(kept);
    let mut piece: Vec<u32> = Vec::new();
    let mut kept_at = 0;
    let mut filled = 0;
    while filled < count {
        let row = first + filled;
        if at.seek(column, row)? {
            *current = None;
        }
        let n = (count - filled).min(at.left(column, row));
        let local = row - at.start;
        let reader = match current {
            Some(reader) => reader,
            None => {
                let pointer = &column.pointers[at.segment];
                current.insert(Box::new(DictFsstSegment::open(
                    segment(buffer, pointer)?,
                    pointer.offset,
                    pointer.tuple_count,
                )?))
            }
        };
        if filled == 0 {
            entries.reserve_bytes_total(reader.text_estimate(kept));
        }
        match keep {
            Some(keep) => {
                piece.clear();
                while kept_at < keep.len() && (keep[kept_at] as usize) < filled + n {
                    piece.push(keep[kept_at] - filled as u32);
                    kept_at += 1;
                }
                if !piece.is_empty() {
                    reader.rows_onto(local..local + n, Some(&piece), &mut entries, &mut selection)?;
                }
            }
            None => reader.rows_onto(local..local + n, None, &mut entries, &mut selection)?,
        }
        filled += n;
        // room for the text of all the rows at once, as the first segment's codes promise it and then
        // as long per row as that of those so far, rather than the buffer reallocated and copied as it
        // grows (TPC-H Q13 reads o_comment 16 vectors at a time: a few segments, 1.6 MB of text)
        let (done, all) = match keep {
            Some(_) => (kept_at, kept),
            None => (filled, count),
        };
        if done > 0 && done < all {
            entries.reserve_bytes_total(entries.byte_len() / done * all * 9 / 8);
        }
    }
    if let Some(validity) = validity {
        for (position, slot) in selection.iter_mut().enumerate() {
            let row = first + keep.map_or(position, |keep| keep[position] as usize);
            if !validity[row] {
                *slot = 0;
            }
        }
    }
    let mut dictionary = Vector::new(ty.clone(), entries.len());
    let (bytes, ends) = entries.into_parts();
    dictionary.set_strs_owned(bytes, &ends);
    // (without NULLs no row has entry 0, and a copy of the rows need not look at each one's validity)
    if validity.is_some() {
        dictionary.set_null(0, true);
    }
    dictionary.slice(&SelectionVector::from_vec(selection), kept);
    Ok(dictionary)
}

/// How a [`ColumnReader`] reads a column.
enum Reading {
    /// numbers of this width, from the file's bytes
    Fixed(usize),
    Dictionary,
    /// floats of this width
    Alp(usize),
    /// ARRAYs of this size, whose elements are read as given
    Array(usize, Box<Reading>),
    /// LISTs whose elements are read as given
    List(Box<Reading>),
    /// STRUCTs whose fields are read as given
    Struct(Vec<Reading>),
    /// elements or fields decoded at once, of a column that is not
    WholeChild,
    Whole,
}

impl Reading {
    fn of(column: &PersistentColumn, ty: &LogicalType) -> Self {
        let physical = ty.physical_type();
        if column.spatial || ty.id() == LogicalTypeId::Variant {
            return Self::Whole;
        }
        let child = |place: usize, ty: Option<&LogicalType>| match (column.children.get(place), ty) {
            (Some(child), Some(ty)) => Self::of_child(child, ty),
            _ => None,
        };
        match physical {
            PhysicalType::Array => {
                return match (child(0, ty.child_type()), ty.array_size()) {
                    (Some(elements), Some(size)) => Self::Array(size as usize, Box::new(elements)),
                    _ => Self::Whole,
                };
            }
            PhysicalType::List => {
                let ends = column.pointers.iter().all(|p| fixed_compression(p.compression));
                return match child(0, ty.child_type()) {
                    Some(elements) if ends => Self::List(Box::new(elements)),
                    _ => Self::Whole,
                };
            }
            PhysicalType::Struct => {
                let types = ty.struct_children();
                let fields = types.iter().enumerate().map(|(place, (_, ty))| child(place, Some(ty)));
                return match fields.collect::<Option<Vec<_>>>() {
                    Some(fields) if column.children.len() == fields.len() => Self::Struct(fields),
                    _ => Self::Whole,
                };
            }
            _ => {}
        }
        let compressed_as = |wanted: fn(u8) -> bool| column.pointers.iter().all(|p| wanted(p.compression));
        match fixed_width(physical) {
            Some(width) if numbers_as_in_file(physical) && compressed_as(fixed_compression) => Self::Fixed(width),
            Some(width)
                if matches!(physical, PhysicalType::Float | PhysicalType::Double)
                    && !column.pointers.is_empty()
                    && compressed_as(|compression| matches!(compression, COMPRESSION_ALP | COMPRESSION_ALPRD)) =>
            {
                Self::Alp(width)
            }
            None if physical == PhysicalType::Varchar && dictionary_column(column) => Self::Dictionary,
            _ => Self::Whole,
        }
    }

    /// How elements or a field of type `ty` are read, which can be decoded whole where the column around them is not;
    /// `None` where that has to be read whole too.
    fn of_child(column: &PersistentColumn, ty: &LogicalType) -> Option<Self> {
        match Self::of(column, ty) {
            Self::Whole => {
                let physical = ty.physical_type();
                let value = fixed_width(physical).is_some() || physical == PhysicalType::Varchar;
                (value && !column.spatial && ty.id() != LogicalTypeId::Variant).then_some(Self::WholeChild)
            }
            reading => Some(reading),
        }
    }

    /// Whether the column, or some of the elements or fields in it, are decoded at once.
    fn decodes_whole(&self) -> bool {
        match self {
            Self::Whole | Self::WholeChild => true,
            Self::Array(_, elements) | Self::List(elements) => elements.decodes_whole(),
            Self::Struct(fields) => fields.iter().any(Self::decodes_whole),
            Self::Fixed(_) | Self::Dictionary | Self::Alp(_) => false,
        }
    }
}

/// Whether numbers compressed so are read as [`Reading::Fixed`].
fn fixed_compression(compression: u8) -> bool {
    matches!(
        compression,
        COMPRESSION_BITPACKING | COMPRESSION_UNCOMPRESSED | COMPRESSION_CONSTANT | COMPRESSION_RLE
    )
}

/// [`crate::catalog::TableSource::part_starts`] of a group of `rows` rows with these columns. Where the column of
/// strings with the most segments has enough of them, the parts start at the vectors where its segments do, so that each
/// part decodes the dictionaries of its segments whole, as a reader of the group does. With fewer segments the parts are
/// as long as each other, and a part of a segment decodes the strings of its rows ([`ColumnReader::read_part`]). Numbers
/// are decoded from any vector on.
pub(super) fn part_starts(columns: &[(StoredColumn, &LogicalType)], rows: usize, parts: usize) -> Option<Vec<usize>> {
    let mut strings: Option<&PersistentColumn> = None;
    for (column, ty) in columns {
        match Reading::of(column, ty) {
            // (each part would decode it)
            reading if reading.decodes_whole() => return None,
            Reading::Dictionary if strings.is_none_or(|most| most.pointers.len() < column.pointers.len()) => {
                strings = Some(&**column);
            }
            _ => {}
        }
    }
    let vectors = rows.div_ceil(STANDARD_VECTOR_SIZE);
    let mut starts: Vec<usize> = (0..parts).map(|part| part * vectors / parts).collect();
    if let Some(column) = strings.filter(|column| column.pointers.len() >= parts) {
        // the vector each segment starts in
        let mut row = 0;
        let segments: Vec<usize> = column
            .pointers
            .iter()
            .map(|pointer| {
                let vector = row / STANDARD_VECTOR_SIZE;
                row += pointer.tuple_count;
                vector
            })
            .collect();
        for start in &mut starts {
            *start = *segments.iter().min_by_key(|segment| segment.abs_diff(*start))?;
        }
    }
    let mut starts: Vec<usize> = starts.into_iter().map(|vector| vector * STANDARD_VECTOR_SIZE).collect();
    starts.push(rows);
    Some(starts)
}

impl ColumnReader {
    pub(super) fn new(buffer: Arc<BufferManager>, column: StoredColumn, ty: &LogicalType, rows: usize) -> Result<Self> {
        let (mut validity, data) = match Data::open(&buffer, &column, Reading::of(&column, ty), rows)? {
            Some(opened) => opened,
            None => (None, Data::Whole(None)),
        };
        // the fields of a NULL STRUCT are NULL, whatever is stored of them
        for around in column.around() {
            if let Some(valid) = open_validity(&buffer, around, rows)? {
                validity = Some(match validity {
                    Some(own) => own.iter().zip(&valid).map(|(own, valid)| *own && *valid).collect(),
                    None => valid,
                });
            }
        }
        Ok(Self {
            buffer,
            column,
            ty: ty.clone(),
            holds_enums: super::checked_values::holds_enums(ty),
            rows,
            part: 0..rows,
            next: 0,
            validity,
            data,
            cache: VectorCache::default(),
        })
    }

    /// `Scan`: the next `count` rows.
    pub(super) fn scan(&mut self, count: usize) -> Result<Vector> {
        let vector = self.read(count, None)?;
        self.checked(vector, count)
    }

    /// `vector` of `count` rows, if its ENUMs have values of their types.
    fn checked(&self, vector: Vector, count: usize) -> Result<Vector> {
        if self.holds_enums {
            super::checked_values::check_enums(&vector, count)?;
        }
        Ok(vector)
    }

    /// The next `count` rows, or with `keep` only those of them (ascending offsets), as a vector of only those.
    fn read(&mut self, count: usize, kept_rows: Option<Vec<u32>>) -> Result<Vector> {
        let keep = kept_rows.as_deref();
        if self.next + count > self.rows {
            return Err(corrupt("a scan past the rows of a row group"));
        }
        let first = self.next;
        if let (Some(keep), Data::Fixed { .. }) = (keep, &self.data) {
            let vector = self.select_fixed(keep, first as u32)?;
            self.next += count;
            return Ok(vector);
        }
        let mut vector = match &mut self.data {
            Data::WholeChild { .. } => unreachable!("a column of its own is read whole as one"),
            Data::Whole(whole) => {
                let whole = match whole {
                    Some(whole) => whole,
                    None => {
                        let mut read = scan_table_column(&self.buffer, &self.column, &self.ty, self.rows)?;
                        // (its own NULLs come with its values; these are of the STRUCTs around it)
                        if let Some(valid) = &self.validity {
                            for (row, _) in valid.iter().enumerate().filter(|(_, valid)| !**valid) {
                                read.set_null(row, true);
                            }
                        }
                        whole.insert(read)
                    }
                };
                let mut vector = whole.clone();
                match keep {
                    Some(keep) => {
                        let rows = keep.iter().map(|&k| first as u32 + k).collect();
                        vector.slice(&SelectionVector::from_vec(rows), keep.len());
                    }
                    None => {
                        let rows = (first as u32..(first + count) as u32).collect();
                        vector.slice(&SelectionVector::from_vec(rows), count);
                    }
                }
                self.next += count;
                return Ok(vector);
            }
            Data::Fixed { .. } | Data::Alp { .. } => {
                let mut vector = self.cache.take(&self.ty, count.max(STANDARD_VECTOR_SIZE));
                let one_run = self
                    .data
                    .fill_numbers(&self.buffer, &self.column, first, count, &mut vector, 0)?;
                // `CanEmitConstantVector`: a whole vector of one RLE run is a constant
                let constant = one_run && count == STANDARD_VECTOR_SIZE;
                let all_valid = self
                    .validity
                    .as_ref()
                    .is_none_or(|validity| validity[first..first + count].iter().all(|valid| *valid));
                if constant && keep.is_none() && all_valid {
                    self.next += count;
                    let mut vector = vector;
                    vector.set_constant();
                    return Ok(vector);
                }
                vector
            }
            Data::Array { .. } | Data::List { .. } | Data::Struct(_) => {
                // `ArrayColumnData::Select`: the runs of rows beside each other are read one by one, and the elements
                // between them skipped, if they are few for the elements that all rows have; else all rows are read.
                // A vector at a time, though the kept rows may be of many: what is decoded for all rows of one stays in
                // the thread's cache, where that of ten falls out of it, and more so the more threads decode
                let kept = keep.map_or(count, <[u32]>::len);
                let pieces = match keep {
                    Some(_) => count.div_ceil(STANDARD_VECTOR_SIZE),
                    _ => 1,
                };
                let mut vector = Vector::new(self.ty.clone(), kept.max(1));
                let (column, validity) = (&self.column, self.validity.as_deref());
                let fill = |data: &mut Data, rows: Range<usize>, vector: &mut Vector, at: usize| {
                    data.fill(&self.buffer, column, validity, rows.start, rows.len(), vector, at)
                };
                let mut from = 0;
                for piece in 0..pieces {
                    let start = piece * STANDARD_VECTOR_SIZE;
                    let end = if piece + 1 == pieces {
                        count
                    } else {
                        start + STANDARD_VECTOR_SIZE
                    };
                    let all = first + start..first + end;
                    let Some(keep) = keep else {
                        fill(&mut self.data, all, &mut vector, 0)?;
                        break;
                    };
                    let to = from + keep[from..].partition_point(|&row| (row as usize) < end);
                    let (rows, at) = (&keep[from..to], from);
                    from = to;
                    if rows.is_empty() {
                        continue;
                    }
                    let values = self.data.value_count(&self.buffer, column, all.clone())?;
                    let few = (values / VALUES_PER_RUN).max(1);
                    let runs = || rows.chunk_by(|row, next| row + 1 == *next);
                    if runs().take(few + 1).count() <= few {
                        let mut at = at;
                        for run in runs() {
                            let start = first + run[0] as usize;
                            fill(&mut self.data, start..start + run.len(), &mut vector, at)?;
                            at += run.len();
                        }
                        continue;
                    }
                    let mut decoded = Vector::new(self.ty.clone(), all.len());
                    fill(&mut self.data, all, &mut decoded, 0)?;
                    let kept_here = SelectionVector::from_vec(rows.iter().map(|&row| row - start as u32).collect());
                    if pieces > 1 {
                        // with texts of its own, so that those decoded go with the vector
                        vector.copy_from(&decoded, &kept_here, rows.len(), at, StringCopy::Deep);
                        continue;
                    }
                    vector = decoded;
                    vector.slice(&kept_here, kept);
                    // of few rows kept a vector of their own, as of numbers below
                    if kept * 2 < count {
                        vector.flatten(kept);
                    }
                }
                self.next += count;
                return Ok(vector);
            }
            Data::Dictionary {
                at,
                current,
                entries: whole,
            } => {
                let kept = keep.map_or(count, <[u32]>::len);
                if at.seek(&self.column, first)? {
                    *current = None;
                    *whole = None;
                }
                // rows of one segment, most of them read or of a small dictionary: a slice of the segment's whole
                // dictionary, decoded once for all its rows, as C++ scans it, rather than a dictionary of their own
                if count <= at.left(&self.column, first) {
                    let local = first - at.start;
                    let segment_rows = at.start..at.start + self.column.pointers[at.segment].tuple_count;
                    let part_rows =
                        (self.part.end.min(segment_rows.end)).saturating_sub(self.part.start.max(segment_rows.start));
                    let reader = match current {
                        Some(reader) => reader,
                        None => {
                            let pointer = &self.column.pointers[at.segment];
                            current.insert(Box::new(DictFsstSegment::open(
                                segment(&self.buffer, pointer)?,
                                pointer.offset,
                                pointer.tuple_count,
                            )?))
                        }
                    };
                    // of a part of the segment, only if the part has a row for each string (entry 0 is the NULL's):
                    // the threads that read the other parts decode the dictionary too
                    let shared = part_rows + 1 < reader.entry_count();
                    if reader.entry_count() <= SMALL_DICTIONARY || kept * 2 >= count && !shared {
                        let (dictionary, cache) = match whole {
                            Some(dictionary) => dictionary,
                            None => {
                                let entries = reader.all_entries()?;
                                let mut dictionary = Vector::new(self.ty.clone(), entries.len());
                                let (bytes, ends) = entries.into_parts();
                                dictionary.set_strs_owned(bytes, &ends);
                                dictionary.set_null(0, true);
                                let cache = DictionaryHashes::with_uses(dictionary.capacity(), part_rows);
                                whole.insert((dictionary, cache))
                            }
                        };
                        let mut selection: Vec<u32> = match keep {
                            Some(keep) => reader.kept_indices(local..local + count, keep)?,
                            None => reader.indices(local..local + count)?.to_vec(),
                        };
                        if let Some(validity) = &self.validity {
                            for (position, slot) in selection.iter_mut().enumerate() {
                                let row = first + keep.map_or(position, |keep| keep[position] as usize);
                                if !validity[row] {
                                    *slot = 0;
                                }
                            }
                        }
                        let mut vector = dictionary.clone();
                        vector.slice(&SelectionVector::from_vec(selection), kept);
                        vector.set_dictionary_hashes(Arc::clone(cache));
                        self.next += count;
                        return Ok(vector);
                    }
                }
                let columns = (&*self.buffer, &*self.column, &self.ty);
                let vector = dictionary_rows(columns, self.validity.as_deref(), (at, current), first, count, keep)?;
                // (the strings of the segment the rows started in)
                if at.start > first {
                    *whole = None;
                }
                self.next += count;
                return Ok(vector);
            }
        };
        // numbers with NULLs of which only some are kept: those laid out, and only their marks read
        if let (Some(validity), Some(keep)) = (&self.validity, keep) {
            self.cache.keep(&vector);
            let kept = keep.len();
            vector.slice(&SelectionVector::from_vec(keep.to_vec()), kept);
            vector.flatten(kept);
            set_nulls_of_rows(&mut vector, keep, validity, |row| first + row as usize);
            self.next += count;
            return Ok(vector);
        }
        if let Some(validity) = &self.validity {
            set_nulls(&mut vector, &validity[first..first + count]);
        }
        self.cache.keep(&vector);
        if let Some(keep) = kept_rows {
            let kept = keep.len();
            vector.slice(&SelectionVector::from_vec(keep), kept);
            // of few rows kept, a vector of their own, so that what holds on to them doesn't keep all the rows
            if kept * 2 < count {
                vector.flatten(kept);
            }
        }
        self.next += count;
        Ok(vector)
    }
}

/// Of a nested column, how many values a window has to have for each run of rows a filter keeps, for the runs to be read
/// one by one rather than all of the window.
const VALUES_PER_RUN: usize = 4096;

/// How many numbers a string counts as there, as it takes much longer to decode: with 128, strings of 8, 30 and 200 bytes
/// are read on their own only where that isn't slower than all of the window on one thread.
const VALUES_PER_STRING: usize = 128;

/// The entries of a DICT_FSST dictionary up to which a scan reads its rows as a slice of the whole dictionary however
/// few of them it keeps: decoding a dictionary of few strings once for the segment costs less than mapping each row
/// onto entries of its own.
const SMALL_DICTIONARY: usize = 1024;

impl ColumnReader {
    /// Of numbers, rows `rows` (ascending; row `row` is the group's row `row + delta`, wrapping), most of the rows
    /// they span: a flat vector of them (`ColumnData::SelectVector`), each segment's rows written where they go, those
    /// of a bit-packed segment as its groups are unpacked (`BitpackingSelect`).
    fn select_fixed(&mut self, rows: &[u32], delta: u32) -> Result<Vector> {
        let Data::Fixed { width, at, current, .. } = &mut self.data else {
            unreachable!("a column of numbers");
        };
        let width = *width;
        let row_of = |row: u32| row.wrapping_add(delta) as usize;
        // (room for about the rows there are, as a new vector's is zeroed)
        let mut vector = self.cache.take(&self.ty, rows.len().next_power_of_two().max(64));
        let target = vector.number_bytes_mut();
        let mut from = 0;
        while from < rows.len() {
            if at.seek(&self.column, row_of(rows[from]))? {
                *current = None;
            }
            let pointer = &self.column.pointers[at.segment];
            let end = at.start + pointer.tuple_count;
            let to = from + rows[from..].partition_point(|&row| row_of(row) < end);
            let (local, local_delta) = (&rows[from..to], delta.wrapping_sub(at.start as u32));
            let out = &mut target[from * width..to * width];
            from = to;
            let segment_now = match current {
                Some(segment_now) => segment_now,
                None => current.insert(FixedSegment::open(&self.buffer, pointer, width)?),
            };
            match segment_now {
                FixedSegment::Constant(value) => {
                    for slot in out.chunks_exact_mut(width) {
                        slot.copy_from_slice(&value[..width]);
                    }
                }
                FixedSegment::Uncompressed(block, offset) => {
                    let values = &block[*offset..];
                    for (slot, &row) in out.chunks_exact_mut(width).zip(local) {
                        let at = row.wrapping_add(local_delta) as usize * width;
                        slot.copy_from_slice(values.get(at..at + width).ok_or_else(|| {
                            corrupted("Corrupted fixed-size segment: array count extends past the end of the segment")
                        })?);
                    }
                }
                FixedSegment::Rle(rle) => rle.select(local, local_delta, out)?,
                FixedSegment::BitPacked(block, offset) => {
                    select_bitpacking_rows(&block[*offset..], pointer.tuple_count, width, local, local_delta, out)?
                }
            }
        }
        if let Some(validity) = &self.validity {
            set_nulls_of_rows(&mut vector, rows, validity, row_of);
        }
        self.cache.keep(&vector);
        Ok(vector)
    }
}

impl ColumnVectors for ColumnReader {
    fn read_part(&mut self, rows: Range<usize>) {
        self.part = rows;
    }

    fn select(&mut self, window: Range<usize>, rows: &[u32]) -> Result<Vector> {
        if window.start < self.next {
            return Err(corrupt("a column read backwards"));
        }
        // `Skip`: the rows before the window aren't decoded
        self.next = window.start;
        if rows.len() == window.len() {
            return self.scan(window.len());
        }
        // numbers: those rows selected as they are decoded, given as rows of the group
        if matches!(self.data, Data::Fixed { .. }) {
            let vector = self.select_fixed(rows, 0)?;
            self.next = window.end;
            return self.checked(vector, rows.len());
        }
        let keep: Vec<u32> = rows.iter().map(|&row| row - window.start as u32).collect();
        let vector = self.read(window.len(), Some(keep))?;
        self.checked(vector, rows.len())
    }
}

/// The rows of a row group with no deleted rows, a vector of each column at a time.
pub(super) struct GroupReader {
    pub(super) readers: Vec<ColumnReader>,
    pub(super) rows: usize,
    pub(super) next: usize,
}

impl GroupVectors for GroupReader {
    fn next_chunk(&mut self) -> Result<Option<DataChunk>> {
        if self.next >= self.rows {
            return Ok(None);
        }
        let count = STANDARD_VECTOR_SIZE.min(self.rows - self.next);
        let columns = self
            .readers
            .iter_mut()
            .map(|reader| reader.scan(count))
            .collect::<Result<Vec<_>>>()?;
        self.next += count;
        Ok(Some(DataChunk::from_columns(columns, count)))
    }

    fn rows(&self) -> usize {
        self.rows
    }

    fn read_part(&mut self, rows: Range<usize>) -> Result<()> {
        if rows.start < self.next || rows.end > self.rows {
            return Err(corrupt("a row group read backwards, or past its rows"));
        }
        for reader in &mut self.readers {
            reader.next = rows.start;
            reader.part = rows.clone();
        }
        self.next = rows.start;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_become_the_nulls_of_the_rows() {
        let marks: Vec<bool> = (0..1000usize)
            .map(|row| row / 90 % 3 != 1 && !row.is_multiple_of(11))
            .collect();
        let bytes: Vec<u8> = (marks.chunks(8))
            .map(|marks| bits_one_by_one(marks.iter().copied()) as u8)
            .chain([0; 8])
            .collect();
        for count in [0, 5, 8, 64, 70, 999, 1000] {
            let mut read = vec![false];
            super::super::compression::scan_validity(&bytes, count, &mut read).unwrap();
            assert_eq!(read[1..], marks[..count]);

            let mut vector = Vector::new(LogicalType::INTEGER, 1000);
            set_nulls(&mut vector, &marks[..count]);
            assert!((0..1000).all(|row| vector.validity().is_valid(row) == (row >= count || marks[row])));

            // all rows, most, and few, as rows of a table that starts 7 before
            for left_out in [1000, 9, 2] {
                let rows: Vec<u32> = (0..count as u32)
                    .filter(|row| row % left_out != 1)
                    .map(|row| row + 7)
                    .collect();
                let mut vector = Vector::new(LogicalType::INTEGER, 1000);
                set_nulls_of_rows(&mut vector, &rows, &marks, |row| row as usize - 7);
                assert!(
                    (rows.iter().enumerate())
                        .all(|(at, &row)| { vector.validity().is_valid(at) == marks[row as usize - 7] })
                );
            }
        }
        let mut vector = Vector::new(LogicalType::INTEGER, 100);
        set_nulls(&mut vector, &[true; 100]);
        assert!(vector.validity().all_valid());
    }

    #[test]
    fn marks_become_the_nulls_of_rows_further_on() {
        let marks: Vec<bool> = (0..200usize).map(|row| row % 3 != 1 && row / 70 != 1).collect();
        for first in [0, 1, 63, 64, 100, 127] {
            for count in [0, 1, 7, 64, 65, 200] {
                let mut vector = Vector::new(LogicalType::INTEGER, 400);
                set_nulls_from(&mut vector, first, &marks[..count]);
                for row in 0..400 {
                    let valid = row < first || row >= first + count || marks[row - first];
                    assert_eq!(
                        vector.validity().is_valid(row),
                        valid,
                        "row {row} of {count} from {first}"
                    );
                }
            }
        }
    }

    /// The ends of lists as a file has them: read in windows, also ones that skip rows, and refused where they are
    /// damaged, before there is a vector for the elements they promise.
    #[test]
    fn ends_of_lists_are_read_and_checked() {
        let directory = std::env::temp_dir().join(format!("pintail-list-ends-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let blocks = Arc::new(
            super::super::block_manager::SingleFileBlockManager::create(
                &directory.join("b.db"),
                16384,
                pintaildb_common::serializer::StorageVersion::DEFAULT,
                None,
            )
            .unwrap(),
        );
        let size = blocks.block_size();
        // the list of row i has i % 3 elements
        let ends: Vec<u64> = (0..100u64)
            .scan(0, |end, row| {
                *end += row % 3;
                Some(*end)
            })
            .collect();
        let elements = ends[99] as usize;
        let changed = |row: usize, end: u64| {
            let mut ends = ends.clone();
            ends[row] = end;
            ends
        };
        let written = [
            ends.clone(),
            changed(50, 3),
            changed(99, 1 << 40),
            changed(99, u64::MAX),
        ];
        for (id, ends) in written.iter().enumerate() {
            let mut bytes: Vec<u8> = ends.iter().flat_map(|end| end.to_le_bytes()).collect();
            bytes.resize(size, 0);
            blocks.write_block(id as u64, &bytes).unwrap();
        }
        let buffer = BufferManager::new(blocks, super::super::buffer_pool::BufferPool::new(1 << 20));
        // two segments, of 60 rows and of 40
        let column = |block: usize| PersistentColumn {
            pointers: [(60, 0), (40, 60 * 8)]
                .into_iter()
                .map(|(tuple_count, offset)| super::super::table_data::DataPointer {
                    tuple_count,
                    block_id: block as i64,
                    offset,
                    compression: COMPRESSION_UNCOMPRESSED,
                    statistics: Default::default(),
                    overflow_blocks: Vec::new(),
                })
                .collect(),
            validity: None,
            children: Vec::new(),
            shredded_type: None,
            spatial: false,
            list_lengths: None,
        };
        let reader = || ListEnds {
            data: Data::Fixed {
                width: 8,
                at: SegmentAt::default(),
                current: None,
                scratch: Vec::new(),
                decoded: 0..0,
            },
            rows: 0..0,
            ends: Vec::new(),
            scratch: Vector::new(LogicalType::UBIGINT, 0),
            elements,
        };
        let start = |row: usize| row.checked_sub(1).map_or(0, |before| ends[before] as usize);
        for windows in [
            vec![0..50, 50..100],
            vec![0..1, 1..2, 2..60, 60..100],
            vec![0..61, 61..62, 90..100],
            vec![1..3, 5..7, 60..61, 62..100],
            // rows among those of the window before
            vec![10..70, 10..11, 40..70, 70..80],
        ] {
            let mut reader = reader();
            for rows in windows {
                reader.read(&buffer, &column(0), rows.clone()).unwrap();
                for row in rows.clone() {
                    assert_eq!(reader.elements_of(row..row + 1), start(row)..start(row + 1));
                }
                assert_eq!(reader.elements_of(rows.clone()), start(rows.start)..start(rows.end));
            }
        }
        for (block, error) in [
            (1, "later offset is smaller"),
            (2, "exceeds the child column count"),
            (3, "exceeds the child column count"),
        ] {
            let message = reader().read(&buffer, &column(block), 0..100).unwrap_err().to_string();
            assert!(message.contains(error), "{message}");
        }
        let _ = std::fs::remove_dir_all(&directory);
    }
}
