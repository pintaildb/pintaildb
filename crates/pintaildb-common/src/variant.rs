// Ported from cpp-baseline/src/function/cast/variant/to_variant.cpp and
// cpp-baseline/src/function/scalar/variant/variant_typeof.cpp @ rust-port-baseline
//
//! VARIANT values. The C++ baseline stores them in a nested columnar layout, with shredding. Here a value
//! is a self-contained byte string: this is never persisted yet, and the C++ baseline's layout belongs with
//! the storage work of Phase 9.

use crate::string_cast::escape_nested_string;
use crate::types::{LogicalType, LogicalTypeId};
use crate::value::{Value, ValueData};
use crate::{Error, ErrorKind, Result};

/// A VARIANT value, decoded.
#[derive(Debug, PartialEq)]
pub enum VariantNode {
    Null,
    Scalar(Value),
    /// sorted by key
    Object(Vec<(String, VariantNode)>),
    Array(Vec<VariantNode>),
}

/// Dropping a deeply nested value one level at a time, as the drop glue's recursion would overflow
/// the stack.
impl Drop for VariantNode {
    fn drop(&mut self) {
        let mut pending: Vec<VariantNode> = match self {
            Self::Object(children) if children.iter().any(|(_, c)| c.is_nested()) => {
                std::mem::take(children).into_iter().map(|(_, c)| c).collect()
            }
            Self::Array(items) if items.iter().any(VariantNode::is_nested) => std::mem::take(items),
            _ => return,
        };
        while let Some(mut node) = pending.pop() {
            match &mut node {
                Self::Object(children) => pending.extend(std::mem::take(children).into_iter().map(|(_, c)| c)),
                Self::Array(items) => pending.append(items),
                _ => {}
            }
        }
    }
}

/// What a source of [`VariantNode::build`] is: a value, or the sources of the children of an array or object.
pub enum Source<S> {
    Value(VariantNode),
    Array(Vec<S>),
    /// sorted by key
    Object(Vec<(String, S)>),
}

/// Copies one level at a time, as [`Drop`] does.
impl Clone for VariantNode {
    fn clone(&self) -> Self {
        Self::build(self, |node, _| {
            Ok(match node {
                Self::Null => Source::Value(Self::Null),
                Self::Scalar(value) => Source::Value(Self::Scalar(value.clone())),
                Self::Array(items) => Source::Array(items.iter().collect()),
                Self::Object(children) => Source::Object(children.iter().map(|(k, c)| (k.clone(), c)).collect()),
            })
        })
        .expect("copying a value can't fail")
    }
}

impl VariantNode {
    /// The value of `root`. `read` says what a source is, given how many arrays and objects it is in. The ones being
    /// read are on a stack of their own, not on the thread's, so that a value can nest as deeply as memory allows.
    pub fn build<S>(root: S, mut read: impl FnMut(S, usize) -> Result<Source<S>>) -> Result<Self> {
        enum Open<S> {
            Array(std::vec::IntoIter<S>, Vec<VariantNode>),
            Object(std::vec::IntoIter<(String, S)>, String, Vec<(String, VariantNode)>),
        }
        let mut open: Vec<Open<S>> = Vec::new();
        let mut source = root;
        loop {
            let mut done = match read(source, open.len())? {
                Source::Value(node) => Some(node),
                Source::Array(items) => {
                    let done = Vec::with_capacity(items.len());
                    open.push(Open::Array(items.into_iter(), done));
                    None
                }
                Source::Object(children) => {
                    let done = Vec::with_capacity(children.len());
                    open.push(Open::Object(children.into_iter(), String::new(), done));
                    None
                }
            };
            // hand a finished value to its parent, and close every parent that has no more children
            source = loop {
                let node = match open.last_mut() {
                    None => return Ok(done.expect("a value was read")),
                    Some(Open::Array(sources, items)) => {
                        items.extend(done.take());
                        match sources.next() {
                            Some(next) => break next,
                            None => Self::Array(std::mem::take(items)),
                        }
                    }
                    Some(Open::Object(sources, key, children)) => {
                        if let Some(node) = done.take() {
                            children.push((std::mem::take(key), node));
                        }
                        match sources.next() {
                            Some((name, next)) => {
                                *key = name;
                                break next;
                            }
                            None => Self::Object(std::mem::take(children)),
                        }
                    }
                };
                open.pop();
                done = Some(node);
            };
        }
    }

    fn is_nested(&self) -> bool {
        matches!(self, Self::Object(_) | Self::Array(_))
    }
}

const NULL_TAG: u8 = 0;
const OBJECT_TAG: u8 = 1;
const ARRAY_TAG: u8 = 2;
const SCALAR_TAG: u8 = 3;

/// The scalar types a VARIANT holds, by the code they are stored with. DECIMAL has its own code.
const SCALAR_TYPES: [LogicalTypeId; 30] = {
    use LogicalTypeId::*;
    [
        Boolean,
        TinyInt,
        SmallInt,
        Integer,
        BigInt,
        HugeInt,
        UTinyInt,
        USmallInt,
        UInteger,
        UBigInt,
        UHugeInt,
        Float,
        Double,
        Varchar,
        Blob,
        Uuid,
        Date,
        Time,
        TimeNs,
        TimeTz,
        TimestampSec,
        TimestampMs,
        Timestamp,
        TimestampNs,
        TimestampTz,
        TimestampTzNs,
        Interval,
        Bignum,
        Bit,
        // `VariantLogicalType::GEOMETRY`: the geometry's blob
        Geometry,
    ]
};
const DECIMAL_CODE: u8 = 255;
/// The code of what is no value: the message of the error that reading it is.
const DAMAGED_CODE: u8 = 254;

impl VariantNode {
    /// `ConvertToVariant`.
    pub fn from_value(value: &Value) -> Result<Self> {
        Self::from_value_with(value, &|_| None)
    }

    /// `from_value`, where `leaf` converts the values it knows (a JSON, which is parsed) itself.
    pub fn from_value_with(value: &Value, leaf: &dyn Fn(&Value) -> Option<Result<Self>>) -> Result<Self> {
        if value.is_null() {
            return Ok(Self::Null);
        }
        if let Some(node) = leaf(value) {
            return node;
        }
        let from_value = |v: &Value| Self::from_value_with(v, leaf);
        let ty = value.logical_type();
        Ok(match (ty.id(), value.data()) {
            (LogicalTypeId::Variant, ValueData::Bytes(bytes)) => Self::decode(bytes)?,
            (LogicalTypeId::Union, ValueData::Struct(fields)) => match fields[0].as_i128() {
                Some(tag) => from_value(&fields[tag as usize + 1])?,
                None => Self::Null,
            },
            (LogicalTypeId::Tuple, ValueData::Struct(fields)) => {
                Self::Array(fields.iter().map(from_value).collect::<Result<_>>()?)
            }
            (_, ValueData::Struct(fields)) => {
                let mut children = Vec::with_capacity(fields.len());
                for ((name, _), field) in ty.struct_children().iter().zip(fields) {
                    children.push((name.clone(), from_value(field)?));
                }
                children.sort_by(|a, b| a.0.cmp(&b.0));
                Self::Object(children)
            }
            (_, ValueData::List(items)) => Self::Array(items.iter().map(from_value).collect::<Result<_>>()?),
            (LogicalTypeId::Enum, _) => Self::Scalar(Value::varchar(value.try_to_string()?)),
            _ => Self::Scalar(value.clone()),
        })
    }

    /// `VariantLogicalType`'s name for what is at the top of this value.
    fn scalar_name(value: &Value) -> String {
        use LogicalTypeId::*;
        let ty = value.logical_type();
        match ty.id() {
            Boolean => if *value == Value::boolean(true) {
                "BOOL_TRUE"
            } else {
                "BOOL_FALSE"
            }
            .to_string(),
            Decimal => {
                let (width, scale) = ty.decimal_properties().expect("DECIMAL has properties");
                format!("DECIMAL({width}, {scale})")
            }
            Time => "TIME_MICROS".to_string(),
            TimeNs => "TIME_NANOS".to_string(),
            TimeTz => "TIME_MICROS_TZ".to_string(),
            TimestampSec => "TIMESTAMP_SEC".to_string(),
            TimestampMs => "TIMESTAMP_MILIS".to_string(),
            Timestamp => "TIMESTAMP_MICROS".to_string(),
            TimestampNs => "TIMESTAMP_NANOS".to_string(),
            TimestampTz => "TIMESTAMP_MICROS_TZ".to_string(),
            TimestampTzNs => "TIMESTAMP_NANOS_TZ".to_string(),
            Bit => "BITSTRING".to_string(),
            TinyInt | SmallInt | Integer | BigInt | HugeInt | UTinyInt | USmallInt | UInteger | UBigInt | UHugeInt => {
                ty.physical_type().to_string()
            }
            _ => ty.to_string(),
        }
    }

    /// The name of the type at the top, as errors show it (`EnumUtil::ToString`).
    pub fn type_name(&self) -> String {
        match self {
            Self::Null => "VARIANT_NULL".to_string(),
            Self::Scalar(value) => Self::scalar_name(value),
            Self::Object(_) => "OBJECT".to_string(),
            Self::Array(_) => "ARRAY".to_string(),
        }
    }

    /// `variant_typeof`.
    pub fn describe(&self) -> String {
        match self {
            Self::Object(children) => {
                let keys: Vec<&str> = children.iter().map(|(k, _)| k.as_str()).collect();
                format!("OBJECT({})", keys.join(", "))
            }
            Self::Array(items) => format!("ARRAY({})", items.len()),
            other => other.type_name(),
        }
    }

    /// `CAST(variant AS VARCHAR)`.
    pub fn render(&self) -> Result<String> {
        self.render_at(0)
    }

    /// `VariantVisitor::CheckDepth`: a value this deep is refused.
    fn render_at(&self, depth: usize) -> Result<String> {
        const MAX_RECURSION_DEPTH: usize = 128;
        if depth >= MAX_RECURSION_DEPTH {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("VARIANT exceeds maximum recursion depth of {MAX_RECURSION_DEPTH}"),
            ));
        }
        match self {
            Self::Null => Ok("NULL".to_string()),
            Self::Scalar(value) => value.try_to_string(),
            Self::Object(children) => {
                let mut entries = Vec::with_capacity(children.len());
                for (key, child) in children {
                    entries.push(format!(
                        "{}: {}",
                        escape_nested_string(key, true),
                        child.render_child_at(depth + 1)?
                    ));
                }
                Ok(format!("{{{}}}", entries.join(", ")))
            }
            Self::Array(items) => {
                let items = items
                    .iter()
                    .map(|item| item.render_child_at(depth + 1))
                    .collect::<Result<Vec<_>>>()?;
                Ok(format!("[{}]", items.join(", ")))
            }
        }
    }

    /// `render` inside of a nested value: strings are escaped where they need it.
    pub fn render_child(&self) -> Result<String> {
        self.render_child_at(0)
    }

    fn render_child_at(&self, depth: usize) -> Result<String> {
        match self {
            Self::Scalar(value) if depth < 128 => Ok(escape_nested_string(&value.try_to_string()?, false)),
            other => other.render_at(depth),
        }
    }

    /// A value that a damaged file has nothing readable for: everything that decodes it fails with `message`, while the
    /// rows around it can be read. It is never written.
    pub fn encode_damaged(message: &str) -> Vec<u8> {
        let mut out = vec![SCALAR_TAG, DAMAGED_CODE];
        out.extend_from_slice(&(message.len() as u32).to_le_bytes());
        out.extend_from_slice(message.as_bytes());
        out
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.write(&mut out);
        out
    }

    /// The values in order, nested ones from a stack of their own rather than by recursion.
    fn write(&self, out: &mut Vec<u8>) {
        enum Next<'a> {
            Node(&'a VariantNode),
            Key(&'a str),
        }
        let write_len = |out: &mut Vec<u8>, length: usize| out.extend_from_slice(&(length as u32).to_le_bytes());
        let mut pending = vec![Next::Node(self)];
        while let Some(next) = pending.pop() {
            match next {
                Next::Key(key) => {
                    write_len(out, key.len());
                    out.extend_from_slice(key.as_bytes());
                }
                Next::Node(Self::Object(children)) => {
                    out.push(OBJECT_TAG);
                    write_len(out, children.len());
                    for (key, child) in children.iter().rev() {
                        pending.push(Next::Node(child));
                        pending.push(Next::Key(key));
                    }
                }
                Next::Node(Self::Array(items)) => {
                    out.push(ARRAY_TAG);
                    write_len(out, items.len());
                    pending.extend(items.iter().rev().map(Next::Node));
                }
                Next::Node(other) => other.write_scalar(out),
            }
        }
    }

    fn write_scalar(&self, out: &mut Vec<u8>) {
        let write_len = |out: &mut Vec<u8>, length: usize| out.extend_from_slice(&(length as u32).to_le_bytes());
        match self {
            Self::Null => out.push(NULL_TAG),
            Self::Object(_) | Self::Array(_) => unreachable!("written by write"),
            Self::Scalar(value) => {
                out.push(SCALAR_TAG);
                let ty = value.logical_type();
                if let Some((width, scale)) = ty.decimal_properties().filter(|_| ty.id() == LogicalTypeId::Decimal) {
                    out.extend_from_slice(&[DECIMAL_CODE, width, scale]);
                    // the unscaled integer, whatever its width
                    out.extend_from_slice(&value.as_i128().expect("a DECIMAL value").to_le_bytes());
                    return;
                }
                let code = SCALAR_TYPES
                    .iter()
                    .position(|id| *id == ty.id())
                    .expect("a scalar type a VARIANT holds");
                out.push(code as u8);
                match value.data() {
                    ValueData::Bool(v) => out.push(u8::from(*v)),
                    ValueData::Int8(v) => out.extend_from_slice(&v.to_le_bytes()),
                    ValueData::Int16(v) => out.extend_from_slice(&v.to_le_bytes()),
                    ValueData::Int32(v) => out.extend_from_slice(&v.to_le_bytes()),
                    ValueData::Int64(v) => out.extend_from_slice(&v.to_le_bytes()),
                    ValueData::Int128(v) => out.extend_from_slice(&v.to_le_bytes()),
                    ValueData::UInt8(v) => out.extend_from_slice(&v.to_le_bytes()),
                    ValueData::UInt16(v) => out.extend_from_slice(&v.to_le_bytes()),
                    ValueData::UInt32(v) => out.extend_from_slice(&v.to_le_bytes()),
                    ValueData::UInt64(v) => out.extend_from_slice(&v.to_le_bytes()),
                    ValueData::UInt128(v) => out.extend_from_slice(&v.to_le_bytes()),
                    ValueData::Float(v) => out.extend_from_slice(&v.to_le_bytes()),
                    ValueData::Double(v) => out.extend_from_slice(&v.to_le_bytes()),
                    ValueData::Interval(v) => {
                        out.extend_from_slice(&v.months.to_le_bytes());
                        out.extend_from_slice(&v.days.to_le_bytes());
                        out.extend_from_slice(&v.micros.to_le_bytes());
                    }
                    ValueData::Bytes(bytes) => {
                        write_len(out, bytes.len());
                        out.extend_from_slice(bytes);
                    }
                    other => unreachable!("{other:?} is not a scalar"),
                }
            }
        }
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut reader = Reader { bytes, pos: 0 };
        reader.node()
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N]> {
        let slice = self.slice(N)?;
        Ok(slice.try_into().expect("N bytes"))
    }

    fn slice(&mut self, size: usize) -> Result<&[u8]> {
        let end = self.pos.checked_add(size).filter(|e| *e <= self.bytes.len());
        let Some(end) = end else {
            return Err(Error::new(ErrorKind::Internal, "truncated VARIANT value"));
        };
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn length(&mut self) -> Result<usize> {
        Ok(u32::from_le_bytes(self.take::<4>()?) as usize)
    }

    /// One value, its nested ones read with a stack of their own rather than by recursion.
    fn node(&mut self) -> Result<VariantNode> {
        // an object or array being read: what it has so far and how many more children it has
        enum Open {
            Object(Vec<(String, VariantNode)>, usize, String),
            Array(Vec<VariantNode>, usize),
        }
        let mut open: Vec<Open> = Vec::new();
        loop {
            // the key of the next child of an object comes before it
            if let Some(Open::Object(children, remaining, key)) = open.last_mut()
                && *remaining > children.len()
            {
                let length = self.length()?;
                *key = String::from_utf8_lossy(self.slice(length)?).into_owned();
            }
            let [tag] = self.take::<1>()?;
            let mut done = match tag {
                NULL_TAG => VariantNode::Null,
                OBJECT_TAG => match self.length()? {
                    0 => VariantNode::Object(Vec::new()),
                    size => {
                        open.push(Open::Object(Vec::with_capacity(size.min(1024)), size, String::new()));
                        continue;
                    }
                },
                ARRAY_TAG => match self.length()? {
                    0 => VariantNode::Array(Vec::new()),
                    size => {
                        open.push(Open::Array(Vec::with_capacity(size.min(1024)), size));
                        continue;
                    }
                },
                _ => VariantNode::Scalar(self.scalar()?),
            };
            // hand the finished value to its parent, closing every parent it completes
            loop {
                match open.last_mut() {
                    None => return Ok(done),
                    Some(Open::Object(children, size, key)) => {
                        children.push((std::mem::take(key), done));
                        if children.len() < *size {
                            break;
                        }
                    }
                    Some(Open::Array(items, size)) => {
                        items.push(done);
                        if items.len() < *size {
                            break;
                        }
                    }
                }
                done = match open.pop().expect("checked above") {
                    Open::Object(children, ..) => VariantNode::Object(children),
                    Open::Array(items, _) => VariantNode::Array(items),
                };
            }
        }
    }

    fn scalar(&mut self) -> Result<Value> {
        use LogicalTypeId::*;
        let [code] = self.take::<1>()?;
        if code == DECIMAL_CODE {
            let [width, scale] = self.take::<2>()?;
            return Value::decimal(i128::from_le_bytes(self.take::<16>()?), width, scale);
        }
        if code == DAMAGED_CODE {
            let length = self.length()?;
            let message = String::from_utf8_lossy(self.slice(length)?).into_owned();
            return Err(Error::new(ErrorKind::DataCorruption, message));
        }
        let id = SCALAR_TYPES[code as usize];
        let ty = LogicalType::new(id);
        let data = match ty.physical_type() {
            crate::types::PhysicalType::Bool => ValueData::Bool(self.take::<1>()?[0] != 0),
            crate::types::PhysicalType::Int8 => ValueData::Int8(i8::from_le_bytes(self.take()?)),
            crate::types::PhysicalType::Int16 => ValueData::Int16(i16::from_le_bytes(self.take()?)),
            crate::types::PhysicalType::Int32 => ValueData::Int32(i32::from_le_bytes(self.take()?)),
            crate::types::PhysicalType::Int64 => ValueData::Int64(i64::from_le_bytes(self.take()?)),
            crate::types::PhysicalType::Int128 => ValueData::Int128(i128::from_le_bytes(self.take()?)),
            crate::types::PhysicalType::UInt8 => ValueData::UInt8(u8::from_le_bytes(self.take()?)),
            crate::types::PhysicalType::UInt16 => ValueData::UInt16(u16::from_le_bytes(self.take()?)),
            crate::types::PhysicalType::UInt32 => ValueData::UInt32(u32::from_le_bytes(self.take()?)),
            crate::types::PhysicalType::UInt64 => ValueData::UInt64(u64::from_le_bytes(self.take()?)),
            crate::types::PhysicalType::UInt128 => ValueData::UInt128(u128::from_le_bytes(self.take()?)),
            crate::types::PhysicalType::Float => ValueData::Float(f32::from_le_bytes(self.take()?)),
            crate::types::PhysicalType::Double => ValueData::Double(f64::from_le_bytes(self.take()?)),
            crate::types::PhysicalType::Interval => {
                let months = i32::from_le_bytes(self.take()?);
                let days = i32::from_le_bytes(self.take()?);
                let micros = i64::from_le_bytes(self.take()?);
                ValueData::Interval(crate::types::Interval::new(months, days, micros))
            }
            _ => {
                let length = self.length()?;
                ValueData::Bytes(self.slice(length)?.to_vec())
            }
        };
        debug_assert!(!matches!(id, Decimal));
        Value::new(ty, data)
    }
}

/// `VariantLogicalType`: how the C++ baseline's physical layout tags a value.
pub mod shredding;

mod physical_type {
    pub const NULL: u8 = 0;
    pub const BOOL_TRUE: u8 = 1;
    pub const BOOL_FALSE: u8 = 2;
    pub const DECIMAL: u8 = 15;
    pub const OBJECT: u8 = 29;
    pub const ARRAY: u8 = 30;
}

/// The scalar types of `VariantLogicalType`, by their tag; `None` where the tag is no plain scalar.
fn scalar_type_of_tag(tag: u8) -> Option<LogicalTypeId> {
    use LogicalTypeId::*;
    Some(match tag {
        3 => TinyInt,
        4 => SmallInt,
        5 => Integer,
        6 => BigInt,
        7 => HugeInt,
        8 => UTinyInt,
        9 => USmallInt,
        10 => UInteger,
        11 => UBigInt,
        12 => UHugeInt,
        13 => Float,
        14 => Double,
        16 => Varchar,
        17 => Blob,
        18 => Uuid,
        19 => Date,
        20 => Time,
        21 => TimeNs,
        22 => TimestampSec,
        23 => TimestampMs,
        24 => Timestamp,
        25 => TimestampNs,
        26 => TimeTz,
        27 => TimestampTz,
        28 => Interval,
        31 => Bignum,
        32 => Bit,
        // `VariantLogicalType::GEOMETRY`: its blob
        33 => Geometry,
        34 => TimestampTzNs,
        _ => return None,
    })
}

fn tag_of_scalar_type(id: LogicalTypeId) -> Option<u8> {
    (0..=34u8).find(|tag| scalar_type_of_tag(*tag) == Some(id))
}

/// `VarintEncode`: 7 bits at a time, the low ones first.
fn varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn read_varint(bytes: &[u8], at: &mut usize) -> Result<u64> {
    let mut result = 0u64;
    let mut shift = 0;
    loop {
        let byte = *bytes.get(*at).ok_or_else(corrupt_variant)?;
        *at += 1;
        result |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(result);
        }
        shift += 7;
        if shift >= 64 {
            return Err(corrupt_variant());
        }
    }
}

fn corrupt_variant() -> Error {
    Error::new(
        ErrorKind::Serialization,
        "Corrupted VARIANT value: the data is out of range",
    )
}

/// The type the C++ baseline stores a VARIANT as (`VariantShredding::GetUnshreddedType`): per row its keys, the children
/// of its objects and arrays, its values, and their data.
pub fn unshredded_type() -> LogicalType {
    LogicalType::struct_type(vec![
        ("keys".to_string(), LogicalType::list(LogicalType::VARCHAR)),
        (
            "children".to_string(),
            LogicalType::list(LogicalType::struct_type(vec![
                ("keys_index".to_string(), LogicalType::UINTEGER),
                ("values_index".to_string(), LogicalType::UINTEGER),
            ])),
        ),
        (
            "values".to_string(),
            LogicalType::list(LogicalType::struct_type(vec![
                ("type_id".to_string(), LogicalType::UTINYINT),
                ("byte_offset".to_string(), LogicalType::UINTEGER),
            ])),
        ),
        ("data".to_string(), LogicalType::BLOB),
    ])
}

/// What one row of a VARIANT holds in the C++ baseline's layout.
#[derive(Debug, Default)]
struct Physical {
    keys: Vec<String>,
    children: Vec<(Option<u32>, u32)>,
    values: Vec<(u8, u32)>,
    data: Vec<u8>,
}

impl Physical {
    /// Writes `root` and what is in it, each array or object before its children.
    fn emit(&mut self, root: &VariantNode) -> Result<()> {
        // the values to write, and which child each is
        let mut pending: Vec<(&VariantNode, Option<usize>)> = vec![(root, None)];
        while let Some((node, child)) = pending.pop() {
            if let Some(child) = child {
                self.children[child].1 = self.values.len() as u32;
            }
            let offset = self.data.len() as u32;
            let start = self.children.len();
            let tag = match node {
                VariantNode::Null => physical_type::NULL,
                VariantNode::Array(items) => {
                    self.container(items.len());
                    self.children.resize(start + items.len(), (None, 0));
                    pending.extend(items.iter().enumerate().rev().map(|(i, item)| (item, Some(start + i))));
                    physical_type::ARRAY
                }
                VariantNode::Object(entries) => {
                    self.container(entries.len());
                    for (key, _) in entries {
                        let key = self.keys.binary_search(key).map_err(|_| corrupt_variant())? as u32;
                        self.children.push((Some(key), 0));
                    }
                    let entries = entries.iter().enumerate().rev();
                    pending.extend(entries.map(|(i, (_, child))| (child, Some(start + i))));
                    physical_type::OBJECT
                }
                VariantNode::Scalar(value) => self.scalar(value)?,
            };
            self.values.push((tag, offset));
        }
        Ok(())
    }

    /// `WriteContainerData`: how many children come next, and where they start.
    fn container(&mut self, count: usize) {
        varint(&mut self.data, count as u64);
        if count > 0 {
            varint(&mut self.data, self.children.len() as u64);
        }
    }

    fn scalar(&mut self, value: &Value) -> Result<u8> {
        let ty = value.logical_type();
        let out = &mut self.data;
        if ty.id() == LogicalTypeId::Boolean {
            return Ok(if *value == Value::boolean(true) {
                physical_type::BOOL_TRUE
            } else {
                physical_type::BOOL_FALSE
            });
        }
        if ty.id() == LogicalTypeId::Decimal {
            let (width, scale) = ty.decimal_properties().expect("DECIMAL has properties");
            varint(out, u64::from(width));
            varint(out, u64::from(scale));
            let unscaled = value.as_i128().unwrap_or(0);
            match width {
                0..=4 => out.extend_from_slice(&(unscaled as i16).to_le_bytes()),
                5..=9 => out.extend_from_slice(&(unscaled as i32).to_le_bytes()),
                10..=18 => out.extend_from_slice(&(unscaled as i64).to_le_bytes()),
                _ => out.extend_from_slice(&unscaled.to_le_bytes()),
            }
            return Ok(physical_type::DECIMAL);
        }
        let tag = tag_of_scalar_type(ty.id()).ok_or_else(|| {
            Error::new(
                ErrorKind::NotImplemented,
                format!("storing {ty} in a VARIANT is not yet ported to pintaildb"),
            )
        })?;
        match value.data() {
            ValueData::Int8(v) => out.extend_from_slice(&v.to_le_bytes()),
            ValueData::Int16(v) => out.extend_from_slice(&v.to_le_bytes()),
            ValueData::Int32(v) => out.extend_from_slice(&v.to_le_bytes()),
            ValueData::Int64(v) => out.extend_from_slice(&v.to_le_bytes()),
            ValueData::Int128(v) => out.extend_from_slice(&v.to_le_bytes()),
            ValueData::UInt8(v) => out.extend_from_slice(&v.to_le_bytes()),
            ValueData::UInt16(v) => out.extend_from_slice(&v.to_le_bytes()),
            ValueData::UInt32(v) => out.extend_from_slice(&v.to_le_bytes()),
            ValueData::UInt64(v) => out.extend_from_slice(&v.to_le_bytes()),
            ValueData::UInt128(v) => out.extend_from_slice(&v.to_le_bytes()),
            ValueData::Float(v) => out.extend_from_slice(&v.to_le_bytes()),
            ValueData::Double(v) => out.extend_from_slice(&v.to_le_bytes()),
            ValueData::Interval(v) => {
                out.extend_from_slice(&v.months.to_le_bytes());
                out.extend_from_slice(&v.days.to_le_bytes());
                out.extend_from_slice(&v.micros.to_le_bytes());
            }
            ValueData::Bytes(bytes) => {
                varint(out, bytes.len() as u64);
                out.extend_from_slice(bytes);
            }
            _ => return Err(corrupt_variant()),
        }
        Ok(tag)
    }

    /// The value at `root` of the values.
    fn node(&self, root: u32) -> Result<VariantNode> {
        // each value has one parent. In a damaged row one can be in itself, or in so many others that reading them all
        // would not end; how deeply a whole one can nest has no limit but the number of values
        let mut left = self.values.len().saturating_mul(16).saturating_add(1 << 20);
        VariantNode::build(root, |value, depth| {
            if depth > self.values.len() || left == 0 {
                return Err(corrupt_variant());
            }
            left -= 1;
            self.source(value)
        })
    }

    /// One value, or which ones are in it.
    fn source(&self, value: u32) -> Result<Source<u32>> {
        let &(tag, offset) = self.values.get(value as usize).ok_or_else(corrupt_variant)?;
        let mut at = offset as usize;
        let data = &self.data;
        let take = |at: &mut usize, size: usize| -> Result<&[u8]> {
            let slice = at
                .checked_add(size)
                .and_then(|end| data.get(*at..end))
                .ok_or_else(corrupt_variant)?;
            *at += size;
            Ok(slice)
        };
        Ok(Source::Value(match tag {
            physical_type::NULL => VariantNode::Null,
            physical_type::BOOL_TRUE => VariantNode::Scalar(Value::boolean(true)),
            physical_type::BOOL_FALSE => VariantNode::Scalar(Value::boolean(false)),
            physical_type::ARRAY | physical_type::OBJECT => {
                let count = read_varint(data, &mut at)? as usize;
                let start = if count > 0 {
                    read_varint(data, &mut at)? as usize
                } else {
                    0
                };
                let children = start
                    .checked_add(count)
                    .and_then(|end| self.children.get(start..end))
                    .ok_or_else(corrupt_variant)?;
                if tag == physical_type::ARRAY {
                    return Ok(Source::Array(children.iter().map(|(_, child)| *child).collect()));
                }
                let mut object = Vec::with_capacity(count);
                for &(key, child) in children {
                    let key = key
                        .and_then(|key| self.keys.get(key as usize))
                        .ok_or_else(corrupt_variant)?;
                    object.push((key.clone(), child));
                }
                object.sort_by(|a, b| a.0.cmp(&b.0));
                return Ok(Source::Object(object));
            }
            physical_type::DECIMAL => {
                let (width, scale) = (read_varint(data, &mut at)?, read_varint(data, &mut at)?);
                if !(1..=38).contains(&width) || scale > width {
                    return Err(Error::new(
                        ErrorKind::DataCorruption,
                        format!("Variant DECIMAL value has an invalid width ({width}) and scale ({scale})"),
                    ));
                }
                let (width, scale) = (width as u8, scale as u8);
                let unscaled = match width {
                    0..=4 => i128::from(i16::from_le_bytes(take(&mut at, 2)?.try_into().expect("2 bytes"))),
                    5..=9 => i128::from(i32::from_le_bytes(take(&mut at, 4)?.try_into().expect("4 bytes"))),
                    10..=18 => i128::from(i64::from_le_bytes(take(&mut at, 8)?.try_into().expect("8 bytes"))),
                    _ => i128::from_le_bytes(take(&mut at, 16)?.try_into().expect("16 bytes")),
                };
                VariantNode::Scalar(Value::decimal(unscaled, width, scale)?)
            }
            tag => {
                let id = scalar_type_of_tag(tag).ok_or_else(|| {
                    Error::new(
                        ErrorKind::NotImplemented,
                        format!("VARIANT values of type {tag} are not yet ported to pintaildb"),
                    )
                })?;
                let ty = LogicalType::new(id);
                use crate::types::PhysicalType as P;
                let data = match ty.physical_type() {
                    P::Int8 => ValueData::Int8(i8::from_le_bytes(take(&mut at, 1)?.try_into().expect("1"))),
                    P::Int16 => ValueData::Int16(i16::from_le_bytes(take(&mut at, 2)?.try_into().expect("2"))),
                    P::Int32 => ValueData::Int32(i32::from_le_bytes(take(&mut at, 4)?.try_into().expect("4"))),
                    P::Int64 => ValueData::Int64(i64::from_le_bytes(take(&mut at, 8)?.try_into().expect("8"))),
                    P::Int128 => ValueData::Int128(i128::from_le_bytes(take(&mut at, 16)?.try_into().expect("16"))),
                    P::UInt8 => ValueData::UInt8(take(&mut at, 1)?[0]),
                    P::UInt16 => ValueData::UInt16(u16::from_le_bytes(take(&mut at, 2)?.try_into().expect("2"))),
                    P::UInt32 => ValueData::UInt32(u32::from_le_bytes(take(&mut at, 4)?.try_into().expect("4"))),
                    P::UInt64 => ValueData::UInt64(u64::from_le_bytes(take(&mut at, 8)?.try_into().expect("8"))),
                    P::UInt128 => ValueData::UInt128(u128::from_le_bytes(take(&mut at, 16)?.try_into().expect("16"))),
                    P::Float => ValueData::Float(f32::from_le_bytes(take(&mut at, 4)?.try_into().expect("4"))),
                    P::Double => ValueData::Double(f64::from_le_bytes(take(&mut at, 8)?.try_into().expect("8"))),
                    P::Interval => {
                        let raw = take(&mut at, 16)?;
                        let months = i32::from_le_bytes(raw[0..4].try_into().expect("4"));
                        let days = i32::from_le_bytes(raw[4..8].try_into().expect("4"));
                        let micros = i64::from_le_bytes(raw[8..16].try_into().expect("8"));
                        ValueData::Interval(crate::types::Interval::new(months, days, micros))
                    }
                    _ => {
                        let length = read_varint(data, &mut at)? as usize;
                        ValueData::Bytes(take(&mut at, length)?.to_vec())
                    }
                };
                VariantNode::Scalar(Value::new(ty, data)?)
            }
        }))
    }
}

impl VariantNode {
    fn collect_keys(&self, keys: &mut std::collections::BTreeSet<String>) {
        let mut pending = vec![self];
        while let Some(node) = pending.pop() {
            match node {
                Self::Object(entries) => {
                    keys.extend(entries.iter().map(|(key, _)| key.clone()));
                    pending.extend(entries.iter().map(|(_, child)| child));
                }
                Self::Array(items) => pending.extend(items),
                _ => {}
            }
        }
    }

    /// The row of [`unshredded_type`] that the C++ baseline stores this value as. A NULL at the top is a NULL row.
    pub fn to_unshredded(&self) -> Result<Value> {
        if *self == Self::Null {
            return Ok(Value::null(unshredded_type()));
        }
        unshredded_row(&[self])
    }

    /// A row of [`unshredded_type`] back as a value; a NULL row is a NULL.
    pub fn from_unshredded(row: &Value) -> Result<Self> {
        match Physical::of_row(row)? {
            Some(physical) if !physical.values.is_empty() => physical.node(0),
            _ => Ok(Self::Null),
        }
    }
}

/// A row of [`unshredded_type`] holding `roots` one after another, as the unshredded part of a shredded
/// VARIANT does: the values of a root start where those of the one before end.
pub(crate) fn unshredded_row(roots: &[&VariantNode]) -> Result<Value> {
    let mut keys = std::collections::BTreeSet::new();
    for root in roots {
        root.collect_keys(&mut keys);
    }
    let mut physical = Physical {
        keys: keys.into_iter().collect(),
        ..Physical::default()
    };
    for root in roots {
        physical.emit(root)?;
    }
    row_of(&physical)
}

/// The row of [`unshredded_type`] with the parts of `physical`.
fn row_of(physical: &Physical) -> Result<Value> {
    let ty = unshredded_type();
    let fields = ty.struct_children();
    let child_of = |at: usize| fields[at].1.child_type().cloned().expect("a list");
    let keys = Value::list(
        LogicalType::VARCHAR,
        physical.keys.iter().map(|k| Value::varchar(k.as_str())).collect(),
    )?;
    let children_type = child_of(1);
    let children = physical
        .children
        .iter()
        .map(|(key, value)| {
            Value::new(
                children_type.clone(),
                ValueData::Struct(vec![
                    key.map_or_else(|| Value::null(LogicalType::UINTEGER), Value::uinteger),
                    Value::uinteger(*value),
                ]),
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let values_type = child_of(2);
    let values = physical
        .values
        .iter()
        .map(|(tag, offset)| {
            Value::new(
                values_type.clone(),
                ValueData::Struct(vec![Value::utinyint(*tag), Value::uinteger(*offset)]),
            )
        })
        .collect::<Result<Vec<_>>>()?;
    Value::new(
        ty,
        ValueData::Struct(vec![
            keys,
            Value::list(children_type, children)?,
            Value::list(values_type, values)?,
            Value::blob(physical.data.as_slice()),
        ]),
    )
}

impl Physical {
    /// The parts of a row of [`unshredded_type`]; `None` for a NULL row.
    fn of_row(row: &Value) -> Result<Option<Self>> {
        let ValueData::Struct(fields) = row.data() else {
            return Ok(None);
        };
        let list = |at: usize| -> Result<&[Value]> {
            match fields.get(at).map(Value::data) {
                Some(ValueData::List(items)) => Ok(items),
                _ => Err(corrupt_variant()),
            }
        };
        let u32_of = |value: &Value| -> Option<u32> { value.as_i128().map(|v| v as u32) };
        let pair = |value: &Value| -> Result<(Option<u32>, u32)> {
            let ValueData::Struct(parts) = value.data() else {
                return Err(corrupt_variant());
            };
            Ok((u32_of(&parts[0]), u32_of(&parts[1]).ok_or_else(corrupt_variant)?))
        };
        Ok(Some(Physical {
            keys: list(0)?.iter().map(Value::try_to_string).collect::<Result<_>>()?,
            children: list(1)?.iter().map(pair).collect::<Result<_>>()?,
            values: list(2)?
                .iter()
                .map(|value| pair(value).map(|(tag, offset)| (tag.unwrap_or(0) as u8, offset)))
                .collect::<Result<_>>()?,
            data: match fields.get(3).map(Value::data) {
                Some(ValueData::Bytes(bytes)) => bytes.clone(),
                _ => Vec::new(),
            },
        }))
    }
}

/// The rows of a VARIANT vector as the unshredded struct C++ stores, a NULL VARIANT as a NULL row.
pub fn to_unshredded_vector(vector: &crate::vector::Vector, count: usize) -> Result<crate::vector::Vector> {
    let mut result = crate::vector::Vector::new(unshredded_type(), count.max(1));
    for row in 0..count {
        let value = vector.get_value(row);
        let node = match value.data() {
            crate::value::ValueData::Bytes(bytes) if !value.is_null() => VariantNode::decode(bytes)?,
            _ => {
                result.set_null(row, true);
                continue;
            }
        };
        result.set_value(row, &node.to_unshredded()?)?;
    }
    Ok(result)
}

/// The VARIANT vector of `ty` that the unshredded struct rows of [`to_unshredded_vector`] stand for. A row that can't be
/// read fails what uses it, not the ones around it: the log it may be in has to be replayed for the database to open.
pub fn from_unshredded_vector(
    stored: &crate::vector::Vector,
    ty: &LogicalType,
    count: usize,
) -> Result<crate::vector::Vector> {
    let mut result = crate::vector::Vector::new(ty.clone(), count.max(1));
    for row in 0..count {
        if !stored.is_valid(row) {
            result.set_null(row, true);
            continue;
        }
        let bytes = match VariantNode::from_unshredded(&stored.get_value(row)) {
            Ok(node) => node.encode(),
            Err(error) => VariantNode::encode_damaged(&error.message),
        };
        result.set_value(row, &Value::new(ty.clone(), crate::value::ValueData::Bytes(bytes))?)?;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_round_trip() {
        let value = Value::struct_value(vec![
            (
                "b".into(),
                Value::list(
                    LogicalType::INTEGER,
                    vec![Value::integer(1), Value::null(LogicalType::INTEGER)],
                )
                .unwrap(),
            ),
            ("a".into(), Value::varchar("x, y")),
            ("c".into(), Value::decimal(1234, 9, 2).unwrap()),
        ]);
        let node = VariantNode::from_value(&value).unwrap();
        assert_eq!(VariantNode::decode(&node.encode()).unwrap(), node);
        assert_eq!(node.render().unwrap(), "{'a': 'x, y', 'b': [1, NULL], 'c': 12.34}");
        assert_eq!(node.describe(), "OBJECT(a, b, c)");
        // as the C++ baseline stores it, and back
        let stored = node.to_unshredded().unwrap();
        assert_eq!(VariantNode::from_unshredded(&stored).unwrap(), node);
        let nested = VariantNode::Array(vec![node.clone(), VariantNode::Null, VariantNode::Object(Vec::new())]);
        assert_eq!(
            VariantNode::from_unshredded(&nested.to_unshredded().unwrap()).unwrap(),
            nested
        );
    }

    /// `depth` arrays and objects in turns, with a number innermost.
    fn deep(depth: usize) -> VariantNode {
        let mut node = VariantNode::Scalar(Value::integer(7));
        for level in 0..depth {
            node = if level % 2 == 0 {
                VariantNode::Array(vec![node, VariantNode::Null])
            } else {
                VariantNode::Object(vec![("a".to_string(), VariantNode::Null), ("b".to_string(), node)])
            };
        }
        node
    }

    #[test]
    fn deep_values_round_trip() {
        for depth in [999, 1000, 1001, 3000, if cfg!(miri) { 4000 } else { 200_000 }] {
            let node = deep(depth);
            // comparing the nodes themselves would recurse
            let bytes = node.encode();
            assert!(node.clone().encode() == bytes);
            let stored = node.to_unshredded().unwrap();
            assert!(
                VariantNode::from_unshredded(&stored).unwrap().encode() == bytes,
                "{depth}"
            );
        }
    }

    #[test]
    fn damaged_values_are_errors() {
        let array = |children: Vec<u32>, data: Vec<u8>| Physical {
            children: children.into_iter().map(|child| (None, child)).collect(),
            values: vec![(physical_type::ARRAY, 0)],
            data,
            ..Physical::default()
        };
        // in itself once, and twice
        assert!(array(vec![0], vec![1, 0]).node(0).is_err());
        assert!(array(vec![0, 0], vec![2, 0]).node(0).is_err());
        // a value, children and data that are not there
        assert!(array(vec![9], vec![1, 0]).node(0).is_err());
        assert!(array(vec![0], vec![5, 0]).node(0).is_err());
        assert!(array(vec![0], vec![1, 5]).node(0).is_err());
        assert!(array(vec![0], vec![1]).node(0).is_err());
        let huge = [255, 255, 255, 255, 255, 255, 255, 255, 255, 1];
        assert!(array(vec![0], [huge, huge].concat()).node(0).is_err());
        let text = Physical {
            values: vec![(16, 0)],
            data: huge.to_vec(),
            ..Physical::default()
        };
        assert!(text.node(0).is_err());
        // one in the log leaves the rows around it readable
        let whole = deep(3);
        let ty = LogicalType::new(LogicalTypeId::Variant);
        let mut stored = crate::vector::Vector::new(unshredded_type(), 3);
        stored.set_value(0, &whole.to_unshredded().unwrap()).unwrap();
        stored
            .set_value(1, &row_of(&array(vec![0], vec![1, 0])).unwrap())
            .unwrap();
        stored.set_value(2, &whole.to_unshredded().unwrap()).unwrap();
        let read = from_unshredded_vector(&stored, &ty, 3).unwrap();
        let nodes = [0, 1, 2].map(|row| match read.get_value(row).data() {
            ValueData::Bytes(bytes) => VariantNode::decode(bytes),
            _ => panic!("a NULL"),
        });
        assert_eq!(nodes[0].as_ref().unwrap(), &whole);
        assert_eq!(nodes[1].as_ref().unwrap_err().kind, ErrorKind::DataCorruption);
        assert_eq!(nodes[2].as_ref().unwrap(), &whole);
        // 60 arrays that each hold the next one twice: 2^60 values to read
        let mut shared = Physical::default();
        for level in 0..60u32 {
            shared.values.push((physical_type::ARRAY, shared.data.len() as u32));
            shared.container(2);
            shared.children.extend([(None, level + 1); 2]);
        }
        shared.values.push((physical_type::NULL, 0));
        if !cfg!(miri) {
            assert!(shared.node(0).is_err());
        }
    }
}
