//! The serde form of the types a plan fragment carries (`docs/DISTRIBUTED.md` §3), for the native fragment format of
//! the planner: a type and a value as their storage encoding ([`crate::serializer`]), which keeps all of them, and a
//! chunk as its types and a frame of the exchanges' codec ([`crate::vector::codec`]).

use crate::serializer::{BinaryDeserializer, BinarySerializer, SerializationOptions};
use crate::types::LogicalType;
use crate::value::Value;
use crate::vector::DataChunk;
use crate::vector::codec::{Compression, FrameWriter, decode_frame};
use serde::de::Error as _;
use serde::ser::Error as _;

/// The storage encoding of `value`.
fn stored<T: crate::serializer::Serialize>(value: &T) -> Vec<u8> {
    let mut s = BinarySerializer::new(SerializationOptions::default());
    value.write_value(&mut s);
    s.into_bytes()
}

/// What [`stored`] wrote.
fn from_stored<T: crate::serializer::Deserialize>(bytes: &[u8]) -> crate::Result<T> {
    T::read_value(&mut BinaryDeserializer::new(bytes))
}

/// A type as storage writes it, and what storage leaves for the catalog to bind again: the overload and result of an
/// AGGREGATE_STATE, and its constants as they are (storage writes none for constants that are all NULL); and the state of a partial aggregate (`LogicalType::aggregate_state`), which storage keeps nothing
/// of but its kind.
type TypeForm = (
    serde_bytes_buf::Bytes,
    Option<(u32, LogicalType, Vec<Option<Value>>)>,
    Option<(String, u32, Vec<LogicalType>, LogicalType)>,
);

/// The type `bytes` and the states give.
fn read_type((bytes, state, partial): TypeForm) -> crate::Result<LogicalType> {
    if let Some((function, overload, arguments, result)) = partial {
        return Ok(LogicalType::aggregate_state(&function, overload, arguments, result));
    }
    let ty: LogicalType = from_stored(&bytes.0)?;
    Ok(match state {
        Some((overload, result, constants)) => ty
            .with_state_resolution(overload, result)
            .with_state_constants(constants),
        None => ty,
    })
}

/// The overload and result of every state in `ty` and the types it holds, depth first: what type equality leaves out.
fn state_resolutions(ty: &LogicalType, into: &mut Vec<(u32, LogicalType)>) {
    if let Some((_, overload, _, result)) = ty.aggregate_state_info() {
        into.push((overload, result.clone()));
    }
    if let Some(child) = ty.child_type() {
        state_resolutions(child, into);
    }
    for (_, child) in ty.struct_children() {
        state_resolutions(child, into);
    }
}

/// Whether `read` holds all `written` does, the resolutions of its states included.
fn same_type(read: &LogicalType, written: &LogicalType) -> bool {
    let (mut left, mut right) = (Vec::new(), Vec::new());
    state_resolutions(read, &mut left);
    state_resolutions(written, &mut right);
    read == written && left == right
}

impl serde::Serialize for LogicalType {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let state = self
            .aggregate_state_info()
            .filter(|_| self.is_aggregate_state())
            .map(|(_, overload, _, result)| (overload, result.clone(), self.aggregate_state_constants().to_vec()));
        let partial = self
            .aggregate_state_info()
            .filter(|_| self.id() == crate::types::LogicalTypeId::LegacyAggregateState && !self.is_aggregate_state())
            .map(|(function, overload, arguments, result)| {
                (function.to_string(), overload, arguments.to_vec(), result.clone())
            });
        let form: TypeForm = (serde_bytes_buf::Bytes(stored(self)), state, partial);
        // a type that would not read back as it is, such as a state nested in another type, is not written
        if !read_type(form.clone()).is_ok_and(|read| same_type(&read, self)) {
            return Err(S::Error::custom(format!("the type {self} does not keep all it holds")));
        }
        form.serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for LogicalType {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        read_type(TypeForm::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

impl serde::Serialize for Value {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(&stored(self))
    }
}

impl<'de> serde::Deserialize<'de> for Value {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let bytes = <serde_bytes_buf::Bytes>::deserialize(deserializer)?;
        from_stored(&bytes.0).map_err(D::Error::custom)
    }
}

impl serde::Serialize for DataChunk {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut writer = FrameWriter::new(Compression::None);
        writer.append(self).map_err(S::Error::custom)?;
        let frame = writer.finish().map_err(S::Error::custom)?;
        serde::Serialize::serialize(&(self.types(), serde_bytes_buf::Bytes(frame.bytes)), serializer)
    }
}

impl<'de> serde::Deserialize<'de> for DataChunk {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (types, frame) = <(Vec<LogicalType>, serde_bytes_buf::Bytes)>::deserialize(deserializer)?;
        let mut chunks = decode_frame(&frame.0, &types).map_err(D::Error::custom)?;
        match chunks.len() {
            0 => Ok(DataChunk::new(&types)),
            1 => Ok(chunks.pop().expect("one")),
            n => Err(D::Error::custom(format!("a chunk's frame holds {n} chunks"))),
        }
    }
}

/// Bytes that serde writes as bytes, not as a sequence of numbers.
mod serde_bytes_buf {
    #[derive(Clone)]
    pub struct Bytes(pub Vec<u8>);

    impl serde::Serialize for Bytes {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.serialize_bytes(&self.0)
        }
    }

    impl<'de> serde::Deserialize<'de> for Bytes {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct Visitor;
            impl<'de> serde::de::Visitor<'de> for Visitor {
                type Value = Bytes;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("bytes")
                }
                fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Bytes, E> {
                    Ok(Bytes(v.to_vec()))
                }
                fn visit_byte_buf<E: serde::de::Error>(self, v: Vec<u8>) -> Result<Bytes, E> {
                    Ok(Bytes(v))
                }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Bytes, A::Error> {
                    let mut bytes = Vec::new();
                    while let Some(byte) = seq.next_element()? {
                        bytes.push(byte);
                    }
                    Ok(Bytes(bytes))
                }
            }
            deserializer.deserialize_byte_buf(Visitor)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip<T: serde::Serialize + serde::de::DeserializeOwned>(value: &T) -> T {
        let bytes = postcard::to_allocvec(value).unwrap();
        postcard::from_bytes(&bytes).unwrap()
    }

    #[test]
    fn types_values_and_chunks_round_trip() {
        let ty = LogicalType::decimal(18, 3);
        assert_eq!(round_trip(&ty), ty);
        // the state of a partial aggregate keeps its function, overload and types
        let state = LogicalType::aggregate_state("avg", 3, vec![LogicalType::BIGINT], LogicalType::DOUBLE);
        let back = round_trip(&state);
        assert_eq!(back.aggregate_state_info(), state.aggregate_state_info());
        let value = Value::varchar("pintail".to_string());
        assert_eq!(round_trip(&value), value);
        let list = Value::list(LogicalType::INTEGER, vec![Value::integer(1), Value::integer(2)]).unwrap();
        assert_eq!(round_trip(&list), list);
        let mut chunk = DataChunk::new(&[LogicalType::INTEGER, LogicalType::VARCHAR]);
        chunk
            .append_row(&[Value::integer(7), Value::varchar("x".to_string())])
            .unwrap();
        let back = round_trip(&chunk);
        assert_eq!(back.len(), 1);
        assert_eq!(back.get_value(1, 0), Value::varchar("x".to_string()));
    }
}
