//! The chunk codec: chunks as bytes, for exchanges between processes and machines (`docs/DISTRIBUTED.md` §5.4).
//!
//! A [`FrameWriter`] packs chunks into a frame; [`decode_frame`] gives them back. Vectors travel as they are: a
//! constant as one row, a sequence as its start and increment, and a dictionary as its selection and its values, which
//! a frame holds once however many of its chunks select from them. A frame decodes on its own, so it can be read again
//! or by another reader.
//!
//! Version 1, every integer little-endian:
//!
//! ```text
//! frame:      "PTF" version:u8 flags:u8 rows:u64 chunks:u32 body_len:u32 [stored_len:u32 if LZ4] body
//! body:       chunk*                            (LZ4 block of the whole body when flags & 1)
//! chunk:      rows:u32 columns:u32 vector*
//! vector:     tag:u8 then by tag
//!   FLAT        validity payload(rows)
//!   CONSTANT    validity payload(1)
//!   DICTIONARY  sel:u32*rows child_rows:u32 vector(child_rows)
//!   DICT_NEW    index:u32 sel:u32*rows child_rows:u32 vector(child_rows)      (the frame's dictionary `index`)
//!   DICT_REF    index:u32 sel:u32*rows                                        (one defined before in the frame)
//!   SEQUENCE    start:i64 increment:i64
//! validity:   0 (all valid) | 1 entries:u64*ceil(rows / 64)
//! payload:    by physical type
//!   fixed width   rows * size bytes, as the vector stores them
//!   VARCHAR       lengths:u32*rows bytes_len:u64 bytes                       (a NULL has length 0)
//!   LIST          entries:(offset:u64 length:u64)*rows child_rows:u64 vector(child_rows)
//!   STRUCT        vector(rows) per child
//!   ARRAY         vector(rows * array_size)
//! ```
//!
//! Decoding checks what a peer could get wrong: a BOOLEAN must be 0 or 1, a VARCHAR valid UTF-8, a list entry and a
//! dictionary index inside their child. Bad bytes give an error, never a vector that breaks a later reader.

use super::{Aux, DataBuffer, DictionaryHashes, Flat, Repr, SelectionVector, ValidityMask, Vector};
use crate::types::{LogicalType, LogicalTypeId, PhysicalType};
use crate::vector::DataChunk;
use crate::{Error, ErrorKind, Result};
use std::collections::HashMap;
use std::sync::Arc;

const MAGIC: &[u8; 3] = b"PTF";
/// The version of the format that this code writes and reads.
pub const FRAME_VERSION: u8 = 1;
const FLAG_LZ4: u8 = 1;

const FLAT: u8 = 0;
const CONSTANT: u8 = 1;
const DICTIONARY: u8 = 2;
const DICT_NEW: u8 = 3;
const DICT_REF: u8 = 4;
const SEQUENCE: u8 = 5;

/// How a frame's body is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Compression {
    #[default]
    None,
    /// An LZ4 block: worth it only on a slow link (§5.4).
    Lz4,
}

/// A frame, as [`FrameWriter::finish`] gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedFrame {
    pub bytes: Vec<u8>,
    /// the rows of all its chunks
    pub rows: u64,
}

impl EncodedFrame {
    /// How its body is stored, from its header.
    pub fn compression(&self) -> Compression {
        match self.bytes.get(4) {
            Some(flags) if flags & FLAG_LZ4 != 0 => Compression::Lz4,
            _ => Compression::None,
        }
    }
}

/// Packs chunks into a frame.
#[derive(Debug, Default)]
pub struct FrameWriter {
    compression: Compression,
    body: Vec<u8>,
    rows: u64,
    chunks: u32,
    /// the dictionaries the frame holds, by the id of their hash cache, each with its index in the frame
    dictionaries: HashMap<u64, u32>,
}

impl FrameWriter {
    pub fn new(compression: Compression) -> Self {
        Self {
            compression,
            ..Self::default()
        }
    }

    /// Adds the rows of `chunk`.
    pub fn append(&mut self, chunk: &DataChunk) -> Result<()> {
        let count = chunk.len();
        let columns = chunk.column_count();
        put_u32(&mut self.body, to_u32(count)?);
        put_u32(&mut self.body, to_u32(columns)?);
        for column in chunk.columns() {
            self.vector(column, count)?;
        }
        self.rows += count as u64;
        self.chunks += 1;
        Ok(())
    }

    /// How the next frame's body is stored: a stream may choose frame by frame.
    pub fn set_compression(&mut self, compression: Compression) {
        self.compression = compression;
    }

    pub fn compression(&self) -> Compression {
        self.compression
    }

    /// LZ4 of the first `bytes` bytes of the frame's body, to measure how well and how fast it compresses: the bytes
    /// measured, what LZ4 made of them, and how long that took. The frame stays as it is.
    pub fn measure_lz4(&self, bytes: usize) -> (usize, usize, std::time::Duration) {
        let sample = &self.body[..bytes.min(self.body.len())];
        let started = std::time::Instant::now();
        let stored = lz4_flex::block::compress(sample).len();
        (sample.len(), stored, started.elapsed())
    }

    /// The bytes of the chunks added so far, before compression.
    pub fn len(&self) -> usize {
        self.body.len()
    }

    pub fn is_empty(&self) -> bool {
        self.chunks == 0
    }

    pub fn rows(&self) -> u64 {
        self.rows
    }

    /// The frame of the chunks added since the last one; the writer is empty again.
    pub fn finish(&mut self) -> Result<EncodedFrame> {
        let body = std::mem::take(&mut self.body);
        let mut bytes = Vec::with_capacity(body.len() + 32);
        bytes.extend_from_slice(MAGIC);
        bytes.push(FRAME_VERSION);
        let compressed = match self.compression {
            Compression::None => None,
            Compression::Lz4 => Some(lz4_flex::block::compress(&body)),
        };
        bytes.push(if compressed.is_some() { FLAG_LZ4 } else { 0 });
        put_u64(&mut bytes, self.rows);
        put_u32(&mut bytes, self.chunks);
        put_u32(&mut bytes, to_u32(body.len())?);
        match compressed {
            Some(stored) => {
                put_u32(&mut bytes, to_u32(stored.len())?);
                bytes.extend_from_slice(&stored);
            }
            None => bytes.extend_from_slice(&body),
        }
        let rows = std::mem::take(&mut self.rows);
        self.chunks = 0;
        self.dictionaries.clear();
        Ok(EncodedFrame { bytes, rows })
    }

    fn vector(&mut self, vector: &Vector, count: usize) -> Result<()> {
        match &vector.repr {
            Repr::Flat(flat) => {
                self.body.push(FLAT);
                self.flat(&vector.ty, flat, vector, count)
            }
            Repr::Constant(flat) => {
                self.body.push(CONSTANT);
                self.flat(&vector.ty, flat, vector, 1)
            }
            Repr::Sequence { start, increment } => {
                self.body.push(SEQUENCE);
                put_u64(&mut self.body, *start as u64);
                put_u64(&mut self.body, *increment as u64);
                Ok(())
            }
            Repr::Dictionary { sel, child, hashes } => {
                if let Some(cache) = hashes {
                    // values a scan or a function shares between chunks: once in the frame
                    if let Some(&index) = self.dictionaries.get(&cache.id()) {
                        self.body.push(DICT_REF);
                        put_u32(&mut self.body, index);
                        return self.selection(sel, count, cache.rows());
                    }
                    let index = to_u32(self.dictionaries.len())?;
                    self.dictionaries.insert(cache.id(), index);
                    self.body.push(DICT_NEW);
                    put_u32(&mut self.body, index);
                    self.selection(sel, count, cache.rows())?;
                    put_u32(&mut self.body, to_u32(cache.rows())?);
                    return self.vector(child, cache.rows());
                }
                let rows = (0..count).map(|row| sel.get(row) + 1).max().unwrap_or(0);
                if rows > count {
                    // more values than rows that select them, as after a filter: only the rows selected travel
                    let mut flat = vector.clone();
                    flat.flatten(count);
                    return self.vector(&flat, count);
                }
                self.body.push(DICTIONARY);
                self.selection(sel, count, rows)?;
                put_u32(&mut self.body, to_u32(rows)?);
                self.vector(child, rows)
            }
        }
    }

    fn selection(&mut self, sel: &SelectionVector, count: usize, rows: usize) -> Result<()> {
        self.body.reserve(count * 4);
        for row in 0..count {
            let index = sel.get(row);
            if index >= rows {
                return Err(Error::new(
                    ErrorKind::Internal,
                    format!("a dictionary selects row {index} of {rows}"),
                ));
            }
            put_u32(&mut self.body, index as u32);
        }
        Ok(())
    }

    fn flat(&mut self, ty: &LogicalType, flat: &Flat, vector: &Vector, count: usize) -> Result<()> {
        if flat.capacity < count {
            return Err(Error::new(
                ErrorKind::Internal,
                format!("a vector of {} rows encoded as {count}", flat.capacity),
            ));
        }
        let validity = &flat.validity;
        let invalid = !validity.all_valid() && validity.count_valid(count) < count;
        if invalid {
            self.body.push(1);
            let entries = validity.entries().expect("a mask with NULLs has entries");
            for &entry in &entries[..count.div_ceil(64)] {
                put_u64(&mut self.body, entry);
            }
        } else {
            self.body.push(0);
        }
        let valid = |row: usize| !invalid || validity.is_valid(row);
        match ty.physical_type() {
            PhysicalType::Varchar => {
                let start = self.body.len();
                self.body.resize(start + count * 4, 0);
                let mut bytes = Vec::new();
                let mut lengths = Vec::with_capacity(count);
                let mut push = |row: usize, string: Option<&[u8]>| {
                    let string = string.filter(|_| valid(row)).unwrap_or_default();
                    lengths.push(string.len());
                    bytes.extend_from_slice(string);
                };
                if matches!(vector.repr, Repr::Constant(_)) {
                    push(0, vector.str_at(0));
                } else {
                    vector.each_str(count, push);
                }
                for (slot, length) in self.body[start..].chunks_exact_mut(4).zip(lengths) {
                    slot.copy_from_slice(&to_u32(length)?.to_le_bytes());
                }
                put_u64(&mut self.body, bytes.len() as u64);
                self.body.extend_from_slice(&bytes);
                Ok(())
            }
            PhysicalType::List => {
                let Aux::List { child, size } = &flat.aux else {
                    unreachable!("a LIST vector has a child")
                };
                let entries = &flat.data.as_slice::<crate::types::ListEntry>()[..count];
                // only the child rows these rows use travel: those from the first entry's to the last one's end
                let used = entries
                    .iter()
                    .enumerate()
                    .filter(|&(row, entry)| valid(row) && entry.length > 0);
                let (first, end) = used.fold((u64::MAX, 0), |(first, end), (_, entry)| {
                    (first.min(entry.offset), end.max(entry.offset + entry.length))
                });
                let first = first.min(end);
                for (row, entry) in entries.iter().enumerate() {
                    let (offset, length) = if valid(row) && entry.length > 0 {
                        (entry.offset - first, entry.length)
                    } else {
                        (0, 0)
                    };
                    put_u64(&mut self.body, offset);
                    put_u64(&mut self.body, length);
                }
                let rows = (end - first) as usize;
                put_u64(&mut self.body, rows as u64);
                if rows == *size {
                    self.vector(child, rows)
                } else {
                    self.vector(&child.range(first as usize, rows), rows)
                }
            }
            PhysicalType::Struct => {
                let Aux::Struct(children) = &flat.aux else {
                    unreachable!("a STRUCT vector has children")
                };
                children.iter().try_for_each(|child| self.vector(child, count))
            }
            PhysicalType::Array => {
                let Aux::Array(child) = &flat.aux else {
                    unreachable!("an ARRAY vector has a child")
                };
                self.vector(child, count * array_size(ty))
            }
            physical => {
                let width = physical.size();
                self.body
                    .extend_from_slice(&flat.data.as_slice::<u8>()[..count * width]);
                Ok(())
            }
        }
    }
}

/// The chunks of `frame`, whose columns are of `types`.
pub fn decode_frame(frame: &[u8], types: &[LogicalType]) -> Result<Vec<DataChunk>> {
    let mut header = Reader::new(frame);
    if header.take(3)? != MAGIC {
        return Err(corrupt("not a frame"));
    }
    let version = header.u8()?;
    if version != FRAME_VERSION {
        return Err(corrupt(&format!("frame version {version}, this reads {FRAME_VERSION}")));
    }
    let flags = header.u8()?;
    let rows = header.u64()?;
    let chunks = header.u32()? as usize;
    let body_len = header.u32()? as usize;
    let stored;
    let body: &[u8] = if flags & FLAG_LZ4 != 0 {
        let stored_len = header.u32()? as usize;
        stored = lz4_flex::block::decompress(header.take(stored_len)?, body_len)
            .map_err(|e| corrupt(&format!("LZ4: {e}")))?;
        &stored
    } else {
        header.take(body_len)?
    };
    if body.len() != body_len {
        return Err(corrupt("body length"));
    }
    let mut reader = Reader::new(body);
    let mut decoder = Decoder {
        reader: &mut reader,
        dictionaries: Vec::new(),
    };
    let mut result = Vec::with_capacity(chunks.min(1024));
    let mut total = 0u64;
    for _ in 0..chunks {
        let count = decoder.reader.u32()? as usize;
        if decoder.reader.u32()? as usize != types.len() {
            return Err(corrupt("column count"));
        }
        let columns = types
            .iter()
            .map(|ty| decoder.vector(ty, count))
            .collect::<Result<Vec<_>>>()?;
        total += count as u64;
        result.push(DataChunk::from_columns(columns, count));
    }
    if total != rows || !decoder.reader.is_empty() {
        return Err(corrupt("trailing bytes or row count"));
    }
    Ok(result)
}

struct Decoder<'r, 'a> {
    reader: &'r mut Reader<'a>,
    /// the frame's dictionaries so far, with the cache their slices share
    dictionaries: Vec<(Vector, Arc<DictionaryHashes>)>,
}

impl Decoder<'_, '_> {
    fn vector(&mut self, ty: &LogicalType, count: usize) -> Result<Vector> {
        match self.reader.u8()? {
            FLAT => Ok(Vector {
                repr: Repr::Flat(self.flat(ty, count)?),
                ty: ty.clone(),
                shredded: false,
                auxiliary: None,
            }),
            CONSTANT => Ok(Vector {
                repr: Repr::Constant(self.flat(ty, 1)?),
                ty: ty.clone(),
                shredded: false,
                auxiliary: None,
            }),
            SEQUENCE => {
                let start = self.reader.u64()? as i64;
                let increment = self.reader.u64()? as i64;
                Vector::sequence(ty.clone(), start, increment).map_err(|_| corrupt("a sequence of a non-integer type"))
            }
            DICTIONARY => {
                let sel = self.selection(count)?;
                let rows = self.reader.u32()? as usize;
                let child = self.vector(ty, rows)?;
                dictionary(ty, sel, rows, child, None)
            }
            DICT_NEW => {
                let index = self.reader.u32()? as usize;
                if index != self.dictionaries.len() {
                    return Err(corrupt("dictionary index"));
                }
                let sel = self.selection(count)?;
                let rows = self.reader.u32()? as usize;
                let child = self.vector(ty, rows)?;
                let cache = DictionaryHashes::new(rows);
                self.dictionaries.push((child.clone(), cache.clone()));
                dictionary(ty, sel, rows, child, Some(cache))
            }
            DICT_REF => {
                let index = self.reader.u32()? as usize;
                let (child, cache) = self
                    .dictionaries
                    .get(index)
                    .cloned()
                    .ok_or_else(|| corrupt("unknown dictionary"))?;
                if child.ty != *ty {
                    return Err(corrupt("dictionary type"));
                }
                let sel = self.selection(count)?;
                dictionary(ty, sel, cache.rows(), child, Some(cache))
            }
            tag => Err(corrupt(&format!("vector tag {tag}"))),
        }
    }

    fn selection(&mut self, count: usize) -> Result<Vec<u32>> {
        let bytes = self.reader.take(count.checked_mul(4).ok_or_else(|| corrupt("rows"))?)?;
        Ok(bytes
            .chunks_exact(4)
            .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
            .collect())
    }

    fn flat(&mut self, ty: &LogicalType, count: usize) -> Result<Flat> {
        let mut validity = ValidityMask::new(count);
        match self.reader.u8()? {
            0 => {}
            1 => {
                let words = count.div_ceil(64);
                let bytes = self.reader.take(words * 8)?;
                let entries = validity.entries_mut();
                for (entry, b) in entries.iter_mut().zip(bytes.chunks_exact(8)) {
                    *entry = u64::from_le_bytes(b.try_into().expect("8 bytes"));
                }
            }
            _ => return Err(corrupt("validity")),
        }
        let physical = ty.physical_type();
        let mut flat = Flat::new(ty, 0);
        flat.capacity = count;
        match physical {
            PhysicalType::Varchar => {
                let lengths = self.selection(count)?;
                let total = self.reader.u64()? as usize;
                let bytes = self.reader.take(total)?;
                let mut ends = Vec::with_capacity(count);
                let mut end = 0usize;
                for &length in &lengths {
                    end = end
                        .checked_add(length as usize)
                        .ok_or_else(|| corrupt("string length"))?;
                    ends.push(end);
                }
                if end != total {
                    return Err(corrupt("string lengths"));
                }
                if ty.id() == LogicalTypeId::Varchar {
                    let text = std::str::from_utf8(bytes).map_err(|_| corrupt("a VARCHAR that is not UTF-8"))?;
                    if !ends.iter().all(|&end| text.is_char_boundary(end)) {
                        return Err(corrupt("a VARCHAR split inside a character"));
                    }
                }
                let mut strings = Vector::new(ty.clone(), count);
                strings.set_strs_owned(bytes.to_vec(), &ends);
                let Repr::Flat(mut built) = strings.repr else {
                    unreachable!("a new vector is flat")
                };
                built.validity = validity;
                return Ok(built);
            }
            PhysicalType::List => {
                let bytes = self
                    .reader
                    .take(count.checked_mul(16).ok_or_else(|| corrupt("rows"))?)?
                    .to_vec();
                let size = self.reader.u64()? as usize;
                let child_type = ty.child_type().ok_or_else(|| corrupt("a LIST without a child type"))?;
                let child = self.vector(child_type, size)?;
                let data = data_buffer(&bytes);
                for (row, entry) in data.as_slice::<crate::types::ListEntry>()[..count].iter().enumerate() {
                    let end = entry.offset.checked_add(entry.length);
                    if validity.is_valid(row) && end.is_none_or(|end| end > size as u64) {
                        return Err(corrupt("a list entry past its child"));
                    }
                }
                flat.data = Arc::new(data);
                flat.aux = Aux::List {
                    child: Box::new(child),
                    size,
                };
            }
            PhysicalType::Struct => {
                let children = ty
                    .struct_children()
                    .iter()
                    .map(|(_, child)| self.vector(child, count))
                    .collect::<Result<Vec<_>>>()?;
                flat.aux = Aux::Struct(children);
            }
            PhysicalType::Array => {
                let size = array_size(ty);
                let child_type = ty
                    .child_type()
                    .ok_or_else(|| corrupt("an ARRAY without a child type"))?;
                let rows = count.checked_mul(size).ok_or_else(|| corrupt("rows"))?;
                flat.aux = Aux::Array(Box::new(self.vector(child_type, rows)?));
            }
            physical => {
                let width = physical.size();
                let bytes = self
                    .reader
                    .take(count.checked_mul(width).ok_or_else(|| corrupt("rows"))?)?;
                if physical == PhysicalType::Bool && bytes.iter().any(|&b| b > 1) {
                    return Err(corrupt("a BOOLEAN that is neither 0 nor 1"));
                }
                flat.data = Arc::new(data_buffer(bytes));
            }
        }
        flat.validity = validity;
        Ok(flat)
    }
}

/// A buffer of `bytes`, aligned as every vector's.
fn data_buffer(bytes: &[u8]) -> DataBuffer {
    let mut data = DataBuffer::zeroed(bytes.len());
    data.as_mut_slice::<u8>().copy_from_slice(bytes);
    data
}

fn dictionary(
    ty: &LogicalType,
    sel: Vec<u32>,
    rows: usize,
    child: Vector,
    hashes: Option<Arc<DictionaryHashes>>,
) -> Result<Vector> {
    if sel.iter().any(|&index| index as usize >= rows) {
        return Err(corrupt("a dictionary index past its values"));
    }
    Ok(Vector {
        ty: ty.clone(),
        repr: Repr::Dictionary {
            sel: SelectionVector::from_vec(sel),
            child: Box::new(child),
            hashes,
        },
        shredded: false,
        auxiliary: None,
    })
}

fn array_size(ty: &LogicalType) -> usize {
    ty.array_size().expect("ARRAY has a size") as usize
}

fn corrupt(what: &str) -> Error {
    Error::new(ErrorKind::Serialization, format!("Corrupt exchange frame: {what}"))
}

fn to_u32(value: usize) -> Result<u32> {
    u32::try_from(value).map_err(|_| Error::new(ErrorKind::Internal, format!("{value} does not fit a frame")))
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn take(&mut self, count: usize) -> Result<&'a [u8]> {
        let end = self.at.checked_add(count).filter(|&end| end <= self.bytes.len());
        let end = end.ok_or_else(|| corrupt("cut short"))?;
        let taken = &self.bytes[self.at..end];
        self.at = end;
        Ok(taken)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().expect("4 bytes")))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().expect("8 bytes")))
    }

    fn is_empty(&self) -> bool {
        self.at == self.bytes.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Interval;
    use crate::value::{Value, ValueData};

    fn int_list(items: &[Option<i32>]) -> Value {
        let items = items
            .iter()
            .map(|v| v.map_or(Value::null(LogicalType::INTEGER), Value::integer))
            .collect();
        Value::list(LogicalType::INTEGER, items).unwrap()
    }

    /// A chunk of `rows` rows of many types, flat, with NULLs.
    fn mixed(rows: usize) -> DataChunk {
        let point = LogicalType::struct_type(vec![
            ("name".into(), LogicalType::VARCHAR),
            ("n".into(), LogicalType::BIGINT),
        ]);
        let types = vec![
            LogicalType::BOOLEAN,
            LogicalType::INTEGER,
            LogicalType::DOUBLE,
            LogicalType::decimal(30, 2),
            LogicalType::INTERVAL,
            LogicalType::VARCHAR,
            LogicalType::BLOB,
            LogicalType::list(LogicalType::INTEGER),
            point.clone(),
            LogicalType::array(LogicalType::INTEGER, 2),
            LogicalType::list(point.clone()),
        ];
        let mut chunk = DataChunk::with_capacity(&types, rows);
        for i in 0..rows {
            let null = i % 7 == 3;
            let nullable = |v: Value, ty: &LogicalType| if null { Value::null(ty.clone()) } else { v };
            let text = if i % 2 == 0 {
                format!("s{i}")
            } else {
                format!("a longer string, past the inlined length: {i}")
            };
            let s = Value::struct_value(vec![
                ("name".into(), Value::varchar(text.clone())),
                ("n".into(), Value::bigint(i as i64)),
            ]);
            let row = vec![
                nullable(Value::boolean(i % 3 == 0), &types[0]),
                nullable(Value::integer(i as i32 - 50), &types[1]),
                nullable(Value::double(i as f64 / 3.0), &types[2]),
                nullable(Value::decimal(i as i128 * 1_000_000_000_000, 30, 2).unwrap(), &types[3]),
                nullable(
                    Value::interval(Interval {
                        months: i as i32,
                        days: 2,
                        micros: -(i as i64),
                    }),
                    &types[4],
                ),
                nullable(Value::varchar(format!("é{text}")), &types[5]),
                nullable(Value::blob(vec![0xff, i as u8, 0]), &types[6]),
                nullable(int_list(&[Some(i as i32), None, Some(1)][..i % 4]), &types[7]),
                nullable(s.clone(), &types[8]),
                nullable(
                    Value::new(
                        types[9].clone(),
                        ValueData::List(vec![Value::integer(1), Value::integer(i as i32)]),
                    )
                    .unwrap(),
                    &types[9],
                ),
                nullable(Value::list(point.clone(), vec![s; i % 3]).unwrap(), &types[10]),
            ];
            chunk.append_row(&row).unwrap();
        }
        chunk
    }

    fn rows(chunk: &DataChunk) -> Vec<Vec<Value>> {
        (0..chunk.len())
            .map(|row| (0..chunk.column_count()).map(|c| chunk.get_value(c, row)).collect())
            .collect()
    }

    fn round_trip(chunks: &[DataChunk], compression: Compression) -> Vec<DataChunk> {
        let mut writer = FrameWriter::new(compression);
        for chunk in chunks {
            writer.append(chunk).unwrap();
        }
        let frame = writer.finish().unwrap();
        assert_eq!(frame.rows, chunks.iter().map(|c| c.len() as u64).sum::<u64>());
        assert!(writer.is_empty());
        decode_frame(&frame.bytes, &chunks[0].types()).unwrap()
    }

    fn check(chunks: &[DataChunk]) {
        for compression in [Compression::None, Compression::Lz4] {
            let decoded = round_trip(chunks, compression);
            assert_eq!(decoded.len(), chunks.len());
            for (before, after) in chunks.iter().zip(&decoded) {
                assert_eq!(rows(before), rows(after), "{compression:?}");
            }
        }
    }

    #[test]
    fn flat_vectors_of_every_kind_round_trip() {
        // Miri runs 128 rows, whole words of validity as 2048 are; the 100 before them end inside a word
        check(&[mixed(100), mixed(0), mixed(if cfg!(miri) { 128 } else { 2048 })]);
    }

    #[test]
    fn constants_sequences_and_dictionaries_travel_as_they_are() {
        let mut chunk = mixed(50);
        chunk.columns_mut()[1] = Vector::constant(&Value::integer(42));
        chunk.columns_mut()[5] = Vector::constant(&Value::null(LogicalType::VARCHAR));
        chunk.columns_mut()[7] = Vector::constant(&int_list(&[Some(1), None]));
        let mut sliced = chunk.clone();
        // a dictionary with fewer values than rows
        sliced.slice(&SelectionVector::from_vec((0..50).map(|i| i % 5).collect()), 50);
        let mut filtered = mixed(50);
        // more values than rows: the rows selected travel flat
        filtered.slice(&SelectionVector::from_vec(vec![49, 3, 10]), 3);
        check(&[chunk.clone(), sliced.clone(), filtered]);

        let mut sequence = DataChunk::from_columns(vec![Vector::sequence(LogicalType::BIGINT, 10, -3).unwrap()], 20);
        sequence.set_len(20);
        // rowids after a filter: a dictionary over a sequence, with more values than rows
        let mut filtered_sequence = sequence.clone();
        filtered_sequence.slice(&SelectionVector::from_vec(vec![19, 2, 7]), 3);
        check(&[sequence, filtered_sequence]);

        let mut writer = FrameWriter::new(Compression::None);
        writer.append(&sliced).unwrap();
        let plain = writer.finish().unwrap();
        writer.append(&chunk).unwrap();
        let flat = writer.finish().unwrap();
        assert!(
            plain.bytes.len() < flat.bytes.len() / 2,
            "a dictionary of 5 values is smaller than 50 rows"
        );
    }

    #[test]
    fn a_writer_changes_compression_between_frames() {
        let chunk = mixed(500);
        let mut writer = FrameWriter::new(Compression::None);
        let mut frames = Vec::new();
        for compression in [Compression::Lz4, Compression::None, Compression::Lz4] {
            writer.set_compression(compression);
            writer.append(&chunk).unwrap();
            let frame = writer.finish().unwrap();
            assert_eq!(frame.compression(), compression);
            frames.push(frame);
        }
        assert!(
            frames[0].bytes.len() < frames[1].bytes.len(),
            "LZ4 makes the frame smaller"
        );
        for frame in &frames {
            let decoded = decode_frame(&frame.bytes, &chunk.types()).unwrap();
            assert_eq!(rows(&decoded[0]), rows(&chunk));
        }
    }

    #[test]
    fn a_shared_dictionary_travels_once_per_frame() {
        let values = mixed(1000).into_columns().remove(5);
        let cache = DictionaryHashes::new(1000);
        let chunks: Vec<DataChunk> = (0..4)
            .map(|part| {
                let mut column = values.clone();
                column.slice(
                    &SelectionVector::from_vec((0..100).map(|i| (i * 7 + part) % 1000).collect()),
                    100,
                );
                column.set_dictionary_hashes(cache.clone());
                DataChunk::from_columns(vec![column], 100)
            })
            .collect();
        check(&chunks);
        let mut writer = FrameWriter::new(Compression::None);
        writer.append(&chunks[0]).unwrap();
        let one = writer.len();
        for chunk in &chunks[1..] {
            writer.append(chunk).unwrap();
        }
        assert!(
            writer.len() < one + 3 * 500,
            "the later chunks send only their selections"
        );
        let frame = writer.finish().unwrap();
        let decoded = decode_frame(&frame.bytes, &[LogicalType::VARCHAR]).unwrap();
        let caches: Vec<u64> = decoded
            .iter()
            .map(|c| c.column(0).dictionary_hashes().expect("still a dictionary").2.id())
            .collect();
        assert!(
            caches.windows(2).all(|w| w[0] == w[1]),
            "the decoded slices share their values"
        );
    }

    #[test]
    fn bad_bytes_give_errors() {
        let mut writer = FrameWriter::new(Compression::None);
        writer.append(&mixed(30)).unwrap();
        let frame = writer.finish().unwrap().bytes;
        let types = mixed(0).types();
        assert!(decode_frame(&frame[..frame.len() - 1], &types).is_err());
        assert!(decode_frame(&frame, &types[..3]).is_err());
        let mut later = frame.clone();
        later[3] = FRAME_VERSION + 1;
        assert!(decode_frame(&later, &types).is_err());
        // a BOOLEAN of 2
        let bools = DataChunk::from_columns(vec![Vector::constant(&Value::boolean(true))], 1);
        writer.append(&bools).unwrap();
        let mut frame = writer.finish().unwrap().bytes;
        *frame.last_mut().unwrap() = 2;
        assert!(decode_frame(&frame, &[LogicalType::BOOLEAN]).is_err());
        // a VARCHAR that is not UTF-8
        let text = DataChunk::from_columns(vec![Vector::constant(&Value::varchar("ab"))], 1);
        writer.append(&text).unwrap();
        let mut frame = writer.finish().unwrap().bytes;
        *frame.last_mut().unwrap() = 0xff;
        assert!(decode_frame(&frame, &[LogicalType::VARCHAR]).is_err());
        assert!(
            decode_frame(&frame, &[LogicalType::BLOB]).is_ok(),
            "a BLOB is any bytes"
        );
    }

    #[test]
    fn no_changed_byte_makes_decoding_panic() {
        // four values, one of them NULL, and the rows that select them: under Miri fewer of those
        let count = if cfg!(miri) { 5 } else { 20 };
        let mut chunk = mixed(20);
        chunk.slice(
            &SelectionVector::from_vec((0..count).map(|i| i % 4).collect()),
            count as usize,
        );
        for compression in [Compression::None, Compression::Lz4] {
            let mut writer = FrameWriter::new(compression);
            writer.append(&chunk).unwrap();
            let frame = writer.finish().unwrap().bytes;
            let types = chunk.types();
            for at in 0..frame.len() {
                let flips = [0x01u8, 0x80, 0xff];
                // Miri changes every byte too, but each in one of the ways, in turn
                let flips = if cfg!(miri) { &flips[at % 3..][..1] } else { &flips[..] };
                for flip in flips {
                    let mut bad = frame.clone();
                    bad[at] ^= flip;
                    // an error or other rows, but never a panic
                    let _ = decode_frame(&bad, &types);
                }
            }
        }
    }
}
