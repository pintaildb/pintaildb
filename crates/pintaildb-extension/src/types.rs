//! PintailDB's types as the ABI carries them ([`PtType`]), both ways.

use crate::host::text;
use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_extension_abi::{PtStr, PtType, type_id};

/// A [`PtType`] and everything it points to, which lives as long as this does. Moving it keeps the pointers good:
/// they point into heap memory it owns.
pub struct OwnedType {
    ty: PtType,
    _children: Vec<PtType>,
    _child_owners: Vec<OwnedType>,
    _names: Vec<PtStr>,
    _strings: Vec<String>,
    _alias: Option<String>,
}

// SAFETY: the raw pointers point into memory this value owns and never changes after it is made.
unsafe impl Send for OwnedType {}
// SAFETY: as for `Send`: nothing is mutated through the pointers.
unsafe impl Sync for OwnedType {}

fn unsupported(ty: &LogicalType) -> Error {
    Error::new(
        ErrorKind::NotImplemented,
        format!("the type {ty} cannot cross the extension ABI"),
    )
}

/// The ABI's type id of a type id; `None` for what does not cross the ABI.
fn abi_id(id: LogicalTypeId) -> Option<u32> {
    use LogicalTypeId as L;
    use type_id as t;
    Some(match id {
        L::SqlNull => t::SQLNULL,
        L::Any => t::ANY,
        L::Boolean => t::BOOLEAN,
        L::TinyInt => t::TINYINT,
        L::SmallInt => t::SMALLINT,
        L::Integer => t::INTEGER,
        L::BigInt => t::BIGINT,
        L::Date => t::DATE,
        L::Time => t::TIME,
        L::TimestampSec => t::TIMESTAMP_S,
        L::TimestampMs => t::TIMESTAMP_MS,
        L::Timestamp => t::TIMESTAMP,
        L::TimestampNs => t::TIMESTAMP_NS,
        L::Decimal => t::DECIMAL,
        L::Float => t::FLOAT,
        L::Double => t::DOUBLE,
        L::Char => t::CHAR,
        L::Varchar => t::VARCHAR,
        L::Blob => t::BLOB,
        L::Interval => t::INTERVAL,
        L::UTinyInt => t::UTINYINT,
        L::USmallInt => t::USMALLINT,
        L::UInteger => t::UINTEGER,
        L::UBigInt => t::UBIGINT,
        L::TimestampTz => t::TIMESTAMP_TZ,
        L::TimestampTzNs => t::TIMESTAMP_TZ_NS,
        L::TimeTz => t::TIME_TZ,
        L::TimeNs => t::TIME_NS,
        L::Bit => t::BIT,
        L::Bignum => t::BIGNUM,
        L::UHugeInt => t::UHUGEINT,
        L::HugeInt => t::HUGEINT,
        L::Uuid => t::UUID,
        L::Geometry => t::GEOMETRY,
        L::Struct | L::Tuple => t::STRUCT,
        L::List => t::LIST,
        L::Map => t::MAP,
        L::Enum => t::ENUM,
        L::Union => t::UNION,
        L::Array => t::ARRAY,
        L::Variant => t::VARIANT,
        _ => return None,
    })
}

/// The type id of an ABI type id.
fn logical_id(id: u32) -> Option<LogicalTypeId> {
    use LogicalTypeId as L;
    use type_id as t;
    Some(match id {
        t::SQLNULL => L::SqlNull,
        t::ANY => L::Any,
        t::BOOLEAN => L::Boolean,
        t::TINYINT => L::TinyInt,
        t::SMALLINT => L::SmallInt,
        t::INTEGER => L::Integer,
        t::BIGINT => L::BigInt,
        t::DATE => L::Date,
        t::TIME => L::Time,
        t::TIMESTAMP_S => L::TimestampSec,
        t::TIMESTAMP_MS => L::TimestampMs,
        t::TIMESTAMP => L::Timestamp,
        t::TIMESTAMP_NS => L::TimestampNs,
        t::FLOAT => L::Float,
        t::DOUBLE => L::Double,
        t::CHAR => L::Char,
        t::VARCHAR => L::Varchar,
        t::BLOB => L::Blob,
        t::INTERVAL => L::Interval,
        t::UTINYINT => L::UTinyInt,
        t::USMALLINT => L::USmallInt,
        t::UINTEGER => L::UInteger,
        t::UBIGINT => L::UBigInt,
        t::TIMESTAMP_TZ => L::TimestampTz,
        t::TIMESTAMP_TZ_NS => L::TimestampTzNs,
        t::TIME_TZ => L::TimeTz,
        t::TIME_NS => L::TimeNs,
        t::BIT => L::Bit,
        t::BIGNUM => L::Bignum,
        t::UHUGEINT => L::UHugeInt,
        t::HUGEINT => L::HugeInt,
        t::UUID => L::Uuid,
        t::GEOMETRY => L::Geometry,
        t::VARIANT => L::Variant,
        _ => return None,
    })
}

impl OwnedType {
    /// `ty` as the ABI carries it; an error for a type that does not cross the ABI (a type that is still to be
    /// bound, an aggregate state, ...).
    pub fn new(ty: &LogicalType) -> Result<OwnedType> {
        let id = abi_id(ty.id()).ok_or_else(|| unsupported(ty))?;
        let mut owner = OwnedType {
            ty: PtType {
                id,
                width: 0,
                scale: 0,
                reserved: 0,
                array_size: 0,
                child_count: 0,
                children: std::ptr::null(),
                child_names: std::ptr::null(),
                alias: PtStr::EMPTY,
            },
            _children: Vec::new(),
            _child_owners: Vec::new(),
            _names: Vec::new(),
            _strings: Vec::new(),
            _alias: None,
        };
        let mut children: Vec<&LogicalType> = Vec::new();
        let mut names: Vec<String> = Vec::new();
        match ty.id() {
            LogicalTypeId::Decimal => {
                let (width, scale) = ty.decimal_properties().ok_or_else(|| unsupported(ty))?;
                owner.ty.width = width;
                owner.ty.scale = scale;
            }
            LogicalTypeId::List => children.push(ty.child_type().ok_or_else(|| unsupported(ty))?),
            LogicalTypeId::Array => {
                children.push(ty.child_type().ok_or_else(|| unsupported(ty))?);
                owner.ty.array_size = u64::from(ty.array_size().ok_or_else(|| unsupported(ty))?);
            }
            LogicalTypeId::Map => {
                let entry = ty.child_type().ok_or_else(|| unsupported(ty))?;
                for (_, child) in entry.struct_children() {
                    children.push(child);
                }
            }
            LogicalTypeId::Struct | LogicalTypeId::Tuple => {
                for (name, child) in ty.struct_children() {
                    names.push(name.clone());
                    children.push(child);
                }
            }
            // the tag is no member
            LogicalTypeId::Union => {
                for (name, child) in ty.struct_children().iter().skip(1) {
                    names.push(name.clone());
                    children.push(child);
                }
            }
            LogicalTypeId::Enum => names = ty.enum_values().to_vec(),
            _ => {}
        }
        owner._child_owners = children.into_iter().map(OwnedType::new).collect::<Result<_>>()?;
        owner._children = owner._child_owners.iter().map(|o| o.ty).collect();
        owner._strings = names;
        owner._names = owner._strings.iter().map(|s| PtStr::new(s)).collect();
        owner.ty.child_count = if ty.id() == LogicalTypeId::Enum {
            owner._names.len() as u64
        } else {
            owner._children.len() as u64
        };
        if !owner._children.is_empty() {
            owner.ty.children = owner._children.as_ptr();
        }
        if !owner._names.is_empty() {
            owner.ty.child_names = owner._names.as_ptr();
        }
        if let Some(alias) = ty.alias() {
            let alias = alias.to_string();
            owner.ty.alias = PtStr::new(&alias);
            owner._alias = Some(alias);
        }
        Ok(owner)
    }

    /// The type, whose pointers live as long as `self`.
    pub fn raw(&self) -> PtType {
        self.ty
    }

    /// A pointer to the type, good while `self` neither moves nor is dropped.
    pub fn as_ptr(&self) -> *const PtType {
        &self.ty
    }
}

/// Several types, as one array of [`PtType`].
pub struct OwnedTypes {
    raw: Vec<PtType>,
    _owners: Vec<OwnedType>,
}

// SAFETY: as for `OwnedType`.
unsafe impl Send for OwnedTypes {}
// SAFETY: as for `OwnedType`.
unsafe impl Sync for OwnedTypes {}

impl OwnedTypes {
    pub fn new<'a>(types: impl IntoIterator<Item = &'a LogicalType>) -> Result<OwnedTypes> {
        let owners: Vec<OwnedType> = types.into_iter().map(OwnedType::new).collect::<Result<_>>()?;
        Ok(OwnedTypes {
            raw: owners.iter().map(OwnedType::raw).collect(),
            _owners: owners,
        })
    }

    pub fn len(&self) -> usize {
        self.raw.len()
    }

    pub fn is_empty(&self) -> bool {
        self.raw.is_empty()
    }

    /// The array, or null if it is empty.
    pub fn as_ptr(&self) -> *const PtType {
        if self.raw.is_empty() {
            std::ptr::null()
        } else {
            self.raw.as_ptr()
        }
    }
}

/// Texts as one array of [`PtStr`].
pub struct OwnedStrs {
    raw: Vec<PtStr>,
    _strings: Vec<String>,
}

// SAFETY: the views point into the strings this value owns.
unsafe impl Send for OwnedStrs {}
// SAFETY: as for `Send`.
unsafe impl Sync for OwnedStrs {}

impl OwnedStrs {
    pub fn new<S: AsRef<str>>(texts: impl IntoIterator<Item = S>) -> OwnedStrs {
        let strings: Vec<String> = texts.into_iter().map(|s| s.as_ref().to_string()).collect();
        OwnedStrs {
            raw: strings.iter().map(|s| PtStr::new(s)).collect(),
            _strings: strings,
        }
    }

    /// The array, or null if it is empty.
    pub fn as_ptr(&self) -> *const PtStr {
        if self.raw.is_empty() {
            std::ptr::null()
        } else {
            self.raw.as_ptr()
        }
    }

    pub fn len(&self) -> usize {
        self.raw.len()
    }

    pub fn is_empty(&self) -> bool {
        self.raw.is_empty()
    }
}

/// The type a [`PtType`] describes.
///
/// # Safety
///
/// `ty` and all it points to are valid for the call, as the ABI says.
pub unsafe fn logical_type(ty: &PtType) -> Result<LogicalType> {
    let invalid = || {
        Error::new(
            ErrorKind::Internal,
            format!("the type id {} is not one of the ABI", ty.id),
        )
    };
    let count = ty.child_count as usize;
    let children = || -> Result<Vec<LogicalType>> {
        if count == 0 || ty.children.is_null() {
            return Ok(Vec::new());
        }
        // SAFETY: the caller's promise: `children` points to `child_count` types.
        let children = unsafe { std::slice::from_raw_parts(ty.children, count) };
        // SAFETY: as above, for each child.
        children.iter().map(|child| unsafe { logical_type(child) }).collect()
    };
    let names = || -> Vec<String> {
        if count == 0 || ty.child_names.is_null() {
            return vec![String::new(); count];
        }
        // SAFETY: the caller's promise: `child_names` points to `child_count` texts.
        let names = unsafe { std::slice::from_raw_parts(ty.child_names, count) };
        // SAFETY: as above.
        names.iter().map(|name| unsafe { text(*name) }).collect()
    };
    let one_child = || -> Result<LogicalType> {
        children()?
            .into_iter()
            .next()
            .ok_or_else(|| Error::new(ErrorKind::Internal, "a nested type without its child type"))
    };
    let result = match ty.id {
        type_id::DECIMAL => {
            if ty.width == 0 || ty.width > 38 || ty.scale > ty.width {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!("DECIMAL({},{}) is not a type", ty.width, ty.scale),
                ));
            }
            LogicalType::decimal(ty.width, ty.scale)
        }
        type_id::LIST => LogicalType::list(one_child()?),
        type_id::ARRAY => {
            let size = u32::try_from(ty.array_size).map_err(|_| invalid())?;
            LogicalType::array(one_child()?, size)
        }
        type_id::MAP => {
            let mut kv = children()?.into_iter();
            match (kv.next(), kv.next()) {
                (Some(key), Some(value)) => LogicalType::map(key, value),
                _ => return Err(Error::new(ErrorKind::Internal, "a MAP type without its key and value")),
            }
        }
        type_id::STRUCT => LogicalType::struct_type(names().into_iter().zip(children()?).collect()),
        type_id::UNION => LogicalType::union_type(names().into_iter().zip(children()?).collect()),
        type_id::ENUM => LogicalType::enum_type(names()),
        id => LogicalType::new(logical_id(id).ok_or_else(invalid)?),
    };
    // SAFETY: the caller's promise.
    let alias = unsafe { text(ty.alias) };
    Ok(if alias.is_empty() {
        result
    } else {
        result.with_alias(alias)
    })
}

/// The types of an array of `count` [`PtType`]s.
///
/// # Safety
///
/// `types` points to `count` valid types (or is null with `count` 0).
pub unsafe fn logical_types(types: *const PtType, count: u64) -> Result<Vec<LogicalType>> {
    if count == 0 || types.is_null() {
        return Ok(Vec::new());
    }
    // SAFETY: the caller's promise.
    let types = unsafe { std::slice::from_raw_parts(types, count as usize) };
    // SAFETY: as above.
    types.iter().map(|ty| unsafe { logical_type(ty) }).collect()
}

/// The texts of an array of `count` [`PtStr`]s.
///
/// # Safety
///
/// `texts` points to `count` valid texts (or is null with `count` 0).
pub unsafe fn texts(texts: *const PtStr, count: u64) -> Vec<String> {
    if count == 0 || texts.is_null() {
        return Vec::new();
    }
    // SAFETY: the caller's promise.
    let texts = unsafe { std::slice::from_raw_parts(texts, count as usize) };
    // SAFETY: as above.
    texts.iter().map(|t| unsafe { text(*t) }).collect()
}

/// `ty` as bytes, which [`type_from_bytes`] reads back: for an extension that keeps types in its files.
pub fn type_to_bytes(ty: &LogicalType) -> Result<Vec<u8>> {
    fn put_str(out: &mut Vec<u8>, text: &str) {
        out.extend_from_slice(&(text.len() as u32).to_le_bytes());
        out.extend_from_slice(text.as_bytes());
    }
    fn walk(ty: &LogicalType, out: &mut Vec<u8>) -> Result<()> {
        let owned = OwnedType::new(ty)?;
        let raw = owned.raw();
        out.extend_from_slice(&raw.id.to_le_bytes());
        out.push(raw.width);
        out.push(raw.scale);
        out.extend_from_slice(&raw.array_size.to_le_bytes());
        put_str(out, ty.alias().unwrap_or(""));
        let (names, children): (Vec<String>, Vec<LogicalType>) = match ty.id() {
            LogicalTypeId::List | LogicalTypeId::Array => (
                vec![String::new()],
                vec![ty.child_type().cloned().unwrap_or(LogicalType::SQLNULL)],
            ),
            LogicalTypeId::Map => ty
                .child_type()
                .map(|entry| entry.struct_children().iter().cloned().unzip())
                .unwrap_or_default(),
            LogicalTypeId::Struct | LogicalTypeId::Tuple => ty.struct_children().iter().cloned().unzip(),
            LogicalTypeId::Union => ty.struct_children().iter().skip(1).cloned().unzip(),
            LogicalTypeId::Enum => (ty.enum_values().to_vec(), Vec::new()),
            _ => (Vec::new(), Vec::new()),
        };
        out.extend_from_slice(&(names.len() as u32).to_le_bytes());
        for (i, name) in names.iter().enumerate() {
            put_str(out, name);
            if let Some(child) = children.get(i) {
                walk(child, out)?;
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(ty, &mut out)?;
    Ok(out)
}

/// The type [`type_to_bytes`] wrote at the start of `bytes`, and the bytes after it.
pub fn type_from_bytes(bytes: &[u8]) -> Result<(LogicalType, &[u8])> {
    fn corrupt() -> Error {
        Error::new(ErrorKind::InvalidInput, "the bytes of a type are cut short or corrupt")
    }
    fn take<'a>(bytes: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
        if bytes.len() < n {
            return Err(corrupt());
        }
        let (head, tail) = bytes.split_at(n);
        *bytes = tail;
        Ok(head)
    }
    fn u32_of(bytes: &mut &[u8]) -> Result<u32> {
        Ok(u32::from_le_bytes(take(bytes, 4)?.try_into().map_err(|_| corrupt())?))
    }
    fn str_of(bytes: &mut &[u8]) -> Result<String> {
        let len = u32_of(bytes)? as usize;
        String::from_utf8(take(bytes, len)?.to_vec()).map_err(|_| corrupt())
    }
    fn walk(bytes: &mut &[u8]) -> Result<LogicalType> {
        let id = u32_of(bytes)?;
        let head = take(bytes, 2)?;
        let (width, scale) = (head[0], head[1]);
        let array_size = u64::from_le_bytes(take(bytes, 8)?.try_into().map_err(|_| corrupt())?);
        let alias = str_of(bytes)?;
        let count = u32_of(bytes)? as usize;
        let has_children = !matches!(id, type_id::ENUM);
        let mut names = Vec::with_capacity(count);
        let mut children = Vec::with_capacity(count);
        for _ in 0..count {
            names.push(str_of(bytes)?);
            if has_children {
                children.push(walk(bytes)?);
            }
        }
        let first = || children.first().cloned().ok_or_else(corrupt);
        let ty = match id {
            type_id::DECIMAL if (1..=38).contains(&width) && scale <= width => LogicalType::decimal(width, scale),
            type_id::DECIMAL => return Err(corrupt()),
            type_id::LIST => LogicalType::list(first()?),
            type_id::ARRAY => LogicalType::array(first()?, u32::try_from(array_size).map_err(|_| corrupt())?),
            type_id::MAP => match children.as_slice() {
                [key, value] => LogicalType::map(key.clone(), value.clone()),
                _ => return Err(corrupt()),
            },
            type_id::STRUCT => LogicalType::struct_type(names.into_iter().zip(children).collect()),
            type_id::UNION => LogicalType::union_type(names.into_iter().zip(children).collect()),
            type_id::ENUM => LogicalType::enum_type(names),
            id => LogicalType::new(logical_id(id).ok_or_else(corrupt)?),
        };
        Ok(if alias.is_empty() { ty } else { ty.with_alias(alias) })
    }
    let mut rest = bytes;
    let ty = walk(&mut rest)?;
    Ok((ty, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let types = [
            LogicalType::INTEGER,
            LogicalType::decimal(18, 3),
            LogicalType::list(LogicalType::VARCHAR),
            LogicalType::array(LogicalType::DOUBLE, 3),
            LogicalType::map(LogicalType::VARCHAR, LogicalType::list(LogicalType::BIGINT)),
            LogicalType::struct_type(vec![
                ("a".into(), LogicalType::INTEGER),
                ("b".into(), LogicalType::list(LogicalType::DATE)),
            ]),
            LogicalType::union_type(vec![
                ("n".into(), LogicalType::INTEGER),
                ("s".into(), LogicalType::VARCHAR),
            ]),
            LogicalType::enum_type(vec!["x".into(), "y".into()]),
            LogicalType::VARCHAR.with_alias("my_text"),
            LogicalType::new(LogicalTypeId::TimestampTz),
        ];
        for ty in &types {
            let owned = OwnedType::new(ty).unwrap();
            let moved = owned;
            // SAFETY: `moved` owns what the type points to.
            let back = unsafe { logical_type(&moved.raw()) }.unwrap();
            assert_eq!(&back, ty, "{ty}");
            assert_eq!(back.alias(), ty.alias());
            let bytes = type_to_bytes(ty).unwrap();
            let (read, rest) = type_from_bytes(&bytes).unwrap();
            assert_eq!(&read, ty, "{ty}");
            assert!(rest.is_empty());
        }
    }
}
