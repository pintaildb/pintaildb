// Ported from the C++ baseline's avro extension @ 4d95356, src/avro_reader.cpp (the `ValueReader`s and `CreateReader`).

//! Decoding Avro values into typed vectors. The extension has avro-c decode a row into a generic value, then copies
//! each field into its vector; here each column's decoder reads its values straight from the bytes of the block into
//! typed buffers, which become a vector once the chunk is full. No [`pintaildb_common::value::Value`] is made per row.

use pintaildb_common::types::{ListEntry, LogicalType, LogicalTypeId, NativeType};
use pintaildb_common::vector::Vector;
use pintaildb_common::{Error, ErrorKind, Result};

use crate::types::Node;

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

fn truncated() -> Error {
    invalid("Avro block is truncated: a value runs past its end")
}

/// The bytes of a block, read from the front.
pub struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub fn position(&self) -> usize {
        self.pos
    }

    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|&end| end <= self.data.len())
            .ok_or_else(truncated)?;
        let bytes = &self.data[self.pos..end];
        self.pos = end;
        Ok(bytes)
    }

    fn byte(&mut self) -> Result<u8> {
        let b = *self.data.get(self.pos).ok_or_else(truncated)?;
        self.pos += 1;
        Ok(b)
    }

    /// A zig-zag varint of at most 10 bytes (`read_long`).
    pub fn long(&mut self) -> Result<i64> {
        let mut value: u64 = 0;
        let mut shift = 0;
        loop {
            let b = self.byte()?;
            value |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                break;
            }
            shift += 7;
            if shift >= 70 {
                return Err(invalid("Varint is too long"));
            }
        }
        Ok((value >> 1) as i64 ^ -((value & 1) as i64))
    }

    /// A zig-zag varint that fits an INT32 (`read_int`).
    pub fn int(&mut self) -> Result<i32> {
        let value = self.long()?;
        i32::try_from(value).map_err(|_| invalid("Varint is too long for an int"))
    }

    /// A length, then that many bytes.
    pub fn bytes(&mut self) -> Result<&'a [u8]> {
        let len = self.long()?;
        let len = usize::try_from(len).map_err(|_| invalid(format!("Invalid negative bytes length: {len}")))?;
        self.take(len)
    }

    fn float(&mut self) -> Result<f32> {
        Ok(f32::from_le_bytes(self.take(4)?.try_into().expect("4 bytes")))
    }

    fn double(&mut self) -> Result<f64> {
        Ok(f64::from_le_bytes(self.take(8)?.try_into().expect("8 bytes")))
    }

    fn boolean(&mut self) -> Result<bool> {
        Ok(self.byte()? != 0)
    }

    /// The index of the branch of a union with `branches` branches.
    fn branch(&mut self, branches: usize) -> Result<usize> {
        let index = self.long()?;
        usize::try_from(index)
            .ok()
            .filter(|&i| i < branches)
            .ok_or_else(|| invalid("Invalid union tag"))
    }

    /// The items of an array or the entries of a map: blocks of a count (negative: followed by their size in bytes)
    /// ended by an empty one. Gives how many there were.
    fn blocks(&mut self, mut item: impl FnMut(&mut Self) -> Result<()>) -> Result<u64> {
        let mut total = 0u64;
        loop {
            let count = self.long()?;
            if count == 0 {
                return Ok(total);
            }
            if count < 0 {
                self.long()?;
            }
            let count = count.unsigned_abs();
            for _ in 0..count {
                item(self)?;
            }
            total += count;
        }
    }
}

/// How a value nobody reads is skipped.
#[derive(Debug, Clone)]
pub enum Skip {
    Nothing,
    Bytes(usize),
    VarInt,
    LengthPrefixed,
    Record(Vec<Skip>),
    Array(Box<Skip>),
    Map(Box<Skip>),
    Union(Vec<Skip>),
}

impl Skip {
    pub fn of(node: &Node) -> Skip {
        match node {
            Node::Null => Skip::Nothing,
            Node::Boolean => Skip::Bytes(1),
            Node::Int | Node::Date | Node::TimeMillis | Node::Long(_) | Node::LongMillis(_) | Node::Enum(_) => {
                Skip::VarInt
            }
            Node::Float => Skip::Bytes(4),
            Node::Double => Skip::Bytes(8),
            Node::Bytes | Node::String | Node::Decimal { fixed: None, .. } => Skip::LengthPrefixed,
            Node::Fixed(size) | Node::Decimal { fixed: Some(size), .. } => Skip::Bytes(*size),
            Node::Uuid => Skip::Bytes(16),
            Node::Record(fields) => Skip::Record(fields.iter().map(|(_, node, _)| Skip::of(node)).collect()),
            Node::Array { items, .. } => Skip::Array(Box::new(Skip::of(items))),
            Node::Map { values, .. } => Skip::Map(Box::new(Skip::of(values))),
            Node::Union { branches, .. } => Skip::Union(branches.iter().map(Skip::of).collect()),
        }
    }

    pub fn skip(&self, cursor: &mut Cursor) -> Result<()> {
        match self {
            Skip::Nothing => Ok(()),
            Skip::Bytes(n) => cursor.take(*n).map(|_| ()),
            Skip::VarInt => cursor.long().map(|_| ()),
            Skip::LengthPrefixed => cursor.bytes().map(|_| ()),
            Skip::Record(fields) => fields.iter().try_for_each(|f| f.skip(cursor)),
            Skip::Array(items) => Self::skip_blocks(cursor, |c| items.skip(c)),
            Skip::Map(values) => Self::skip_blocks(cursor, |c| {
                c.bytes()?;
                values.skip(c)
            }),
            Skip::Union(branches) => {
                let index = cursor.branch(branches.len())?;
                branches[index].skip(cursor)
            }
        }
    }

    /// Blocks with their size are skipped whole.
    fn skip_blocks(cursor: &mut Cursor, mut item: impl FnMut(&mut Cursor) -> Result<()>) -> Result<()> {
        loop {
            let count = cursor.long()?;
            if count == 0 {
                return Ok(());
            }
            if count < 0 {
                let size = cursor.long()?;
                let size = usize::try_from(size).map_err(|_| invalid("Invalid negative block size"))?;
                cursor.take(size)?;
                continue;
            }
            for _ in 0..count {
                item(cursor)?;
            }
        }
    }
}

/// Decodes the values of one column (or nested field) into typed buffers (`ValueReader`).
pub trait ColumnDecoder: Send {
    /// Reads one value and appends it.
    fn decode(&mut self, cursor: &mut Cursor) -> Result<()>;
    /// Appends a NULL.
    fn push_null(&mut self);
    /// The values appended so far, as a vector of `ty`; the decoder is empty again after.
    fn finish(&mut self, ty: &LogicalType) -> Vector;
}

pub type DecoderBox = Box<dyn ColumnDecoder>;

fn apply_nulls(vector: &mut Vector, nulls: &mut Vec<usize>) {
    for row in nulls.drain(..) {
        vector.set_null(row, true);
    }
}

/// A column of NULLs (`NullReader`): `null`, a record without fields, a union of only NULL.
struct NullDecoder {
    len: usize,
    /// a union whose branch index is read first
    union_branches: Option<usize>,
}

impl ColumnDecoder for NullDecoder {
    fn decode(&mut self, cursor: &mut Cursor) -> Result<()> {
        if let Some(branches) = self.union_branches {
            cursor.branch(branches)?;
        }
        self.len += 1;
        Ok(())
    }
    fn push_null(&mut self) {
        self.len += 1;
    }
    fn finish(&mut self, ty: &LogicalType) -> Vector {
        let mut vector = Vector::new(ty.clone(), self.len);
        for row in 0..self.len {
            vector.set_null(row, true);
        }
        self.len = 0;
        vector
    }
}

/// A fixed-width value (`PrimitiveReader` and its subclasses).
struct PrimitiveDecoder<T: NativeType> {
    values: Vec<T>,
    nulls: Vec<usize>,
    read: fn(&mut Cursor) -> Result<T>,
}

impl<T: NativeType> PrimitiveDecoder<T> {
    fn boxed(read: fn(&mut Cursor) -> Result<T>) -> DecoderBox {
        Box::new(Self {
            values: Vec::new(),
            nulls: Vec::new(),
            read,
        })
    }
}

impl<T: NativeType> ColumnDecoder for PrimitiveDecoder<T> {
    fn decode(&mut self, cursor: &mut Cursor) -> Result<()> {
        let value = (self.read)(cursor)?;
        self.values.push(value);
        Ok(())
    }
    fn push_null(&mut self) {
        self.nulls.push(self.values.len());
        self.values.push(T::default());
    }
    fn finish(&mut self, ty: &LogicalType) -> Vector {
        let mut vector = Vector::new(ty.clone(), self.values.len());
        vector.data_mut::<T>()[..self.values.len()].copy_from_slice(&self.values);
        apply_nulls(&mut vector, &mut self.nulls);
        self.values.clear();
        vector
    }
}

const MICROS_PER_MSEC: i64 = 1000;

/// `MillisToMicros`.
fn millis_to_micros(millis: i64) -> Result<i64> {
    millis.checked_mul(MICROS_PER_MSEC).ok_or_else(|| {
        Error::new(
            ErrorKind::OutOfRange,
            format!("Overflow in multiplication of INT64 ({millis} * {MICROS_PER_MSEC})!"),
        )
    })
}

/// A big-endian two's complement integer, of its last 16 bytes (`ReadDecimal`).
fn big_endian_i128(raw: &[u8]) -> i128 {
    let negative = raw.first().is_some_and(|b| b & 0x80 != 0);
    let mut result: i128 = if negative { -1 } else { 0 };
    for &b in raw {
        result = (result << 8) | i128::from(b);
    }
    result
}

/// The physical types of a DECIMAL.
trait DecimalNative: NativeType {
    fn from_i128(value: i128) -> Self;
}

macro_rules! decimal_native {
    ($($t:ty),*) => {$(
        impl DecimalNative for $t {
            fn from_i128(value: i128) -> Self {
                value as $t
            }
        }
    )*};
}
decimal_native!(i16, i32, i64, i128);

/// `DecimalReader`: bytes or a fixed, as a big-endian integer.
struct DecimalDecoder<T: DecimalNative> {
    values: Vec<T>,
    nulls: Vec<usize>,
    fixed: Option<usize>,
}

impl<T: DecimalNative> ColumnDecoder for DecimalDecoder<T> {
    fn decode(&mut self, cursor: &mut Cursor) -> Result<()> {
        let raw = match self.fixed {
            Some(size) => cursor.take(size)?,
            None => cursor.bytes()?,
        };
        self.values.push(T::from_i128(big_endian_i128(raw)));
        Ok(())
    }
    fn push_null(&mut self) {
        self.nulls.push(self.values.len());
        self.values.push(T::default());
    }
    fn finish(&mut self, ty: &LogicalType) -> Vector {
        let mut vector = Vector::new(ty.clone(), self.values.len());
        vector.data_mut::<T>()[..self.values.len()].copy_from_slice(&self.values);
        apply_nulls(&mut vector, &mut self.nulls);
        self.values.clear();
        vector
    }
}

/// `EnumReader`: the index of the symbol.
struct EnumDecoder<T: NativeType + TryFrom<i32>> {
    values: Vec<T>,
    nulls: Vec<usize>,
    size: usize,
}

impl<T: NativeType + TryFrom<i32>> ColumnDecoder for EnumDecoder<T> {
    fn decode(&mut self, cursor: &mut Cursor) -> Result<()> {
        let index = cursor.int()?;
        if index < 0 || index as usize >= self.size {
            return Err(invalid("Enum value out of range"));
        }
        self.values
            .push(T::try_from(index).map_err(|_| invalid("Enum value out of range"))?);
        Ok(())
    }
    fn push_null(&mut self) {
        self.nulls.push(self.values.len());
        self.values.push(T::default());
    }
    fn finish(&mut self, ty: &LogicalType) -> Vector {
        let mut vector = Vector::new(ty.clone(), self.values.len());
        vector.data_mut::<T>()[..self.values.len()].copy_from_slice(&self.values);
        apply_nulls(&mut vector, &mut self.nulls);
        self.values.clear();
        vector
    }
}

#[derive(Clone, Copy, PartialEq)]
enum StringKind {
    /// UTF-8, checked
    String,
    Bytes,
    Fixed(usize),
}

/// `VarcharReader` and `BlobReader`: the bytes of all values in one buffer, which the vector then owns.
struct StringDecoder {
    bytes: Vec<u8>,
    ends: Vec<usize>,
    nulls: Vec<usize>,
    kind: StringKind,
}

impl StringDecoder {
    fn new(kind: StringKind) -> Self {
        Self {
            bytes: Vec::new(),
            ends: Vec::new(),
            nulls: Vec::new(),
            kind,
        }
    }

    fn push(&mut self, value: &[u8]) {
        self.bytes.extend_from_slice(value);
        self.ends.push(self.bytes.len());
    }
}

/// `ValidateString`.
fn validate_utf8(bytes: &[u8]) -> Result<()> {
    std::str::from_utf8(bytes)
        .map(|_| ())
        .map_err(|_| invalid("Avro file contains invalid unicode string"))
}

impl ColumnDecoder for StringDecoder {
    fn decode(&mut self, cursor: &mut Cursor) -> Result<()> {
        let value = match self.kind {
            StringKind::Fixed(size) => cursor.take(size)?,
            StringKind::String => {
                let value = cursor.bytes()?;
                validate_utf8(value)?;
                value
            }
            StringKind::Bytes => cursor.bytes()?,
        };
        self.push(value);
        Ok(())
    }
    fn push_null(&mut self) {
        self.nulls.push(self.ends.len());
        self.ends.push(self.bytes.len());
    }
    fn finish(&mut self, ty: &LogicalType) -> Vector {
        let mut vector = Vector::new(ty.clone(), self.ends.len());
        vector.set_strs_owned(std::mem::take(&mut self.bytes), &self.ends);
        apply_nulls(&mut vector, &mut self.nulls);
        self.ends.clear();
        vector
    }
}

/// `StructReader`.
struct StructDecoder {
    children: Vec<DecoderBox>,
    nulls: Vec<usize>,
    len: usize,
}

impl ColumnDecoder for StructDecoder {
    fn decode(&mut self, cursor: &mut Cursor) -> Result<()> {
        for child in &mut self.children {
            child.decode(cursor)?;
        }
        self.len += 1;
        Ok(())
    }
    fn push_null(&mut self) {
        for child in &mut self.children {
            child.push_null();
        }
        self.nulls.push(self.len);
        self.len += 1;
    }
    fn finish(&mut self, ty: &LogicalType) -> Vector {
        let mut vector = Vector::new(ty.clone(), self.len);
        let types = ty.struct_children();
        for (i, child) in self.children.iter_mut().enumerate() {
            vector.struct_children_mut()[i] = child.finish(&types[i].1);
        }
        apply_nulls(&mut vector, &mut self.nulls);
        self.len = 0;
        vector
    }
}

/// `UnionReader`: the branches that are not NULL are the members of a UNION, after its tag.
struct UnionDecoder {
    /// for each branch, its member
    members_of: Vec<Option<usize>>,
    members: Vec<DecoderBox>,
    tags: Vec<u8>,
    nulls: Vec<usize>,
}

impl ColumnDecoder for UnionDecoder {
    fn decode(&mut self, cursor: &mut Cursor) -> Result<()> {
        let branch = cursor.branch(self.members_of.len())?;
        let Some(member) = self.members_of[branch] else {
            self.push_null();
            return Ok(());
        };
        self.tags.push(member as u8);
        for (i, decoder) in self.members.iter_mut().enumerate() {
            if i == member {
                decoder.decode(cursor)?;
            } else {
                decoder.push_null();
            }
        }
        Ok(())
    }
    fn push_null(&mut self) {
        self.nulls.push(self.tags.len());
        self.tags.push(0);
        for decoder in &mut self.members {
            decoder.push_null();
        }
    }
    fn finish(&mut self, ty: &LogicalType) -> Vector {
        let len = self.tags.len();
        let mut vector = Vector::new(ty.clone(), len);
        let types = ty.struct_children();
        let mut tags = Vector::new(LogicalType::UTINYINT, len);
        tags.data_mut::<u8>()[..len].copy_from_slice(&self.tags);
        vector.struct_children_mut()[0] = tags;
        for (i, decoder) in self.members.iter_mut().enumerate() {
            vector.struct_children_mut()[i + 1] = decoder.finish(&types[i + 1].1);
        }
        apply_nulls(&mut vector, &mut self.nulls);
        self.tags.clear();
        vector
    }
}

/// `CollapsedUnionReader`: a union of NULL and one other type, read into the vector of that type.
struct CollapsedUnionDecoder {
    branches: usize,
    branch: usize,
    child: DecoderBox,
}

impl ColumnDecoder for CollapsedUnionDecoder {
    fn decode(&mut self, cursor: &mut Cursor) -> Result<()> {
        if cursor.branch(self.branches)? == self.branch {
            self.child.decode(cursor)
        } else {
            self.child.push_null();
            Ok(())
        }
    }
    fn push_null(&mut self) {
        self.child.push_null();
    }
    fn finish(&mut self, ty: &LogicalType) -> Vector {
        self.child.finish(ty)
    }
}

/// `ListReader`: an array, also one of key/value records read as a MAP.
struct ListDecoder {
    child: DecoderBox,
    entries: Vec<ListEntry>,
    nulls: Vec<usize>,
    child_len: u64,
}

impl ColumnDecoder for ListDecoder {
    fn decode(&mut self, cursor: &mut Cursor) -> Result<()> {
        let child = &mut self.child;
        let length = cursor.blocks(|c| child.decode(c))?;
        self.entries.push(ListEntry {
            offset: self.child_len,
            length,
        });
        self.child_len += length;
        Ok(())
    }
    fn push_null(&mut self) {
        self.nulls.push(self.entries.len());
        self.entries.push(ListEntry {
            offset: self.child_len,
            length: 0,
        });
    }
    fn finish(&mut self, ty: &LogicalType) -> Vector {
        let len = self.entries.len();
        let mut vector = Vector::new(ty.clone(), len);
        vector.data_mut::<ListEntry>()[..len].copy_from_slice(&self.entries);
        let child_type = ty.child_type().expect("a LIST or MAP has a child").clone();
        *vector.list_child_mut() = self.child.finish(&child_type);
        vector.set_list_size(self.child_len as usize);
        apply_nulls(&mut vector, &mut self.nulls);
        self.entries.clear();
        self.child_len = 0;
        vector
    }
}

/// `MapReader`: an Avro map, whose keys are strings.
struct MapDecoder {
    keys: StringDecoder,
    values: DecoderBox,
    entries: Vec<ListEntry>,
    nulls: Vec<usize>,
    child_len: u64,
}

impl ColumnDecoder for MapDecoder {
    fn decode(&mut self, cursor: &mut Cursor) -> Result<()> {
        let (keys, values) = (&mut self.keys, &mut self.values);
        let length = cursor.blocks(|c| {
            keys.decode(c)?;
            values.decode(c)
        })?;
        self.entries.push(ListEntry {
            offset: self.child_len,
            length,
        });
        self.child_len += length;
        Ok(())
    }
    fn push_null(&mut self) {
        self.nulls.push(self.entries.len());
        self.entries.push(ListEntry {
            offset: self.child_len,
            length: 0,
        });
    }
    fn finish(&mut self, ty: &LogicalType) -> Vector {
        let len = self.entries.len();
        let child_len = self.child_len as usize;
        let mut vector = Vector::new(ty.clone(), len);
        vector.data_mut::<ListEntry>()[..len].copy_from_slice(&self.entries);
        let entry_type = ty.child_type().expect("a MAP has a child").clone();
        let kv = entry_type.struct_children();
        let mut entries = Vector::new(entry_type.clone(), child_len);
        entries.struct_children_mut()[0] = self.keys.finish(&kv[0].1);
        entries.struct_children_mut()[1] = self.values.finish(&kv[1].1);
        *vector.list_child_mut() = entries;
        vector.set_list_size(child_len);
        apply_nulls(&mut vector, &mut self.nulls);
        self.entries.clear();
        self.child_len = 0;
        vector
    }
}

fn read_int(c: &mut Cursor) -> Result<i32> {
    c.int()
}
fn read_long(c: &mut Cursor) -> Result<i64> {
    c.long()
}
fn read_long_millis(c: &mut Cursor) -> Result<i64> {
    millis_to_micros(c.long()?)
}
fn read_time_millis(c: &mut Cursor) -> Result<i64> {
    // no overflow: the value is an INT32
    Ok(i64::from(c.int()?) * MICROS_PER_MSEC)
}
fn read_bool(c: &mut Cursor) -> Result<bool> {
    c.boolean()
}
fn read_float(c: &mut Cursor) -> Result<f32> {
    c.float()
}
fn read_double(c: &mut Cursor) -> Result<f64> {
    c.double()
}
/// `UUIDReader`: 16 bytes, big-endian, stored with the top bit flipped.
fn read_uuid(c: &mut Cursor) -> Result<i128> {
    let bytes: [u8; 16] = c.take(16)?.try_into().expect("16 bytes");
    Ok((u128::from_be_bytes(bytes) ^ (1u128 << 127)) as i128)
}

fn decimal_box<T: DecimalNative>(fixed: Option<usize>) -> DecoderBox {
    Box::new(DecimalDecoder::<T> {
        values: Vec::new(),
        nulls: Vec::new(),
        fixed,
    })
}

fn enum_box<T: NativeType + TryFrom<i32>>(size: usize) -> DecoderBox {
    Box::new(EnumDecoder::<T> {
        values: Vec::new(),
        nulls: Vec::new(),
        size,
    })
}

/// `CreateReader`: the decoder of a node, read into a vector of `ty` (the type of its column).
pub fn create_decoder(node: &Node, ty: &LogicalType) -> Result<DecoderBox> {
    Ok(match node {
        Node::Null => Box::new(NullDecoder {
            len: 0,
            union_branches: None,
        }),
        Node::Boolean => PrimitiveDecoder::<bool>::boxed(read_bool),
        Node::Int | Node::Date => PrimitiveDecoder::<i32>::boxed(read_int),
        Node::TimeMillis => PrimitiveDecoder::<i64>::boxed(read_time_millis),
        Node::Long(_) => PrimitiveDecoder::<i64>::boxed(read_long),
        Node::LongMillis(_) => PrimitiveDecoder::<i64>::boxed(read_long_millis),
        Node::Float => PrimitiveDecoder::<f32>::boxed(read_float),
        Node::Double => PrimitiveDecoder::<f64>::boxed(read_double),
        Node::Uuid => PrimitiveDecoder::<i128>::boxed(read_uuid),
        Node::Bytes => Box::new(StringDecoder::new(StringKind::Bytes)),
        Node::String => Box::new(StringDecoder::new(StringKind::String)),
        Node::Fixed(size) => Box::new(StringDecoder::new(StringKind::Fixed(*size))),
        Node::Decimal { width, fixed, .. } => match *width {
            0..=4 => decimal_box::<i16>(*fixed),
            5..=9 => decimal_box::<i32>(*fixed),
            10..=18 => decimal_box::<i64>(*fixed),
            _ => decimal_box::<i128>(*fixed),
        },
        Node::Enum(symbols) => match symbols.len() {
            0..=255 => enum_box::<u8>(symbols.len()),
            256..=65535 => enum_box::<u16>(symbols.len()),
            _ => enum_box::<u32>(symbols.len()),
        },
        Node::Record(fields) => {
            let types = ty.struct_children();
            let children = fields
                .iter()
                .zip(types)
                .map(|((_, node, _), (_, ty))| create_decoder(node, ty))
                .collect::<Result<Vec<_>>>()?;
            Box::new(StructDecoder {
                children,
                nulls: Vec::new(),
                len: 0,
            })
        }
        Node::Array { items, .. } => {
            let child_type = ty.child_type().expect("a LIST or MAP has a child");
            Box::new(ListDecoder {
                child: create_decoder(items, child_type)?,
                entries: Vec::new(),
                nulls: Vec::new(),
                child_len: 0,
            })
        }
        Node::Map { values, .. } => {
            let entry_type = ty.child_type().expect("a MAP has a child");
            Box::new(MapDecoder {
                keys: StringDecoder::new(StringKind::String),
                values: create_decoder(values, &entry_type.struct_children()[1].1)?,
                entries: Vec::new(),
                nulls: Vec::new(),
                child_len: 0,
            })
        }
        Node::Union { branches, members } => {
            let non_null = members.iter().flatten().count();
            if non_null == 0 {
                return Ok(Box::new(NullDecoder {
                    len: 0,
                    union_branches: Some(branches.len()),
                }));
            }
            if non_null == 1 {
                let branch = members.iter().position(Option::is_some).expect("one member");
                return Ok(Box::new(CollapsedUnionDecoder {
                    branches: branches.len(),
                    branch,
                    child: create_decoder(&branches[branch], ty)?,
                }));
            }
            if ty.id() != LogicalTypeId::Union {
                return Err(Error::new(ErrorKind::Internal, format!("Avro union read as {ty}")));
            }
            let types = ty.struct_children();
            let mut decoders = Vec::with_capacity(non_null);
            for (branch, member) in branches.iter().zip(members) {
                if let Some(member) = member {
                    decoders.push(create_decoder(branch, &types[member + 1].1)?);
                }
            }
            Box::new(UnionDecoder {
                members_of: members.clone(),
                members: decoders,
                tags: Vec::new(),
                nulls: Vec::new(),
            })
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varints() {
        let mut c = Cursor::new(&[0x00, 0x01, 0x02, 0x7f, 0x80, 0x01]);
        assert_eq!(c.long().unwrap(), 0);
        assert_eq!(c.long().unwrap(), -1);
        assert_eq!(c.long().unwrap(), 1);
        assert_eq!(c.long().unwrap(), -64);
        assert_eq!(c.long().unwrap(), 64);
        assert!(c.long().is_err());
    }

    #[test]
    fn decimals_sign_extend() {
        assert_eq!(big_endian_i128(&[0xff]), -1);
        assert_eq!(big_endian_i128(&[0x00, 0x80]), 128);
        assert_eq!(big_endian_i128(&[0x80]), -128);
        assert_eq!(big_endian_i128(&[]), 0);
    }
}
