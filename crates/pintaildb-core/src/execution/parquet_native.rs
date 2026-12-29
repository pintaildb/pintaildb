//! PintailDB's own decoder of Parquet pages (`docs/PARQUET_DECODER.md`): the pages of a column chunk, decompressed
//! by its own page reader for Snappy and by the crate's for other codecs, decoded straight into vectors, as C++'s
//! `ColumnReader`s do, rather than into Arrow arrays the scan then copies. It reads flat columns of numbers, booleans,
//! dates, decimals and strings, of the PLAIN and dictionary encodings; a file with another column to read is read by
//! the Arrow reader.

use super::prefetch::PrefetchFile;
use crate::function::aggregates::{CODE_ENTRIES, count_codes, direct_sums};
use bytes::Bytes;
use parquet::basic::{Compression, ConvertedType, Encoding, TimeUnit, Type as Physical};
use parquet::column::page::{Page, PageReader};
use parquet::errors::ParquetError;
use parquet::file::metadata::ParquetMetaData;
use parquet::file::reader::ChunkReader;
use parquet::file::serialized_reader::SerializedPageReader;
use parquet::schema::types::ColumnDescriptor;
use pintaildb_common::STANDARD_VECTOR_SIZE;
use pintaildb_common::types::{LogicalType, LogicalTypeId, PhysicalType};
use pintaildb_common::vector::{DataChunk, DictionaryHashes, SelectionVector, Vector};
use std::collections::VecDeque;
use std::sync::Arc;

type Result<T> = std::result::Result<T, ParquetError>;

/// A page that is not what its header says. The scan reports it as C++ does a page it cannot make sense of: the
/// file "is likely corrupted".
fn corrupt(what: &str) -> ParquetError {
    ParquetError::General(format!("corrupt page: {what}"))
}

/// A page whose levels or values run past its end, which the scan reports as C++'s `ByteBuffer` does ("Out of
/// buffer"), as it does the crate's error of the same.
fn out_of_buffer(what: &str) -> ParquetError {
    ParquetError::General(format!("not enough data to read levels or values: {what}"))
}

/// How the values of a column are stored and what they are read as: the physical type of the file and that of the
/// vector, which the value is converted to with `as` (`ParquetDecimalUtils::ReadDecimalValue` keeps a decimal with
/// more digits than its precision as it is, in the vector's type, and so does an INT32 read as a narrower integer).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Int32(PhysicalType),
    Int64(PhysicalType),
    Float,
    Double,
    Boolean,
    String,
    /// the lengths in bytes of BYTE_ARRAY values, read as BIGINT in place of the values (`ByteArrayLengthColumnReader`)
    ByteLength,
}

/// A column the native reader reads: its leaf, the type of its vectors and how its values are stored.
#[derive(Debug, Clone)]
pub(super) struct NativeColumn {
    leaf: usize,
    ty: LogicalType,
    kind: Kind,
    nullable: bool,
}

/// The encodings a column chunk may use for the native reader to read it (levels of the old BIT_PACKED encoding are
/// left to the Arrow reader).
fn supported_encoding(encoding: Encoding) -> bool {
    matches!(
        encoding,
        Encoding::PLAIN | Encoding::PLAIN_DICTIONARY | Encoding::RLE_DICTIONARY | Encoding::RLE
    )
}

/// The columns `roots` of the file (in the order a batch has them) as the native reader reads them, each read as
/// `types[i]`, or as the BIGINT lengths of its values where `lengths[i]`; `None` where one is not a column it reads,
/// or a chunk of one in `groups` has an encoding it does not.
pub(super) fn native_columns(
    metadata: &ParquetMetaData,
    roots: &[usize],
    types: &[LogicalType],
    lengths: &[bool],
    groups: &[usize],
) -> Option<Vec<NativeColumn>> {
    let descriptor = metadata.file_metadata().schema_descr();
    let mut columns = Vec::with_capacity(roots.len());
    for (at, (&root, ty)) in roots.iter().zip(types).enumerate() {
        let length = lengths.get(at).copied().unwrap_or(false);
        let ty = if length { &LogicalType::BIGINT } else { ty };
        let mut leaves = (0..descriptor.num_columns()).filter(|&leaf| descriptor.get_column_root_idx(leaf) == root);
        let leaf = leaves.next()?;
        if leaves.next().is_some() {
            return None;
        }
        let column = descriptor.column(leaf);
        if column.path().parts().len() != 1 || column.max_rep_level() != 0 || column.max_def_level() > 1 {
            return None;
        }
        let physical = ty.physical_type();
        let integer = |id: LogicalTypeId| {
            matches!(
                id,
                LogicalTypeId::TinyInt
                    | LogicalTypeId::SmallInt
                    | LogicalTypeId::Integer
                    | LogicalTypeId::BigInt
                    | LogicalTypeId::UTinyInt
                    | LogicalTypeId::USmallInt
                    | LogicalTypeId::UInteger
                    | LogicalTypeId::UBigInt
                    | LogicalTypeId::Decimal
            )
        };
        let kind = match (column.physical_type(), ty.id()) {
            (Physical::BYTE_ARRAY, _) if length => Kind::ByteLength,
            _ if length => return None,
            (Physical::INT32, id) if integer(id) || id == LogicalTypeId::Date => Kind::Int32(physical),
            (Physical::INT64, id) if integer(id) && id != LogicalTypeId::Date => Kind::Int64(physical),
            // microseconds since the epoch, as TIMESTAMP and TIMESTAMPTZ are in vectors; other units are converted, by
            // the Arrow reader
            (Physical::INT64, LogicalTypeId::Timestamp | LogicalTypeId::TimestampTz) if in_microseconds(&column) => {
                Kind::Int64(physical)
            }
            (Physical::FLOAT, LogicalTypeId::Float) => Kind::Float,
            (Physical::DOUBLE, LogicalTypeId::Double) => Kind::Double,
            (Physical::BOOLEAN, LogicalTypeId::Boolean) => Kind::Boolean,
            (Physical::BYTE_ARRAY, LogicalTypeId::Varchar) => Kind::String,
            _ => return None,
        };
        // the vector's type is one the values convert to as they are
        let fits = match kind {
            Kind::Int32(p) | Kind::Int64(p) => matches!(
                p,
                PhysicalType::Int8
                    | PhysicalType::Int16
                    | PhysicalType::Int32
                    | PhysicalType::Int64
                    | PhysicalType::Int128
                    | PhysicalType::UInt8
                    | PhysicalType::UInt16
                    | PhysicalType::UInt32
                    | PhysicalType::UInt64
            ),
            _ => true,
        };
        if !fits {
            return None;
        }
        for &group in groups {
            let chunk = metadata.row_group(group).column(leaf);
            if !chunk.encodings().all(supported_encoding) {
                return None;
            }
        }
        columns.push(NativeColumn {
            leaf,
            ty: ty.clone(),
            kind,
            nullable: column.max_def_level() == 1,
        });
    }
    Some(columns)
}

/// Whether `column` is of timestamps in microseconds, by its logical type or, in older files, its converted type.
fn in_microseconds(column: &ColumnDescriptor) -> bool {
    match column.logical_type_ref() {
        Some(parquet::basic::LogicalType::Timestamp(time)) => matches!(time.unit, TimeUnit::MICROS),
        Some(_) => false,
        None => column.converted_type() == ConvertedType::TIMESTAMP_MICROS,
    }
}

/// Unpacks the 8 values of `W` bits each of `src[..W]` into `out[..8]`. With `W` known, the loop unrolls into shifts
/// of words read at fixed places.
fn unpack8<const W: usize>(src: &[u8], out: &mut [u32]) {
    let mut bytes = [0u8; 40];
    bytes[..W].copy_from_slice(&src[..W]);
    let mask = if W == 32 { u64::from(u32::MAX) } else { (1u64 << W) - 1 };
    for (i, slot) in out[..8].iter_mut().enumerate() {
        let bit = i * W;
        let word = u64::from_le_bytes(bytes[bit / 8..bit / 8 + 8].try_into().expect("eight bytes"));
        *slot = ((word >> (bit % 8)) & mask) as u32;
    }
}

/// Unpacks groups of 8 values of `W` bits from `src` into `out`, as many as `out` has room for whole.
fn unpack_groups<const W: usize>(src: &[u8], out: &mut [u32]) {
    if W == 0 {
        out.fill(0);
        return;
    }
    for (group, out) in src.chunks_exact(W).zip(out.chunks_exact_mut(8)) {
        unpack8::<W>(group, out);
    }
}

/// Unpacks groups of 8 indices of `W` bits from `src` and writes the entries of `dictionary` they select to `out`,
/// as many as `out` has room for whole; `false` if an index is past the dictionary.
fn gather_groups<const W: usize, T: Copy>(src: &[u8], dictionary: &[T], out: &mut [T]) -> bool {
    if W == 0 {
        return match dictionary.first() {
            Some(&first) => {
                out.fill(first);
                true
            }
            None => out.is_empty(),
        };
    }
    let mut indices = [0u32; 8];
    let mut inside = true;
    for (group, out) in src.chunks_exact(W).zip(out.chunks_exact_mut(8)) {
        unpack8::<W>(group, &mut indices);
        for (slot, &index) in out.iter_mut().zip(&indices) {
            match dictionary.get(index as usize) {
                Some(&value) => *slot = value,
                None => inside = false,
            }
        }
    }
    inside
}

/// [`gather_groups`] of the bit width `width`.
fn group_gatherer<T: Copy>(width: u32) -> fn(&[u8], &[T], &mut [T]) -> bool {
    macro_rules! widths {
        ($($w:literal)*) => {
            match width {
                $($w => gather_groups::<$w, T>,)*
                _ => gather_groups::<32, T>,
            }
        };
    }
    widths!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32)
}

/// [`unpack_groups`] of the bit width `width`.
fn unpacker(width: u32) -> fn(&[u8], &mut [u32]) {
    macro_rules! widths {
        ($($w:literal)*) => {
            match width {
                $($w => unpack_groups::<$w>,)*
                _ => unpack_groups::<32>,
            }
        };
    }
    widths!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32)
}

/// The RLE / bit-packed hybrid encoding of levels and dictionary indices, read from `data[pos..end]`.
struct Hybrid {
    data: Bytes,
    pos: usize,
    end: usize,
    width: u32,
    unpack: fn(&[u8], &mut [u32]),
    /// the rest of a run of one value
    repeated: usize,
    value: u32,
    /// the values of a bit-packed run not unpacked yet; its next group of 8 is at `pos`
    packed: usize,
    /// a group unpacked of which `buffered..` is not read yet
    buffer: [u32; 8],
    buffered: usize,
}

impl Hybrid {
    fn new(data: Bytes, pos: usize, end: usize, width: u32) -> Result<Self> {
        if width > 32 {
            // reported as C++'s `BitpackingPrimitives` reports it, as the crate's error of the same is
            return Err(ParquetError::General(format!(
                "Invalid or corrupted RLE bit width {width}, the most is 32"
            )));
        }
        if end > data.len() || pos > end {
            return Err(out_of_buffer("a run past the page"));
        }
        Ok(Self {
            data,
            pos,
            end,
            width,
            unpack: unpacker(width),
            repeated: 0,
            value: 0,
            packed: 0,
            buffer: [0; 8],
            buffered: 8,
        })
    }

    fn varint(&mut self) -> Result<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = *self.data[..self.end]
                .get(self.pos)
                .ok_or_else(|| out_of_buffer("a run header past the page"))?;
            self.pos += 1;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(corrupt("a run header too long"))
    }

    /// Starts the next run.
    fn next_run(&mut self) -> Result<()> {
        let header = self.varint()?;
        if header & 1 == 1 {
            let groups = (header >> 1) as usize;
            // the last run may be cut short at the end of the page, its values past the count unused
            let available = (self.end - self.pos).div_ceil(self.width.max(1) as usize);
            self.packed = groups.min(available) * 8;
        } else {
            self.repeated = (header >> 1) as usize;
            let bytes = self.width.div_ceil(8) as usize;
            let raw = self.data[..self.end]
                .get(self.pos..self.pos + bytes)
                .ok_or_else(|| out_of_buffer("a run value past the page"))?;
            let mut value = [0u8; 4];
            value[..bytes].copy_from_slice(raw);
            self.value = u32::from_le_bytes(value);
            self.pos += bytes;
        }
        if self.repeated == 0 && self.packed == 0 {
            return Err(corrupt("an empty run"));
        }
        Ok(())
    }

    /// Unpacks the next group of the bit-packed run into `out[..8]`.
    fn unpack_group(&mut self, out: &mut [u32]) {
        let width = self.width as usize;
        let data = &self.data[..self.end];
        match data.get(self.pos..self.pos + width) {
            Some(group) => (self.unpack)(group, out),
            None => {
                // the group cut short at the end of the page
                let mut group = [0u8; 32];
                let rest = &data[self.pos.min(data.len())..];
                group[..rest.len()].copy_from_slice(rest);
                (self.unpack)(&group, out);
            }
        }
        self.pos = (self.pos + width).min(self.end);
        self.packed -= 8;
    }

    /// The entries of `dictionary` the next `out.len()` indices select, written to `out`.
    fn gather<T: Copy>(&mut self, dictionary: &[T], out: &mut [T]) -> Result<()> {
        let past = || corrupt("a dictionary index past the dictionary");
        let entry = |index: u32| dictionary.get(index as usize).copied().ok_or_else(past);
        let gather_groups = group_gatherer::<T>(self.width);
        let mut at = 0;
        while at < out.len() {
            if self.buffered < 8 {
                let take = (8 - self.buffered).min(out.len() - at);
                for (slot, &index) in out[at..at + take].iter_mut().zip(&self.buffer[self.buffered..]) {
                    *slot = entry(index)?;
                }
                self.buffered += take;
                at += take;
                continue;
            }
            if self.repeated == 0 && self.packed == 0 {
                if self.width == 0 {
                    out[at..].fill(entry(0)?);
                    return Ok(());
                }
                self.next_run()?;
            }
            if self.repeated > 0 {
                let take = self.repeated.min(out.len() - at);
                out[at..at + take].fill(entry(self.value)?);
                self.repeated -= take;
                at += take;
                continue;
            }
            let width = self.width as usize;
            let whole = (self.packed / 8)
                .min((out.len() - at) / 8)
                .min((self.end - self.pos) / width);
            if whole > 0 {
                let src = &self.data[self.pos..self.pos + whole * width];
                if !gather_groups(src, dictionary, &mut out[at..at + whole * 8]) {
                    return Err(past());
                }
                self.pos += whole * width;
                self.packed -= whole * 8;
                at += whole * 8;
            }
            if self.packed > 0 && at < out.len() {
                let mut buffer = [0u32; 8];
                self.unpack_group(&mut buffer);
                self.buffer = buffer;
                self.buffered = 0;
            }
        }
        Ok(())
    }

    /// Whether the next `count` values are all `value`, as one run of it holds them; they are then read.
    fn skip_run_of(&mut self, value: u32, count: usize) -> Result<bool> {
        if self.buffered == 8 && self.repeated == 0 && self.packed == 0 && self.width > 0 {
            self.next_run()?;
        }
        if self.buffered == 8 && self.repeated >= count && self.value == value {
            self.repeated -= count;
            return Ok(true);
        }
        Ok(false)
    }

    /// The next `out.len()` values.
    fn read(&mut self, out: &mut [u32]) -> Result<()> {
        let mut at = 0;
        while at < out.len() {
            if self.buffered < 8 {
                let take = (8 - self.buffered).min(out.len() - at);
                out[at..at + take].copy_from_slice(&self.buffer[self.buffered..self.buffered + take]);
                self.buffered += take;
                at += take;
                continue;
            }
            if self.repeated == 0 && self.packed == 0 {
                if self.width == 0 {
                    // every value is 0, of a dictionary of one entry
                    out[at..].fill(0);
                    return Ok(());
                }
                self.next_run()?;
            }
            if self.repeated > 0 {
                let take = self.repeated.min(out.len() - at);
                out[at..at + take].fill(self.value);
                self.repeated -= take;
                at += take;
                continue;
            }
            // whole groups straight into `out`, then a group into the buffer for what is left
            let width = self.width as usize;
            let whole = (self.packed / 8)
                .min((out.len() - at) / 8)
                .min((self.end - self.pos) / width.max(1));
            if whole > 0 {
                (self.unpack)(
                    &self.data[self.pos..self.pos + whole * width],
                    &mut out[at..at + whole * 8],
                );
                self.pos += whole * width;
                self.packed -= whole * 8;
                at += whole * 8;
            }
            while self.packed > 0 && out.len() - at >= 8 {
                self.unpack_group(&mut out[at..at + 8]);
                at += 8;
            }
            if self.packed > 0 && at < out.len() {
                let mut buffer = [0u32; 8];
                self.unpack_group(&mut buffer);
                self.buffer = buffer;
                self.buffered = 0;
            }
        }
        Ok(())
    }
}

/// How the values of the page being read are decoded.
enum Values {
    /// at `pos`, one after the other
    Plain { pos: usize },
    /// indices into the column chunk's dictionary
    Dictionary(Hybrid),
    /// booleans of the RLE encoding
    Booleans(Hybrid),
}

/// The page of a column being read: its bytes, the definition levels of its rows (with NULLs), and its values.
struct PageCursor {
    buf: Bytes,
    end: usize,
    /// the rows of the page not read yet
    rows: usize,
    levels: Option<Hybrid>,
    values: Values,
    /// of PLAIN booleans: the bit of the next value
    bit: usize,
}

/// A column chunk's dictionary.
enum Dictionary {
    /// the values as the column's vectors have them, flat, and how many there are
    Values(Vector, usize),
    /// the strings as a vector with a NULL after them, which a dictionary vector of a batch selects from
    Strings {
        child: Vector,
        hashes: Arc<DictionaryHashes>,
    },
}

impl Dictionary {
    fn len(&self) -> usize {
        match self {
            Dictionary::Values(_, entries) => *entries,
            Dictionary::Strings { child, .. } => child.capacity() - 1,
        }
    }
}

/// The values of one batch of a string column, as they come: dictionary indices while every page is dictionary
/// encoded, with the null entry for a NULL; otherwise each row's bytes.
enum StringRows {
    Indices(Vec<u32>),
    Bytes(ByteRows),
}

/// The bytes of a batch of strings: the page buffers they lie in, each held once for the batch (a clone of the page
/// for each row was a tenth of a scan of strings), the bytes of dictionary entries copied in, and of each row the
/// buffer and the range of its bytes, or `None` for a NULL.
#[derive(Default)]
struct ByteRows {
    buffers: Vec<Bytes>,
    /// dictionary entries of rows that came as indices before a plain page in the same batch
    copied: Vec<u8>,
    rows: Vec<Option<(u32, usize, usize)>>,
}

impl ByteRows {
    /// Where `copied` is, as a buffer of a row.
    const COPIED: u32 = u32::MAX;

    /// The index of `buffer` among the buffers of the batch, held once.
    fn buffer(&mut self, buffer: &Bytes) -> u32 {
        let same = |held: &Bytes| held.as_ptr() == buffer.as_ptr() && held.len() == buffer.len();
        if !self.buffers.last().is_some_and(same) {
            self.buffers.push(buffer.clone());
        }
        (self.buffers.len() - 1) as u32
    }

    /// A row of the bytes of dictionary entry `index` of `child`, copied.
    fn push_dictionary(&mut self, child: &Vector, index: usize) {
        let string = child.str_at(index).unwrap_or_default();
        let from = self.copied.len();
        self.copied.extend_from_slice(string);
        self.rows.push(Some((Self::COPIED, from, self.copied.len())));
    }

    /// The bytes of a row that is not NULL.
    fn bytes(&self, (buffer, from, to): (u32, usize, usize)) -> &[u8] {
        if buffer == Self::COPIED {
            &self.copied[from..to]
        } else {
            &self.buffers[buffer as usize][from..to]
        }
    }
}

/// The pages of a column chunk, decompressed: Snappy chunks by PintailDB's own reader of pages and decoder
/// ([`SnappyPages`]), the others by the crate's page reader, as is a Snappy chunk from the first page the own reader
/// finds anything unusual in.
enum ChunkPages {
    Crate(Box<SerializedPageReader<PrefetchFile>>),
    Snappy(SnappyPages),
}

impl ChunkPages {
    fn new(input: &PrefetchFile, metadata: &Arc<ParquetMetaData>, group: usize, leaf: usize) -> Result<Self> {
        let chunk = metadata.row_group(group).column(leaf);
        if chunk.compression() == Compression::SNAPPY {
            let (offset, remaining) = chunk.byte_range();
            return Ok(ChunkPages::Snappy(SnappyPages {
                input: input.clone(),
                metadata: Arc::clone(metadata),
                group,
                leaf,
                offset,
                remaining,
                given: 0,
            }));
        }
        Ok(ChunkPages::Crate(Box::new(Self::crate_reader(
            input, metadata, group, leaf,
        )?)))
    }

    fn crate_reader(
        input: &PrefetchFile,
        metadata: &ParquetMetaData,
        group: usize,
        leaf: usize,
    ) -> Result<SerializedPageReader<PrefetchFile>> {
        let chunk = metadata.row_group(group).column(leaf);
        let rows = metadata.row_group(group).num_rows().max(0) as usize;
        SerializedPageReader::new(Arc::new(input.clone()), chunk, rows, None)
    }

    /// Passes over the next pages while they are data pages of `rows` rows or fewer in all, read from their headers
    /// alone; the rows passed over. A dictionary page on the way is given to `dictionary`.
    fn pass_pages(&mut self, rows: usize, dictionary: &mut dyn FnMut(Page) -> Result<()>) -> Result<usize> {
        let mut passed = 0;
        if let ChunkPages::Crate(pages) = self {
            // the crate's reader: a page's rows from its header (its values, of a column that is not repeated), and
            // the page passed over without being decompressed
            loop {
                match pages.peek_next_page()? {
                    Some(page) if page.is_dict => match pages.get_next_page()? {
                        Some(page) => dictionary(page)?,
                        None => return Ok(passed),
                    },
                    Some(page) => {
                        let page = page.num_rows.or(page.num_levels).unwrap_or(0);
                        if page == 0 || passed + page > rows {
                            return Ok(passed);
                        }
                        pages.skip_next_page()?;
                        passed += page;
                    }
                    None => return Ok(passed),
                }
            }
        }
        loop {
            let ChunkPages::Snappy(own) = self else {
                return Ok(passed);
            };
            match own.peek() {
                Some(NextPage::Data { rows: page, size }) if page > 0 && passed + page <= rows => {
                    own.offset += size;
                    own.remaining -= size;
                    own.given += 1;
                    passed += page;
                }
                Some(NextPage::Dictionary) => match own.next() {
                    Some(Some(page @ Page::DictionaryPage { .. })) => {
                        own.given += 1;
                        dictionary(page)?;
                    }
                    // the crate's reader reads it, as it comes
                    _ => {
                        self.fall_back()?;
                        return Ok(passed);
                    }
                },
                _ => return Ok(passed),
            }
        }
    }

    fn get_next_page(&mut self) -> Result<Option<Page>> {
        let own = match self {
            ChunkPages::Crate(pages) => return pages.get_next_page(),
            ChunkPages::Snappy(own) => own,
        };
        if let Some(page) = own.next() {
            own.given += 1;
            return Ok(page);
        }
        // the crate's reader, from the page this one stopped at: what it makes of it, error or page
        self.fall_back()?;
        self.get_next_page()
    }

    /// The crate's page reader in place of the own one, past the pages the own one gave or passed over.
    fn fall_back(&mut self) -> Result<()> {
        let ChunkPages::Snappy(own) = self else {
            return Ok(());
        };
        let mut pages = Self::crate_reader(&own.input, &own.metadata, own.group, own.leaf)?;
        for _ in 0..own.given {
            pages.get_next_page()?;
        }
        *self = ChunkPages::Crate(Box::new(pages));
        Ok(())
    }
}

/// The pages of a Snappy column chunk as the crate's page reader reads them (`SerializedPageReader`), each page
/// header with [`ThriftReader`](super::ThriftReader) and its data with [`crate::storage::snappy`], which writes it
/// without zeroing it first and decodes faster than the `snap` crate.
struct SnappyPages {
    input: PrefetchFile,
    metadata: Arc<ParquetMetaData>,
    group: usize,
    leaf: usize,
    /// where the next page header is, and the bytes of the chunk from there
    offset: u64,
    remaining: u64,
    /// the pages given so far (not counting index pages), which the crate's reader skips to take over
    given: usize,
}

impl SnappyPages {
    /// The next page, or `None` at the end; the outer `None` where the crate's reader is to read it instead: a
    /// header it does not know, sizes that do not add up, data that does not decompress.
    /// The header of the page at `offset` and its length, read with more of the chunk until it fits; `None` where it
    /// does not parse.
    fn header(&self) -> Option<(super::ThriftValue, u64)> {
        let mut window = self.remaining.min(1024);
        loop {
            let bytes = self.input.get_bytes(self.offset, window as usize).ok()?;
            let mut reader = super::ThriftReader { bytes: &bytes, at: 0 };
            match reader.structure() {
                Some(header) => return Some((header, reader.at as u64)),
                None if window < self.remaining => window = self.remaining.min(window * 8),
                None => return None,
            }
        }
    }

    /// What the next page is, read from its header alone; index pages are passed over. `None` where the header does
    /// not parse, or its sizes do not fit the chunk (`next` falls back to the crate for those).
    fn peek(&mut self) -> Option<NextPage> {
        use super::ThriftValue;
        loop {
            if self.remaining == 0 {
                return Some(NextPage::End);
            }
            let (header, header_len) = self.header()?;
            let int = |value: Option<&ThriftValue>| value.and_then(ThriftValue::int);
            let compressed = u64::try_from(int(header.field(3))?).ok()?;
            let size = header_len.checked_add(compressed)?;
            if size > self.remaining {
                return None;
            }
            let rows = |value: Option<&ThriftValue>| usize::try_from(int(value)?).ok();
            return Some(match int(header.field(1))? {
                1 => {
                    self.offset += size;
                    self.remaining -= size;
                    continue;
                }
                2 => NextPage::Dictionary,
                // a flat column has a value or a NULL for each row: the values of a page are its rows
                0 => NextPage::Data {
                    rows: rows(header.field(5)?.field(1))?,
                    size,
                },
                3 => NextPage::Data {
                    rows: rows(header.field(8)?.field(3))?,
                    size,
                },
                _ => NextPage::Other,
            });
        }
    }

    fn next(&mut self) -> Option<Option<Page>> {
        use super::ThriftValue;
        loop {
            if self.remaining == 0 {
                return Some(None);
            }
            let (header, header_len) = self.header()?;
            let int = |value: Option<&ThriftValue>| value.and_then(ThriftValue::int);
            let kind = int(header.field(1))?;
            let uncompressed = usize::try_from(int(header.field(2))?).ok()?;
            let compressed = u64::try_from(int(header.field(3))?).ok()?;
            if header_len.checked_add(compressed)? > self.remaining {
                return None;
            }
            let data_at = self.offset + header_len;
            self.offset = data_at + compressed;
            self.remaining -= header_len + compressed;
            // INDEX_PAGE
            if kind == 1 {
                continue;
            }
            let data = self.input.get_bytes(data_at, compressed as usize).ok()?;
            let decompress = |levels: usize| -> Option<Bytes> {
                let values = uncompressed.checked_sub(levels)?;
                let mut out = Vec::with_capacity(uncompressed);
                out.extend_from_slice(data.get(..levels)?);
                if values > 0 {
                    crate::storage::snappy::decompress_to_vec(&data[levels..], &mut out, values).ok()?;
                }
                Some(Bytes::from(out))
            };
            let encoding = |value: Option<&ThriftValue>| match int(value)? {
                0 => Some(Encoding::PLAIN),
                2 => Some(Encoding::PLAIN_DICTIONARY),
                3 => Some(Encoding::RLE),
                #[expect(deprecated)]
                4 => Some(Encoding::BIT_PACKED),
                8 => Some(Encoding::RLE_DICTIONARY),
                _ => None,
            };
            let count = |value: Option<&ThriftValue>| u32::try_from(int(value)?).ok();
            let page = match kind {
                // DICTIONARY_PAGE
                2 => {
                    let header = header.field(7)?;
                    Page::DictionaryPage {
                        buf: decompress(0)?,
                        num_values: count(header.field(1))?,
                        encoding: encoding(header.field(2))?,
                        is_sorted: matches!(header.field(3), Some(ThriftValue::Bool(true))),
                    }
                }
                // DATA_PAGE
                0 => {
                    let header = header.field(5)?;
                    Page::DataPage {
                        buf: decompress(0)?,
                        num_values: count(header.field(1))?,
                        encoding: encoding(header.field(2))?,
                        def_level_encoding: encoding(header.field(3))?,
                        rep_level_encoding: encoding(header.field(4))?,
                        statistics: None,
                    }
                }
                // DATA_PAGE_V2: the levels first, never compressed
                3 => {
                    let header = header.field(8)?;
                    let define = u32::try_from(int(header.field(5))?).ok()?;
                    let repeat = u32::try_from(int(header.field(6))?).ok()?;
                    let levels = define as usize + repeat as usize;
                    let is_compressed = !matches!(header.field(7), Some(ThriftValue::Bool(false)));
                    let buf = match is_compressed {
                        true => decompress(levels)?,
                        false => data,
                    };
                    Page::DataPageV2 {
                        buf,
                        num_values: count(header.field(1))?,
                        encoding: encoding(header.field(4))?,
                        num_nulls: count(header.field(2))?,
                        num_rows: count(header.field(3))?,
                        def_levels_byte_len: define,
                        rep_levels_byte_len: repeat,
                        is_compressed,
                        statistics: None,
                    }
                }
                _ => return None,
            };
            return Some(Some(page));
        }
    }
}

/// The next page of a chunk, as its header says.
enum NextPage {
    End,
    Dictionary,
    /// a data page of `rows` rows, `size` bytes with its header
    Data {
        rows: usize,
        size: u64,
    },
    Other,
}

/// Reads one column chunk a batch at a time.
struct ColumnReader {
    pages: ChunkPages,
    column: NativeColumn,
    dictionary: Option<Dictionary>,
    page: Option<PageCursor>,
    /// scratch: dictionary indices and definition levels of a batch
    indices: Vec<u32>,
    levels: Vec<u32>,
    /// the vector of numbers given out last, kept to be written over by the next batch
    spare: Option<Vector>,
    /// a batch of numbers all of the dictionary and none NULL is given as a dictionary vector of the dictionary, not
    /// gathered: for [`Totals`], which adds them up by entry
    entry_indices: bool,
    /// rows [`ColumnReader::skip`] was asked to pass over and has not yet: passed before the next read, whole pages
    /// from their headers alone
    pending: usize,
}

/// The PLAIN values `pos..` of `buf` of a fixed width, `count` of them.
fn plain<const N: usize>(buf: &[u8], pos: usize, count: usize) -> Result<&[[u8; N]]> {
    let bytes = buf
        .get(pos..pos + count * N)
        .ok_or_else(|| out_of_buffer("values past the page"))?;
    let (chunks, _) = bytes.as_chunks::<N>();
    Ok(chunks)
}

impl ColumnReader {
    fn new(input: &PrefetchFile, metadata: &Arc<ParquetMetaData>, group: usize, column: &NativeColumn) -> Result<Self> {
        let pages = ChunkPages::new(input, metadata, group, column.leaf)?;
        Ok(Self {
            pages,
            column: column.clone(),
            dictionary: None,
            page: None,
            indices: Vec::new(),
            levels: Vec::new(),
            spare: None,
            entry_indices: false,
            pending: 0,
        })
    }

    /// Reads the dictionary page `buf` of `count` values.
    fn read_dictionary(&mut self, buf: &Bytes, count: usize) -> Result<()> {
        let ty = &self.column.ty;
        let dictionary = match self.column.kind {
            Kind::String => {
                let mut ends = Vec::with_capacity(count);
                let mut bytes = Vec::with_capacity(buf.len());
                let mut pos = 0;
                for _ in 0..count {
                    let (string, next) = plain_string(buf, pos)?;
                    bytes.extend_from_slice(string);
                    ends.push(bytes.len());
                    pos = next;
                }
                check_joined_utf8(&bytes, &ends)?;
                let mut child = Vector::new(ty.clone(), count + 1);
                if count > 0 {
                    child.set_strs_shared(Box::new(bytes), &ends);
                }
                child.validity_mut().set_invalid(count);
                Dictionary::Strings {
                    child,
                    hashes: DictionaryHashes::new(count + 1),
                }
            }
            kind => {
                let mut values = Vector::new(ty.clone(), count.max(1));
                write_plain(kind, buf, 0, &mut values, 0, count, &mut 0)?;
                Dictionary::Values(values, count)
            }
        };
        self.dictionary = Some(dictionary);
        Ok(())
    }

    /// Moves to the next data page, reading a dictionary page before it. `false` at the end of the chunk.
    fn next_page(&mut self) -> Result<bool> {
        loop {
            let Some(page) = self.pages.get_next_page()? else {
                return Ok(false);
            };
            let (buf, rows, encoding, levels_at, levels_end, values_at) = match page {
                Page::DictionaryPage { buf, num_values, .. } => {
                    self.read_dictionary(&buf, num_values as usize)?;
                    continue;
                }
                Page::DataPage {
                    buf,
                    num_values,
                    encoding,
                    def_level_encoding,
                    ..
                } => {
                    if !self.column.nullable {
                        (buf, num_values as usize, encoding, 0, 0, 0)
                    } else {
                        if def_level_encoding != Encoding::RLE {
                            return Err(ParquetError::NYI(format!("definition levels of {def_level_encoding}")));
                        }
                        let length = buf
                            .get(..4)
                            .map(|b| u32::from_le_bytes(b.try_into().expect("four bytes")) as usize)
                            .ok_or_else(|| out_of_buffer("levels past the page"))?;
                        (buf, num_values as usize, encoding, 4, 4 + length, 4 + length)
                    }
                }
                Page::DataPageV2 {
                    buf,
                    num_rows,
                    encoding,
                    def_levels_byte_len,
                    rep_levels_byte_len,
                    ..
                } => {
                    let at = rep_levels_byte_len as usize;
                    let end = at + def_levels_byte_len as usize;
                    (buf, num_rows as usize, encoding, at, end, end)
                }
            };
            if values_at > buf.len() || levels_end > buf.len() {
                return Err(out_of_buffer("levels past the page"));
            }
            let levels = match self.column.nullable && levels_end > levels_at {
                true => Some(Hybrid::new(buf.clone(), levels_at, levels_end, 1)?),
                false => None,
            };
            let end = buf.len();
            let values = match encoding {
                Encoding::PLAIN => Values::Plain { pos: values_at },
                Encoding::PLAIN_DICTIONARY | Encoding::RLE_DICTIONARY => {
                    if self.dictionary.is_none() {
                        return Err(corrupt("a dictionary-encoded page without a dictionary"));
                    }
                    let width = *buf.get(values_at).ok_or_else(|| corrupt("no bit width"))?;
                    Values::Dictionary(Hybrid::new(buf.clone(), values_at + 1, end, u32::from(width))?)
                }
                Encoding::RLE if self.column.kind == Kind::Boolean => {
                    // booleans: the length of the runs, then the runs of width 1
                    Values::Booleans(Hybrid::new(buf.clone(), values_at + 4, end, 1)?)
                }
                other => return Err(ParquetError::NYI(format!("values of encoding {other}"))),
            };
            self.page = Some(PageCursor {
                buf,
                end,
                rows,
                levels,
                values,
                bit: 0,
            });
            return Ok(true);
        }
    }

    /// Reads past the next `count` rows: whole data pages from their headers alone where it is at the end of a
    /// page, the rest decoded and dropped. An empty vector of the column's type.
    fn skip(&mut self, count: usize) -> Result<Vector> {
        // only noted: a run of batches no row of which is read passes over whole pages at the next read
        self.pending += count;
        self.read_rows(0, Some(&[]))
    }

    /// Passes over the rows [`ColumnReader::skip`] was asked to: the rest of the page it is in where they reach past
    /// it, then whole pages from their headers alone, then the start of the page the next row is in, decoded and
    /// dropped.
    fn pass_pending(&mut self) -> Result<()> {
        let mut left = std::mem::take(&mut self.pending);
        if let Some(page) = self.page.as_mut().filter(|page| page.rows > 0) {
            if left < page.rows {
                self.read_rows(left, Some(&[]))?;
                return Ok(());
            }
            left -= page.rows;
            page.rows = 0;
        }
        if left > 0 {
            let mut dictionary = None;
            left -= self.pages.pass_pages(left, &mut |page| {
                dictionary = Some(page);
                Ok(())
            })?;
            if let Some(Page::DictionaryPage { buf, num_values, .. }) = dictionary {
                self.read_dictionary(&buf, num_values as usize)?;
            }
        }
        if left > 0 {
            self.read_rows(left, Some(&[]))?;
        }
        Ok(())
    }

    /// The next `count` rows of the column, as a vector of its type.
    fn read(&mut self, count: usize) -> Result<Vector> {
        self.read_rows(count, None)
    }

    /// The next `count` rows of the column, of which only the rows `keep` (rising) come out, where given: the rows
    /// that filters on other columns kept (`PlainSelect`). Strings are built only for those, though every value is
    /// still read and checked; values of other types are read whole and then selected.
    fn read_rows(&mut self, count: usize, keep: Option<&[u32]>) -> Result<Vector> {
        if self.pending > 0 && count > 0 {
            self.pass_pending()?;
        }
        let kept = keep.map(|keep| Kept::new(keep, count));
        // strings are made at the end, from `strings`, with their own validity
        let is_string = self.column.kind == Kind::String;
        // the vector of the batch before, written over where nothing else holds it any more (`VectorCache`)
        let mut vector = match self.spare.take() {
            Some(mut spare) if !is_string && spare.capacity() == count => {
                spare.prepare_flat(count);
                spare
            }
            _ => Vector::new(self.column.ty.clone(), if is_string { 0 } else { count }),
        };
        let mut strings = match self.column.kind {
            Kind::String => Some(StringRows::Indices(Vec::with_capacity(count))),
            _ => None,
        };
        // the dictionary indices of the rows so far, where they are all of the dictionary and none NULL
        let mut entries = (self.entry_indices && !is_string).then(|| Vec::with_capacity(count));
        let mut done = 0;
        while done < count {
            if self.page.as_ref().is_none_or(|page| page.rows == 0) && !self.next_page()? {
                return Err(corrupt("fewer rows in the column chunk than in its row group"));
            }
            let page = self.page.as_mut().expect("a page with rows");
            let take = page.rows.min(count - done);
            // the rows of these that are not NULL, in order
            self.levels.clear();
            let all_set = match &mut page.levels {
                Some(levels) => levels.skip_run_of(1, take)?,
                None => true,
            };
            // rows that are all NULL, as one run of level 0 holds them: nothing to read but that
            let all_unset = match &mut page.levels {
                Some(levels) if !all_set && !is_string => levels.skip_run_of(0, take)?,
                _ => false,
            };
            if all_unset {
                vector.validity_mut().set_range(done, take, |_| false);
                // the rows gathered as dictionary indices so far, written out as below
                if let (Some(indices), Some(Dictionary::Values(values, _))) = (entries.as_ref(), &self.dictionary) {
                    gather(values, indices, &mut vector, 0, indices.len(), true, &[]);
                }
                entries = None;
                page.rows -= take;
                done += take;
                continue;
            }
            let valid = match &mut page.levels {
                _ if all_set => take,
                Some(levels) => {
                    self.levels.resize(take, 0);
                    levels.read(&mut self.levels)?;
                    if !is_string {
                        let levels = &self.levels;
                        vector.validity_mut().set_range(done, take, |row| levels[row] != 0);
                    }
                    self.levels.iter().filter(|&&level| level != 0).count()
                }
                None => take,
            };
            let all_valid = valid == take;
            let of_dictionary = all_valid
                && matches!(page.values, Values::Dictionary(_))
                && matches!(self.dictionary, Some(Dictionary::Values(..)));
            if let (Some(indices), Some(Dictionary::Values(values, size))) = (entries.as_mut(), &self.dictionary) {
                if of_dictionary {
                    let Values::Dictionary(runs) = &mut page.values else {
                        unreachable!("checked above")
                    };
                    let start = indices.len();
                    indices.resize(start + take, 0);
                    runs.read(&mut indices[start..])?;
                    if past_dictionary(&indices[start..], *size) {
                        return Err(corrupt("a dictionary index past the dictionary"));
                    }
                    page.rows -= take;
                    done += take;
                    continue;
                }
                // the rows so far gathered, the rest read as they come
                gather(values, indices, &mut vector, 0, indices.len(), true, &[]);
            }
            // no dictionary yet: nothing read as indices
            entries = None;
            // where the values of the rows that are not NULL go: in order, then spread over the rows
            let kind = self.column.kind;
            match (&mut page.values, kind) {
                (Values::Plain { pos }, Kind::String) => {
                    let rows = strings.get_or_insert_with(|| StringRows::Bytes(ByteRows::default()));
                    let rows = to_bytes(rows, self.dictionary.as_ref(), done, kept.as_ref());
                    let buffer = rows.buffer(&page.buf);
                    let mut level = self.levels.iter();
                    match kept.as_ref() {
                        None => {
                            let first = *pos;
                            for _ in 0..take {
                                if !all_valid && level.next().is_some_and(|&l| l == 0) {
                                    rows.rows.push(None);
                                    continue;
                                }
                                let (string, next) = plain_string(&page.buf[..page.end], *pos)?;
                                let start = *pos + 4;
                                rows.rows.push(Some((buffer, start, start + string.len())));
                                *pos = next;
                            }
                            check_plain_utf8(&page.buf[..page.end], first, *pos)?;
                        }
                        Some(kept) => {
                            // every string read and checked, written over the slot after the last row kept: a row
                            // that is kept moves past its slot, without a branch on whether it is
                            let at = rows.rows.len();
                            rows.rows.resize(at + take + 1, None);
                            let mut out = at;
                            let first = *pos;
                            for &keep in &kept.mask[done..done + take] {
                                let row = match !all_valid && level.next().is_some_and(|&l| l == 0) {
                                    true => None,
                                    false => {
                                        let (string, next) = plain_string(&page.buf[..page.end], *pos)?;
                                        let start = *pos + 4;
                                        *pos = next;
                                        Some((buffer, start, start + string.len()))
                                    }
                                };
                                rows.rows[out] = row;
                                out += usize::from(keep);
                            }
                            rows.rows.truncate(out);
                            check_plain_utf8(&page.buf[..page.end], first, *pos)?;
                        }
                    }
                }
                (Values::Plain { pos }, kind) => {
                    let read = if all_valid {
                        write_plain(
                            kind,
                            &page.buf[..page.end],
                            *pos,
                            &mut vector,
                            done,
                            take,
                            &mut page.bit,
                        )?
                    } else {
                        let mut scratch = Vector::new(self.column.ty.clone(), valid.max(1));
                        let read =
                            write_plain(kind, &page.buf[..page.end], *pos, &mut scratch, 0, valid, &mut page.bit)?;
                        spread(&scratch, &mut vector, done, &self.levels);
                        read
                    };
                    *pos += read;
                }
                (Values::Booleans(runs), _) => {
                    self.indices.resize(valid, 0);
                    runs.read(&mut self.indices)?;
                    let mut scratch = Vector::new(self.column.ty.clone(), valid.max(1));
                    for (out, &bit) in scratch.data_mut::<bool>().iter_mut().zip(&self.indices) {
                        *out = bit != 0;
                    }
                    place(&scratch, &mut vector, done, take, all_valid, &self.levels);
                }
                (Values::Dictionary(runs), _)
                    if all_valid && matches!(self.dictionary, Some(Dictionary::Values(..))) =>
                {
                    // numbers of a dictionary, gathered as the indices are unpacked
                    let Some(Dictionary::Values(values, entries)) = &self.dictionary else {
                        unreachable!("matched above")
                    };
                    let entries = *entries;
                    macro_rules! gather_as {
                        ($t:ty) => {
                            runs.gather(
                                &values.data::<$t>()[..entries],
                                &mut vector.data_mut::<$t>()[done..done + take],
                            )?
                        };
                    }
                    match values.logical_type().physical_type() {
                        PhysicalType::Bool => gather_as!(bool),
                        PhysicalType::Int8 => gather_as!(i8),
                        PhysicalType::Int16 => gather_as!(i16),
                        PhysicalType::Int32 => gather_as!(i32),
                        PhysicalType::Int64 => gather_as!(i64),
                        PhysicalType::Int128 => gather_as!(i128),
                        PhysicalType::UInt8 => gather_as!(u8),
                        PhysicalType::UInt16 => gather_as!(u16),
                        PhysicalType::UInt32 => gather_as!(u32),
                        PhysicalType::UInt64 => gather_as!(u64),
                        PhysicalType::Float => gather_as!(f32),
                        PhysicalType::Double => gather_as!(f64),
                        other => unreachable!("no column of {other:?} is read natively"),
                    }
                }
                (Values::Dictionary(runs), Kind::String)
                    if all_valid
                        && matches!(strings, Some(StringRows::Indices(_)))
                        && matches!(self.dictionary, Some(Dictionary::Strings { .. })) =>
                {
                    // the indices of strings, unpacked into those of the batch's dictionary vector
                    let entries = self.dictionary.as_ref().map_or(0, Dictionary::len);
                    let Some(StringRows::Indices(out)) = strings.as_mut() else {
                        unreachable!("matched above")
                    };
                    let start = out.len();
                    out.resize(start + take, 0);
                    runs.read(&mut out[start..])?;
                    if past_dictionary(&out[start..], entries) {
                        return Err(corrupt("a dictionary index past the dictionary"));
                    }
                }
                (Values::Dictionary(runs), _) => {
                    self.indices.resize(valid, 0);
                    runs.read(&mut self.indices)?;
                    let dictionary = self.dictionary.as_ref().expect("checked as the page began");
                    let entries = dictionary.len();
                    if past_dictionary(&self.indices, entries) {
                        return Err(corrupt("a dictionary index past the dictionary"));
                    }
                    match (dictionary, strings.as_mut()) {
                        (Dictionary::Strings { .. }, Some(StringRows::Indices(out))) => {
                            let null = entries as u32;
                            if all_valid {
                                out.extend_from_slice(&self.indices);
                            } else {
                                let mut next = self.indices.iter();
                                out.extend(self.levels.iter().map(|&level| match level {
                                    0 => null,
                                    _ => *next.next().expect("a value per valid row"),
                                }));
                            }
                        }
                        (Dictionary::Strings { child, .. }, Some(rows)) => {
                            let rows = to_bytes(rows, Some(dictionary), done, kept.as_ref());
                            let mut next = self.indices.iter();
                            for row in 0..take {
                                let out = kept.as_ref().is_none_or(|kept| kept.take(done + row));
                                if !all_valid && self.levels[row] == 0 {
                                    if out {
                                        rows.rows.push(None);
                                    }
                                    continue;
                                }
                                let index = *next.next().expect("a value per valid row") as usize;
                                if out {
                                    rows.push_dictionary(child, index);
                                }
                            }
                        }
                        (Dictionary::Values(values, _), _) => {
                            gather(values, &self.indices, &mut vector, done, take, all_valid, &self.levels);
                        }
                        (Dictionary::Strings { .. }, None) => unreachable!("strings are read as strings"),
                    }
                }
            }
            page.rows -= take;
            done += take;
        }
        // the rows that come out
        let out = keep.map_or(count, <[u32]>::len);
        match strings {
            Some(StringRows::Indices(indices)) => {
                let Some(Dictionary::Strings { child, hashes }) = &self.dictionary else {
                    // a chunk of no rows, or every row NULL in plain pages
                    let mut nulls = Vector::new(self.column.ty.clone(), out);
                    for row in 0..out {
                        nulls.validity_mut().set_invalid(row);
                    }
                    return Ok(nulls);
                };
                let indices = match keep {
                    Some(keep) => keep.iter().map(|&row| indices[row as usize]).collect(),
                    None => indices,
                };
                let mut dictionary = child.clone();
                dictionary.slice(&SelectionVector::from_vec(indices), out);
                dictionary.set_dictionary_hashes(Arc::clone(hashes));
                Ok(dictionary)
            }
            Some(StringRows::Bytes(rows)) => {
                debug_assert_eq!(rows.rows.len(), out, "a string for each row kept");
                let mut flat = Vector::new(self.column.ty.clone(), out);
                flat.set_strs(rows.rows.iter().map(|row| match row {
                    Some(row) => rows.bytes(*row),
                    None => &[][..],
                }));
                let validity = flat.validity_mut();
                for (row, value) in rows.rows.iter().enumerate() {
                    if value.is_none() {
                        validity.set_invalid(row);
                    }
                }
                Ok(flat)
            }
            None => {
                if let (Some(indices), Some(Dictionary::Values(values, _))) = (entries, &self.dictionary) {
                    // every row of the dictionary
                    let indices = match keep {
                        Some(keep) => keep.iter().map(|&row| indices[row as usize]).collect(),
                        None => indices,
                    };
                    let mut of_dictionary = values.clone();
                    of_dictionary.slice(&SelectionVector::from_vec(indices), out);
                    self.spare = Some(vector);
                    return Ok(of_dictionary);
                }
                self.spare = Some(vector.clone());
                if let Some(keep) = keep {
                    vector.slice(&SelectionVector::from_vec(keep.to_vec()), out);
                }
                Ok(vector)
            }
        }
    }
}

/// Which rows of a batch come out of it.
struct Kept {
    mask: Vec<bool>,
}

impl Kept {
    /// Of `count` rows, those of `rows`.
    fn new(rows: &[u32], count: usize) -> Self {
        let mut mask = vec![false; count];
        for &row in rows {
            mask[row as usize] = true;
        }
        Self { mask }
    }

    /// Whether `row` comes out.
    fn take(&self, row: usize) -> bool {
        self.mask[row]
    }
}

/// Whether an index of `indices` is past a dictionary of `entries` entries: their largest, which adds no branch for
/// each index as `any` would.
fn past_dictionary(indices: &[u32], entries: usize) -> bool {
    !indices.is_empty() && indices.iter().fold(0u32, |most, &index| most.max(index)) as usize >= entries
}

/// The rows of a batch of strings as bytes, the `done` rows before turned from dictionary indices where they were:
/// of those, the ones `kept` keeps, where only some come out.
fn to_bytes<'a>(
    rows: &'a mut StringRows,
    dictionary: Option<&Dictionary>,
    done: usize,
    kept: Option<&Kept>,
) -> &'a mut ByteRows {
    if let StringRows::Indices(indices) = rows {
        let mut bytes = ByteRows::default();
        for (row, &index) in indices[..done].iter().enumerate() {
            if !kept.is_none_or(|kept| kept.take(row)) {
                continue;
            }
            match dictionary {
                Some(Dictionary::Strings { child, .. }) if (index as usize) < child.capacity() - 1 => {
                    bytes.push_dictionary(child, index as usize);
                }
                _ => bytes.rows.push(None),
            }
        }
        *rows = StringRows::Bytes(bytes);
    }
    match rows {
        StringRows::Bytes(bytes) => bytes,
        StringRows::Indices(_) => unreachable!("made bytes above"),
    }
}

/// The string at `pos` of PLAIN BYTE_ARRAY values, and where the next starts.
fn plain_string(buf: &[u8], pos: usize) -> Result<(&[u8], usize)> {
    let length = buf
        .get(pos..pos + 4)
        .map(|b| u32::from_le_bytes(b.try_into().expect("four bytes")) as usize)
        .ok_or_else(|| out_of_buffer("a string past the page"))?;
    let string = buf
        .get(pos + 4..pos + 4 + length)
        .ok_or_else(|| out_of_buffer("a string past the page"))?;
    Ok((string, pos + 4 + length))
}

/// The crate's error for a string that is not UTF-8, which the scan reports as C++ does.
fn not_utf8() -> ParquetError {
    ParquetError::General("encountered non UTF-8 data".into())
}

/// Whether `bytes` are UTF-8, checked many at once where the machine can.
fn valid_utf8(bytes: &[u8]) -> bool {
    simdutf8::basic::from_utf8(bytes).is_ok()
}

/// Whether `byte` is one of the bytes after the first of a character of more than one in UTF-8.
fn is_continuation(byte: u8) -> bool {
    byte & 0xC0 == 0x80
}

/// [`not_utf8`] for strings end to end in `bytes`, each ending at its end of `ends`: they are UTF-8 together, and
/// none ends within a character, exactly when each is.
fn check_joined_utf8(bytes: &[u8], ends: &[usize]) -> Result<()> {
    if valid_utf8(bytes) && !ends.iter().any(|&end| end < bytes.len() && is_continuation(bytes[end])) {
        Ok(())
    } else {
        Err(not_utf8())
    }
}

/// [`not_utf8`] for the PLAIN strings of `buf[from..to]`, each after its length, checked a run at a time. A length
/// whose four bytes are ASCII, as are those of every length below 128, parts the strings around it at characters'
/// edges, so a run of strings and such lengths is UTF-8 exactly when each string is; a length with a byte of 128 or
/// more (a string of 128 bytes or more) ends a run, and the next starts after it.
fn check_plain_utf8(buf: &[u8], from: usize, to: usize) -> Result<()> {
    let mut run = from;
    let mut pos = from;
    while pos < to {
        let (_, next) = plain_string(buf, pos)?;
        if !buf[pos..pos + 4].is_ascii() {
            if !valid_utf8(&buf[run..pos]) {
                return Err(not_utf8());
            }
            run = pos + 4;
        }
        pos = next;
    }
    if valid_utf8(&buf[run..to]) {
        Ok(())
    } else {
        Err(not_utf8())
    }
}

/// The bytes a PLAIN value of `kind` takes.
fn width(kind: Kind) -> usize {
    match kind {
        Kind::Int32(_) | Kind::Float => 4,
        Kind::Int64(_) | Kind::Double => 8,
        Kind::Boolean | Kind::String | Kind::ByteLength => 0,
    }
}

/// Writes `count` PLAIN values of `kind` from `buf[pos..]` to rows `at..` of `out`, and gives the bytes they took.
/// Booleans are bits, from `*bit`, and take none of `pos`.
fn write_plain(
    kind: Kind,
    buf: &[u8],
    pos: usize,
    out: &mut Vector,
    at: usize,
    count: usize,
    bit: &mut usize,
) -> Result<usize> {
    macro_rules! convert {
        ($n:literal, $from:ty, $physical:expr) => {{
            let values = plain::<$n>(buf, pos, count)?;
            match $physical {
                PhysicalType::Int8 => convert!(@write values, $from, i8),
                PhysicalType::Int16 => convert!(@write values, $from, i16),
                PhysicalType::Int32 => convert!(@write values, $from, i32),
                PhysicalType::Int64 => convert!(@write values, $from, i64),
                PhysicalType::Int128 => convert!(@write values, $from, i128),
                PhysicalType::UInt8 => convert!(@write values, $from, u8),
                PhysicalType::UInt16 => convert!(@write values, $from, u16),
                PhysicalType::UInt32 => convert!(@write values, $from, u32),
                PhysicalType::UInt64 => convert!(@write values, $from, u64),
                other => return Err(ParquetError::NYI(format!("integers read as {other:?}"))),
            }
        }};
        (@write $values:expr, $from:ty, $to:ty) => {{
            for (slot, value) in out.data_mut::<$to>()[at..at + count].iter_mut().zip($values) {
                *slot = <$from>::from_le_bytes(*value) as $to;
            }
        }};
    }
    match kind {
        Kind::Int32(physical) => convert!(4, i32, physical),
        Kind::Int64(physical) => convert!(8, i64, physical),
        Kind::Float => {
            for (slot, value) in out.data_mut::<f32>()[at..at + count]
                .iter_mut()
                .zip(plain::<4>(buf, pos, count)?)
            {
                *slot = f32::from_le_bytes(*value);
            }
        }
        Kind::Double => {
            for (slot, value) in out.data_mut::<f64>()[at..at + count]
                .iter_mut()
                .zip(plain::<8>(buf, pos, count)?)
            {
                *slot = f64::from_le_bytes(*value);
            }
        }
        Kind::Boolean => {
            let bits = buf.get(pos..).unwrap_or_default();
            if (*bit + count).div_ceil(8) > bits.len() {
                return Err(out_of_buffer("booleans past the page"));
            }
            for slot in &mut out.data_mut::<bool>()[at..at + count] {
                *slot = bits[*bit / 8] >> (*bit % 8) & 1 == 1;
                *bit += 1;
            }
        }
        Kind::ByteLength => {
            let mut next = pos;
            for slot in &mut out.data_mut::<i64>()[at..at + count] {
                let (string, after) = plain_string(buf, next)?;
                *slot = string.len() as i64;
                next = after;
            }
            return Ok(next - pos);
        }
        Kind::String => unreachable!("strings are read as strings"),
    }
    Ok(match kind {
        Kind::Boolean => 0,
        kind => count * width(kind),
    })
}

/// Copies the values of `values`, those of the rows that are not NULL in order, to the rows `at..` of `out` whose
/// level is not 0.
fn spread(values: &Vector, out: &mut Vector, at: usize, levels: &[u32]) {
    macro_rules! spread_as {
        ($t:ty) => {{
            let from = values.data::<$t>();
            let to = &mut out.data_mut::<$t>()[at..at + levels.len()];
            let mut next = 0;
            for (slot, &level) in to.iter_mut().zip(levels) {
                if level != 0 {
                    *slot = from[next];
                    next += 1;
                }
            }
        }};
    }
    match values.logical_type().physical_type() {
        PhysicalType::Bool => spread_as!(bool),
        PhysicalType::Int8 => spread_as!(i8),
        PhysicalType::Int16 => spread_as!(i16),
        PhysicalType::Int32 => spread_as!(i32),
        PhysicalType::Int64 => spread_as!(i64),
        PhysicalType::Int128 => spread_as!(i128),
        PhysicalType::UInt8 => spread_as!(u8),
        PhysicalType::UInt16 => spread_as!(u16),
        PhysicalType::UInt32 => spread_as!(u32),
        PhysicalType::UInt64 => spread_as!(u64),
        PhysicalType::Float => spread_as!(f32),
        PhysicalType::Double => spread_as!(f64),
        other => unreachable!("no column of {other:?} is read natively"),
    }
}

/// [`spread`], or the values as they are where every row has one.
fn place(values: &Vector, out: &mut Vector, at: usize, count: usize, all_valid: bool, levels: &[u32]) {
    if all_valid {
        let ones = vec![1u32; count];
        spread(values, out, at, &ones);
    } else {
        spread(values, out, at, levels);
    }
}

/// The dictionary entries `indices` (those of the rows that are not NULL) at rows `at..at + count` of `out`.
fn gather(
    dictionary: &Vector,
    indices: &[u32],
    out: &mut Vector,
    at: usize,
    count: usize,
    all_valid: bool,
    levels: &[u32],
) {
    macro_rules! gather_as {
        ($t:ty) => {{
            let from = dictionary.data::<$t>();
            let to = &mut out.data_mut::<$t>()[at..at + count];
            if all_valid {
                for (slot, &index) in to.iter_mut().zip(indices) {
                    *slot = from[index as usize];
                }
            } else {
                let mut next = indices.iter();
                for (slot, &level) in to.iter_mut().zip(levels) {
                    if level != 0 {
                        *slot = from[*next.next().expect("a value per valid row") as usize];
                    }
                }
            }
        }};
    }
    match dictionary.logical_type().physical_type() {
        PhysicalType::Bool => gather_as!(bool),
        PhysicalType::Int8 => gather_as!(i8),
        PhysicalType::Int16 => gather_as!(i16),
        PhysicalType::Int32 => gather_as!(i32),
        PhysicalType::Int64 => gather_as!(i64),
        PhysicalType::Int128 => gather_as!(i128),
        PhysicalType::UInt8 => gather_as!(u8),
        PhysicalType::UInt16 => gather_as!(u16),
        PhysicalType::UInt32 => gather_as!(u32),
        PhysicalType::UInt64 => gather_as!(u64),
        PhysicalType::Float => gather_as!(f32),
        PhysicalType::Double => gather_as!(f64),
        other => unreachable!("no column of {other:?} is read natively"),
    }
}

/// The rows of a batch the native reader read: the vector of each column read, in the order of the read roots.
#[derive(Debug)]
pub(super) struct NativeBatch {
    /// the rows read
    pub rows: usize,
    /// of each column, the rows that come out: all of those read, or those the reader's filters kept
    pub columns: Vec<Vector>,
    /// what the reader's filters did to the batch, where it has filters
    pub filtered: Option<NativeFiltered>,
}

impl NativeBatch {
    /// The rows that come out: those the reader's filters kept, or all those read.
    pub(super) fn kept(&self) -> usize {
        self.filtered.as_ref().map_or(self.rows, |filtered| filtered.kept)
    }

    /// Whether the reader read past the batch by its row numbers ([`RowSkip`]): no rows, and no filter ran.
    pub(super) fn read_past(&self) -> bool {
        self.filtered
            .as_ref()
            .is_some_and(|filtered| filtered.kept == 0 && filtered.ran.is_empty())
    }
}

/// The conjuncts of a scan's filter on one column, which the reader runs as it reads (`PlainSelect` of the filters
/// of a `TableFilterSet`): the column of the reader, its conjuncts with the column as `Reference(0)`, and which of
/// the scan's filter columns they are (`ScanFilters::columns`).
#[derive(Debug, Clone)]
pub(super) struct NativeFilter {
    pub column: usize,
    pub exprs: Vec<crate::planner::expression::BoundExpr>,
    pub at: usize,
    pub shared: Option<SharedValue>,
}

/// A value of the column of a filter (at 0) that its expressions read at 1, a cast or a function of it, made once for
/// them all, and for the pushed field of the scan it is, if it is one.
#[derive(Debug, Clone)]
pub(super) struct SharedValue {
    pub value: crate::planner::expression::BoundExpr,
    pub field: Option<usize>,
}

/// What the reader's filters did to a batch: the rows they kept, which of the scan's filter columns ran, in turn
/// (the scan runs the others), and which left no row.
#[derive(Debug, Clone)]
pub(super) struct NativeFiltered {
    pub kept: usize,
    pub ran: Vec<usize>,
    pub emptied_by: Option<usize>,
    /// the pushed fields of the scan the filters made on the way, for the rows kept
    pub made: Vec<(usize, Vector)>,
}

impl NativeColumn {
    /// Whether rows can be grouped by the dictionary indices of this column: strings, which come out as dictionary
    /// vectors of the chunk's dictionary.
    pub(super) fn groups_by_dictionary(&self) -> bool {
        self.kind == Kind::String
    }

    /// Whether the values of this column can be added up as integers of 64 bits: integers and decimals stored as
    /// INT32 or INT64, read as a signed type. Not timestamps.
    pub(super) fn adds_up(&self) -> bool {
        !matches!(self.ty.id(), LogicalTypeId::Timestamp | LogicalTypeId::TimestampTz)
            && matches!(
                self.kind,
                Kind::Int32(PhysicalType::Int8 | PhysicalType::Int16 | PhysicalType::Int32 | PhysicalType::Int64)
                    | Kind::Int64(PhysicalType::Int8 | PhysicalType::Int16 | PhysicalType::Int32 | PhysicalType::Int64)
            )
    }
}

/// What the native reader works out by group rather than giving out the rows (`docs/PARQUET_DECODER.md`): of its
/// columns, those the rows are grouped by ([`NativeColumn::groups_by_dictionary`]) and those whose values are added
/// up ([`NativeColumn::adds_up`]).
#[derive(Debug, Clone)]
pub(super) struct NativeAggregate {
    pub groups: Vec<usize>,
    pub values: Vec<usize>,
    /// [`super::parquet::RowsOnly`]: the row groups started once it is set are read as rows
    pub rows_only: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// The most combinations of the dictionaries' entries a row group is worked out by; one of more is read as rows.
pub(super) const MAX_COMBINATIONS: usize = 1 << 16;

/// The totals of a row group by the combination of the entries of its group columns' dictionaries, of those
/// combinations its rows have.
#[derive(Debug)]
pub(super) struct RowGroupTotals {
    /// by group column: its dictionary (with the NULL as its last entry), and the entry of each combination
    pub groups: Vec<(Vector, Vec<u32>)>,
    pub rows: Vec<u64>,
    /// by column added up: the sum and the values that are not NULL of each combination
    pub sums: Vec<Vec<i128>>,
    pub valid: Vec<Vec<u64>>,
}

/// What the native reader gives: rows, or the totals of a row group.
#[derive(Debug)]
pub(super) enum NativeOutput {
    Rows(NativeBatch),
    Totals(RowGroupTotals),
}

/// The most counters of a [`Histogram`]: combinations by entries of the dictionary.
const MAX_HISTOGRAM: usize = 1 << 16;

/// How many rows of a row group each combination has with each entry of the dictionary of a column of values, for
/// the batches that gave the column as dictionary indices ([`ColumnReader::entry_indices`]): its sums are the counts
/// by the entries' values, and the values are never gathered.
struct Histogram {
    dictionary: Vector,
    entries: usize,
    /// combination `c`, entry `e`: `counts[c * entries + e]`
    counts: Vec<u64>,
}

/// The totals of the batches of a row group whose group columns came out as dictionary vectors.
struct Totals {
    /// by group column: the dictionary, its id, and the stride of its index in a combination
    dictionaries: Vec<(Vector, u64, usize)>,
    rows: Vec<u64>,
    sums: Vec<Vec<i128>>,
    valid: Vec<Vec<u64>>,
    /// by column of values: its histogram, once a batch gave it as dictionary indices; the rows of the batches
    /// whose first column of values went into its histogram are counted from it
    histograms: Vec<Option<Histogram>>,
    /// scratch: the combination of each row of a batch
    codes: Vec<u32>,
}

impl Totals {
    /// Totals for the dictionaries of `groups` (dictionary vectors), `values` columns added up; none where they make
    /// too many combinations.
    fn new(groups: &[&Vector], values: usize) -> Option<Self> {
        let mut dictionaries = Vec::with_capacity(groups.len());
        let mut combinations = 1usize;
        for vector in groups {
            let (_, child, hashes) = vector.dictionary_hashes()?;
            let entries = child.capacity().max(1);
            dictionaries.push((child.clone(), hashes.id(), combinations));
            combinations = combinations.checked_mul(entries).filter(|&c| c <= MAX_COMBINATIONS)?;
        }
        Some(Self {
            dictionaries,
            rows: vec![0; combinations],
            sums: vec![vec![0; combinations]; values],
            valid: vec![vec![0; combinations]; values],
            histograms: (0..values).map(|_| None).collect(),
            codes: Vec::new(),
        })
    }

    /// Adds the `count` rows of a batch: `groups` its group columns, `values` the columns added up. False, with
    /// nothing added, where a group column is not a dictionary vector of the dictionary of the batches before.
    fn add(&mut self, groups: &[&Vector], values: &[&Vector], count: usize) -> bool {
        let mut selections = Vec::with_capacity(groups.len());
        for (vector, (_, id, _)) in groups.iter().zip(&self.dictionaries) {
            match vector.dictionary_hashes() {
                Some((sel, _, hashes)) if hashes.id() == *id => match sel.indices() {
                    Some(indices) if indices.len() >= count => selections.push(&indices[..count]),
                    _ => return false,
                },
                _ => return false,
            }
        }
        // the combination of each row: of one group column, its index as it is
        let codes: &[u32] = match selections.as_slice() {
            [single] => single,
            _ => {
                self.codes.clear();
                self.codes.resize(count, 0);
                for (indices, (_, _, stride)) in selections.iter().zip(&self.dictionaries) {
                    let stride = *stride as u32;
                    for (code, &index) in self.codes.iter_mut().zip(*indices) {
                        *code += index * stride;
                    }
                }
                &self.codes
            }
        };
        let combinations = self.rows.len();
        if codes
            .iter()
            .copied()
            .max()
            .is_some_and(|code| code as usize >= combinations)
        {
            return false;
        }
        let few = combinations <= CODE_ENTRIES && count <= STANDARD_VECTOR_SIZE;
        // the rows of each combination, counted once where a column needs them
        let mut counted: Option<[u32; CODE_ENTRIES]> = None;
        let mut rows_counted = false;
        for (column, vector) in values.iter().enumerate() {
            if let Some((indices, dictionary)) = vector.dictionary()
                && let Some(indices) = indices.indices().filter(|indices| indices.len() >= count)
            {
                let entries = dictionary.capacity().max(1);
                let histogram = match &mut self.histograms[column] {
                    Some(histogram) => Some(histogram),
                    slot @ None if combinations * entries <= MAX_HISTOGRAM => Some(slot.insert(Histogram {
                        dictionary: dictionary.clone(),
                        entries,
                        counts: vec![0; combinations * entries],
                    })),
                    None => None,
                };
                if let Some(histogram) = histogram.filter(|histogram| histogram.entries == entries) {
                    let entries = entries as u32;
                    for (&code, &index) in codes.iter().zip(&indices[..count]) {
                        histogram.counts[(code * entries + index) as usize] += 1;
                    }
                    rows_counted |= column == 0;
                    continue;
                }
                // too many counters: added up as the values are
                macro_rules! add_as {
                    ($t:ty) => {{
                        let data = dictionary.data::<$t>();
                        for (&code, &index) in codes.iter().zip(&indices[..count]) {
                            self.sums[column][code as usize] += i128::from(data[index as usize]);
                            self.valid[column][code as usize] += 1;
                        }
                    }};
                }
                add_typed!(dictionary, add_as);
                continue;
            }
            let (sums, valid) = (&mut self.sums[column], &mut self.valid[column]);
            if few && vector.validity().all_valid() {
                let counts = *counted.get_or_insert_with(|| count_codes(codes));
                let identity = SelectionVector::Identity;
                macro_rules! add_as {
                    ($t:ty) => {
                        direct_sums(
                            &vector.data::<$t>()[..count],
                            &identity,
                            codes,
                            combinations,
                        )
                    };
                }
                let batch = add_typed!(vector, add_as);
                for ((sum, add), (valid, &n)) in sums.iter_mut().zip(batch).zip(valid.iter_mut().zip(&counts)) {
                    *sum += add;
                    *valid += u64::from(n);
                }
                continue;
            }
            let validity = vector.validity();
            macro_rules! add_as {
                ($t:ty) => {{
                    let data = &vector.data::<$t>()[..count];
                    for (row, (&code, &value)) in codes.iter().zip(data).enumerate() {
                        if validity.is_valid(row) {
                            sums[code as usize] += i128::from(value);
                            valid[code as usize] += 1;
                        }
                    }
                }};
            }
            add_typed!(vector, add_as);
        }
        if !rows_counted {
            match counted {
                Some(counts) => self
                    .rows
                    .iter_mut()
                    .zip(&counts)
                    .for_each(|(total, &n)| *total += u64::from(n)),
                None if few => {
                    let counts = count_codes(codes);
                    self.rows
                        .iter_mut()
                        .zip(&counts)
                        .for_each(|(total, &n)| *total += u64::from(n));
                }
                None => codes.iter().for_each(|&code| self.rows[code as usize] += 1),
            }
        }
        true
    }

    /// The totals of the combinations the rows have.
    fn finish(mut self) -> Option<RowGroupTotals> {
        // the histograms' counts by the values of their entries
        for (column, histogram) in self.histograms.iter().enumerate() {
            let Some(histogram) = histogram else { continue };
            let entries = histogram.entries;
            macro_rules! add_as {
                ($t:ty) => {{
                    let data = histogram.dictionary.data::<$t>();
                    for (code, counts) in histogram.counts.chunks_exact(entries).enumerate() {
                        let (mut sum, mut rows) = (0i128, 0u64);
                        for (&n, &value) in counts.iter().zip(data) {
                            sum += i128::from(value) * i128::from(n);
                            rows += n;
                        }
                        self.sums[column][code] += sum;
                        self.valid[column][code] += rows;
                        if column == 0 {
                            self.rows[code] += rows;
                        }
                    }
                }};
            }
            add_typed!(histogram.dictionary, add_as);
        }
        let present: Vec<usize> = (0..self.rows.len()).filter(|&code| self.rows[code] > 0).collect();
        if present.is_empty() {
            return None;
        }
        let groups = self
            .dictionaries
            .into_iter()
            .map(|(child, _, stride)| {
                let entries = child.capacity().max(1);
                let of = present.iter().map(|&code| ((code / stride) % entries) as u32).collect();
                (child, of)
            })
            .collect();
        let pick = |column: &Vec<i128>| present.iter().map(|&code| column[code]).collect();
        let pick_valid = |column: &Vec<u64>| present.iter().map(|&code| column[code]).collect();
        Some(RowGroupTotals {
            groups,
            rows: present.iter().map(|&code| self.rows[code]).collect(),
            sums: self.sums.iter().map(pick).collect(),
            valid: self.valid.iter().map(pick_valid).collect(),
        })
    }
}

/// Runs `$add!(T)` for the integer type `T` of the values of `$vector`, a column [`Totals`] adds up.
macro_rules! add_typed {
    ($vector:expr, $add:ident) => {
        match $vector.logical_type().physical_type() {
            PhysicalType::Int8 => $add!(i8),
            PhysicalType::Int16 => $add!(i16),
            PhysicalType::Int32 => $add!(i32),
            PhysicalType::Int64 => $add!(i64),
            other => unreachable!("columns of {other:?} are not added up"),
        }
    };
}
use add_typed;

/// Reads the row groups `groups` of a file, `STANDARD_VECTOR_SIZE` rows at a time.
pub(super) struct NativeReader {
    input: PrefetchFile,
    metadata: Arc<ParquetMetaData>,
    columns: Vec<NativeColumn>,
    groups: VecDeque<usize>,
    readers: Vec<ColumnReader>,
    /// the rows of the row group being read not read yet
    rows: usize,
    batch_size: usize,
    /// what is worked out by group, and the totals of the row group being read so far
    aggregate: Option<NativeAggregate>,
    totals: Option<Totals>,
    /// the row group being read has a batch whose groups make too many combinations: read as rows
    as_rows: bool,
    /// the filters run as each batch is read, by which the other columns are read for the rows they keep only
    filters: Vec<NativeFilter>,
    /// the filters on the file row numbers, by which a batch none of whose rows they can keep is read past
    row_skip: Option<RowSkip>,
    /// the file row number of the first row of the row group being read, and its rows
    group_first: u64,
    group_rows: usize,
}

/// Filters on the file row numbers (the conjuncts of a scan's filters, and the join filters of a semi join of a
/// Top-N's late materialization), checked against the row numbers of each batch as a whole, as C++'s
/// `RowNumberColumnReader::Filter` checks a vector with `CheckRowIdFilter`: a batch none of whose rows can pass is
/// read past and given as no rows.
#[derive(Debug)]
pub(super) struct RowSkip {
    /// the conjuncts, which read only the columns of `numbered`
    pub exprs: Vec<crate::planner::expression::BoundExpr>,
    /// the columns of the scan that are the file row number
    pub numbered: Vec<usize>,
    /// the file row number each row group starts at
    pub starts: Vec<u64>,
}

impl RowSkip {
    /// Whether a row numbered `first..first + rows` may pass.
    fn may_pass(&self, first: u64, rows: usize) -> bool {
        let zone = |at: usize| {
            self.numbered.contains(&at).then(|| crate::catalog::ColumnZone {
                min: Some(pintaildb_common::value::Value::bigint(first as i64)),
                max: Some(pintaildb_common::value::Value::bigint((first + rows as u64 - 1) as i64)),
                ..Default::default()
            })
        };
        rows == 0
            || !self
                .exprs
                .iter()
                .any(|expr| crate::execution::zone_map::never_true(&zone, expr))
    }
}

impl std::fmt::Debug for NativeReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "NativeReader({} columns, {} row groups left)",
            self.columns.len(),
            self.groups.len()
        )
    }
}

impl NativeReader {
    pub(super) fn new(
        input: PrefetchFile,
        metadata: Arc<ParquetMetaData>,
        columns: Vec<NativeColumn>,
        groups: Vec<usize>,
        batch_size: usize,
        aggregate: Option<NativeAggregate>,
    ) -> Self {
        Self {
            input,
            metadata,
            columns,
            groups: groups.into(),
            readers: Vec::new(),
            rows: 0,
            batch_size,
            aggregate,
            totals: None,
            as_rows: false,
            filters: Vec::new(),
            row_skip: None,
            group_first: 0,
            group_rows: 0,
        }
    }

    /// The reader with filters on the file row numbers, by which it reads past batches they rule out. Not with an
    /// aggregate, which reads every row.
    pub(super) fn with_row_skip(mut self, skip: Option<RowSkip>) -> Self {
        if self.aggregate.is_none() {
            self.row_skip = skip;
        }
        self
    }

    /// The reader with `filters` to run as it reads each batch: the other columns are read for the rows they keep.
    /// Not with an aggregate, which reads every row.
    pub(super) fn with_filters(mut self, filters: Vec<NativeFilter>) -> Self {
        if self.aggregate.is_none() {
            self.filters = filters;
        }
        self
    }

    /// The next `rows` rows: the columns of the filters first, a filter at a time over the rows the ones before kept,
    /// then the other columns for the rows that are left (`ParquetReader::Scan` with `PlainSelect`).
    fn read_filtered(&mut self, rows: usize) -> Result<NativeBatch> {
        // of each column read so far, its rows: those kept when it was read, all of them while `None`
        let mut read: Vec<Option<(Vector, Option<Vec<u32>>)>> = vec![None; self.readers.len()];
        // the rows kept so far, all of them while `None`
        let mut keep: Option<Vec<u32>> = None;
        let mut ran = Vec::new();
        let mut emptied_by = None;
        // the pushed fields made so far, each with the rows it was made for, as of a column read
        let mut made: Vec<(usize, Vector, Option<Vec<u32>>)> = Vec::new();
        for filter in &self.filters {
            if keep.as_ref().is_some_and(Vec::is_empty) {
                break;
            }
            // the column for the rows the filters before kept
            let part = self.readers[filter.column].read_rows(rows, keep.as_deref())?;
            let mut rows_of: Vec<u32> = match &keep {
                Some(keep) => keep.clone(),
                None => (0..rows as u32).collect(),
            };
            let mut chunk = DataChunk::from_columns(vec![part.clone()], rows_of.len());
            let mut failed = false;
            for expr in &filter.exprs {
                if let Some(shared) = &filter.shared
                    && chunk.column_count() == 1
                    && reads_column(expr, 1)
                {
                    let Ok(value) = crate::execution::expression_executor::execute(&shared.value, &chunk) else {
                        failed = true;
                        break;
                    };
                    chunk = DataChunk::from_columns(vec![chunk.column(0).clone(), value], chunk.len());
                }
                // a filter that fails is left to the scan, which runs it again and says why
                let Ok((sel, matched)) = crate::execution::expression_executor::select(expr, &chunk) else {
                    failed = true;
                    break;
                };
                if matched != chunk.len() {
                    rows_of = (0..matched).map(|at| rows_of[sel.get(at)]).collect();
                    chunk.slice(&sel, matched);
                }
                if matched == 0 {
                    break;
                }
            }
            read[filter.column] = Some((part, keep.clone()));
            if failed {
                break;
            }
            ran.push(filter.at);
            if rows_of.is_empty() {
                emptied_by = Some(filter.at);
            }
            keep = (rows_of.len() < rows).then_some(rows_of);
            if let Some(field) = filter.shared.as_ref().and_then(|shared| shared.field)
                && chunk.column_count() > 1
            {
                made.push((field, chunk.column(1).clone(), keep.clone()));
            }
        }
        let kept = keep.as_ref().map_or(rows, Vec::len);
        let made = made
            .into_iter()
            .map(|(field, vector, of)| {
                (
                    field,
                    match &keep {
                        Some(keep) => kept_rows(vector, of, keep),
                        None => vector,
                    },
                )
            })
            .collect();
        let columns = read
            .into_iter()
            .zip(&mut self.readers)
            .map(|(read, reader)| match (read, &keep) {
                (Some((part, _)), None) => Ok(part),
                (Some((part, of)), Some(keep)) => Ok(kept_rows(part, of, keep)),
                // no row of the batch kept: the column passed over, whole pages where a run of such batches covers them
                (None, Some(keep)) if keep.is_empty() => reader.skip(rows),
                (None, keep) => reader.read_rows(rows, keep.as_deref()),
            })
            .collect::<Result<_>>()?;
        Ok(NativeBatch {
            rows,
            columns,
            filtered: Some(NativeFiltered {
                kept,
                ran,
                emptied_by,
                made,
            }),
        })
    }

    fn next_output(&mut self) -> Result<Option<NativeOutput>> {
        loop {
            if self.rows == 0 {
                // the totals of the row group just read
                if let Some(totals) = self.totals.take().and_then(Totals::finish) {
                    return Ok(Some(NativeOutput::Totals(totals)));
                }
                let Some(group) = self.groups.pop_front() else {
                    return Ok(None);
                };
                self.rows = self.metadata.row_group(group).num_rows().max(0) as usize;
                self.group_rows = self.rows;
                self.group_first = self.row_skip.as_ref().map_or(0, |skip| skip.starts[group]);
                self.as_rows = self
                    .aggregate
                    .as_ref()
                    .is_some_and(|aggregate| aggregate.rows_only.load(std::sync::atomic::Ordering::Relaxed));
                self.readers = self
                    .columns
                    .iter()
                    .map(|column| ColumnReader::new(&self.input, &self.metadata, group, column))
                    .collect::<Result<_>>()?;
                if let Some(aggregate) = self.aggregate.as_ref().filter(|_| !self.as_rows) {
                    for &at in &aggregate.values {
                        self.readers[at].entry_indices = true;
                    }
                }
                continue;
            }
            let rows = self.rows.min(self.batch_size);
            if let Some(skip) = &self.row_skip
                && !skip.may_pass(self.group_first + (self.group_rows - self.rows) as u64, rows)
            {
                // every column read past: no rows of it
                let columns = self
                    .readers
                    .iter_mut()
                    .map(|reader| reader.skip(rows))
                    .collect::<Result<_>>()?;
                self.rows -= rows;
                return Ok(Some(NativeOutput::Rows(NativeBatch {
                    rows,
                    columns,
                    filtered: Some(NativeFiltered {
                        kept: 0,
                        ran: Vec::new(),
                        emptied_by: None,
                        made: Vec::new(),
                    }),
                })));
            }
            if !self.filters.is_empty() {
                let batch = self.read_filtered(rows)?;
                self.rows -= rows;
                return Ok(Some(NativeOutput::Rows(batch)));
            }
            let columns: Vec<Vector> = self
                .readers
                .iter_mut()
                .map(|reader| reader.read(rows))
                .collect::<Result<_>>()?;
            self.rows -= rows;
            if let Some(aggregate) = &self.aggregate
                && !self.as_rows
            {
                let groups: Vec<&Vector> = aggregate.groups.iter().map(|&at| &columns[at]).collect();
                let values: Vec<&Vector> = aggregate.values.iter().map(|&at| &columns[at]).collect();
                if self.totals.is_none() {
                    self.totals = Totals::new(&groups, values.len());
                    self.as_rows = self.totals.is_none() && groups.iter().all(|g| g.dictionary().is_some());
                    if self.as_rows {
                        for &at in &aggregate.values {
                            self.readers[at].entry_indices = false;
                        }
                    }
                }
                if let Some(totals) = &mut self.totals
                    && totals.add(&groups, &values, rows)
                {
                    continue;
                }
            }
            return Ok(Some(NativeOutput::Rows(NativeBatch {
                rows,
                columns,
                filtered: None,
            })));
        }
    }
}

/// The rows `keep` of a vector that has the rows `of` of a batch, all of them while `None`.
fn kept_rows(mut vector: Vector, of: Option<Vec<u32>>, keep: &[u32]) -> Vector {
    // by where they are among the rows the vector has
    let at: Vec<u32> = match of {
        None => keep.to_vec(),
        Some(of) if of.len() == keep.len() => return vector,
        Some(of) => {
            let mut from = of.iter().enumerate();
            keep.iter()
                .map(|&row| from.find(|&(_, &read)| read == row).map_or(0, |(at, _)| at as u32))
                .collect()
        }
    };
    vector.slice(&SelectionVector::from_vec(at), keep.len());
    vector
}

/// Whether `expr` reads the column `at` of its chunk.
fn reads_column(expr: &crate::planner::expression::BoundExpr, at: usize) -> bool {
    let mut reads = false;
    expr.walk(&mut |e| reads |= matches!(e.kind, crate::planner::expression::BoundExprKind::Reference(of) if of == at));
    reads
}

impl Iterator for NativeReader {
    type Item = std::result::Result<NativeOutput, arrow::error::ArrowError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_output()
            .map_err(|e| arrow::error::ArrowError::ParquetError(e.to_string()))
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs of one value and bit-packed runs, of several widths, read back in pieces of any size.
    #[test]
    fn strings_are_checked_for_utf8_as_one_as_each_would_be() {
        let plain = |strings: &[&[u8]]| -> Vec<u8> {
            let mut buf = Vec::new();
            for string in strings {
                buf.extend_from_slice(&(string.len() as u32).to_le_bytes());
                buf.extend_from_slice(string);
            }
            buf
        };
        let cyrillic = "погода в москве".as_bytes();
        let long = "длинная строка ".repeat(10);
        assert!(long.len() >= 128);
        let ok = |strings: &[&[u8]]| {
            let buf = plain(strings);
            check_plain_utf8(&buf, 0, buf.len()).is_ok()
        };
        assert!(ok(&[b"", b"abc", cyrillic, b""]));
        // a length whose bytes are not all ASCII ends a run of strings checked as one
        assert!(ok(&[cyrillic, long.as_bytes(), b"x"]));
        assert!(ok(&[long.as_bytes(), long.as_bytes(), cyrillic, long.as_bytes()]));
        // a string cut within a character, just before such a length, and one that starts within one just after
        assert!(!ok(&[b"ab\xC3", long.as_bytes()]));
        assert!(!ok(&[long.as_bytes(), b"\xA0", b"x"]));
        assert!(!ok(&[cyrillic, long.as_bytes(), b"\xF0\x9F"]));
        assert!(!ok(&[b"abc", b"\xFF", cyrillic]));
        assert!(!ok(&[long.as_bytes(), b"ab\xC3"]));
        // the two halves of a character in strings side by side: neither is UTF-8
        assert!(!ok(&[b"a\xD0", b"\xB0b"]));
        let joined = |strings: &[&[u8]]| {
            let mut bytes = Vec::new();
            let mut ends = Vec::new();
            for string in strings {
                bytes.extend_from_slice(string);
                ends.push(bytes.len());
            }
            check_joined_utf8(&bytes, &ends).is_ok()
        };
        assert!(joined(&[cyrillic, b"", b"abc", cyrillic]));
        assert!(!joined(&[b"a\xD0", b"\xB0b"]));
        assert!(!joined(&[b"abc", b"\xFF"]));
        assert!(joined(&[]));
    }

    #[test]
    fn hybrid_runs_read_back() {
        for width in [1u32, 2, 3, 5, 8, 13, 17, 32] {
            let mask = if width == 32 { u32::MAX } else { (1 << width) - 1 };
            let values: Vec<u32> = (0..24u32).map(|i| i.wrapping_mul(2_654_435_761) & mask).collect();
            // a run of 5 of the value 1, then three bit-packed groups of 8
            let mut data = vec![5 << 1];
            data.extend_from_slice(&1u32.to_le_bytes()[..width.div_ceil(8) as usize]);
            data.push((3 << 1) | 1);
            let mut bits = 0u128;
            let mut held = 0;
            for &value in &values {
                bits |= u128::from(value) << held;
                held += width;
                while held >= 8 {
                    data.push(bits as u8);
                    bits >>= 8;
                    held -= 8;
                }
            }
            let len = data.len();
            for piece in [1, 3, 7, 29] {
                let mut runs = Hybrid::new(Bytes::from(data.clone()), 0, len, width).unwrap();
                let mut out = Vec::new();
                while out.len() < 29 {
                    let mut buf = vec![0u32; piece.min(29 - out.len())];
                    runs.read(&mut buf).unwrap();
                    out.extend(buf);
                }
                let mut expected = vec![1u32; 5];
                expected.extend(&values);
                assert_eq!(out, expected, "width {width}, pieces of {piece}");
            }
        }
    }
}
