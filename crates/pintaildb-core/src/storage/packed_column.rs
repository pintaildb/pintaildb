//! A stored column as its blocks have it, for what decodes it itself (`execution/gpu_scan.rs`): the blocks, and per
//! vector where its values are packed ([`PackedColumn`]). Nothing is decoded but the dictionaries of strings.

use std::sync::Arc;

use pintaildb_common::types::{LogicalType, LogicalTypeId, PhysicalType};
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_common::{Result, STANDARD_VECTOR_SIZE};

use super::buffer_manager::BufferManager;
use super::compression::{
    COMPRESSION_BITPACKING, COMPRESSION_CONSTANT, COMPRESSION_DICT_FSST, COMPRESSION_UNCOMPRESSED, dict_fsst_codes,
    packed_vectors, uncompressed_values,
};
use super::table_data::{DataPointer, PersistentColumn, segment};
use crate::catalog::{PackedColumn, PackedVector};

/// The width of integers of `physical` in bytes, and whether they have a sign; `None` for other types, and for those
/// whose values do not fit 64 bits with a sign.
fn integer(physical: PhysicalType) -> Option<(usize, bool)> {
    Some(match physical {
        PhysicalType::Int8 => (1, true),
        PhysicalType::UInt8 => (1, false),
        PhysicalType::Int16 => (2, true),
        PhysicalType::UInt16 => (2, false),
        PhysicalType::Int32 => (4, true),
        PhysicalType::UInt32 => (4, false),
        PhysicalType::Int64 => (8, true),
        _ => return None,
    })
}

/// An integer of a segment's statistics.
fn bound(bytes: &[u8; 16], width: usize, signed: bool) -> i64 {
    let mut value = [0u8; 8];
    value[..width].copy_from_slice(&bytes[..width]);
    let shift = 64 - 8 * width as u32;
    let value = u64::from_le_bytes(value) << shift;
    if signed {
        (value as i64) >> shift
    } else {
        (value >> shift) as i64
    }
}

/// `column` as it is in its blocks, or `None` where a [`PackedVector`] cannot say where its values are: it has NULLs,
/// or a segment is of another compression, ends within a vector, or has a dictionary of more than `max_entries`.
pub(super) fn packed_column(
    buffer: &BufferManager,
    column: &PersistentColumn,
    ty: &LogicalType,
    max_entries: usize,
) -> Result<Option<PackedColumn>> {
    let physical = ty.physical_type();
    let strings = ty.id() == LogicalTypeId::Varchar;
    let integer = integer(physical);
    let nulls = |column: &PersistentColumn| column.pointers.iter().any(|p| p.statistics.has_null);
    if (!strings && integer.is_none()) || nulls(column) || column.validity.as_deref().is_none_or(nulls) {
        return Ok(None);
    }
    let last = column.pointers.len().saturating_sub(1);
    let in_vectors = |(at, p): (usize, &DataPointer)| at == last || p.tuple_count.is_multiple_of(STANDARD_VECTOR_SIZE);
    if !column.pointers.iter().enumerate().all(in_vectors) {
        return Ok(None);
    }
    let mut packed = PackedColumn::default();
    for pointer in &column.pointers {
        let vectors = pointer.tuple_count.div_ceil(STANDARD_VECTOR_SIZE);
        // a vector's rows are a multiple of 8, so that each starts on a byte
        let bytes_of = |bits: usize| STANDARD_VECTOR_SIZE / 8 * bits;
        match (pointer.compression, integer) {
            (COMPRESSION_CONSTANT, Some((width, signed))) => {
                let Some(value) = &pointer.statistics.min else {
                    return Ok(None);
                };
                let vector = PackedVector {
                    base: bound(value, width, signed),
                    ..PackedVector::default()
                };
                packed.vectors.extend(std::iter::repeat_n(vector, vectors));
            }
            (COMPRESSION_UNCOMPRESSED, Some((width, signed))) => {
                // packed values have no sign
                let negative = |min: &[u8; 16]| bound(min, width, signed) < 0;
                if width < 8 && signed && pointer.statistics.min.as_ref().is_none_or(negative) {
                    return Ok(None);
                }
                let data = segment(buffer, pointer)?;
                uncompressed_values(
                    data.get(pointer.offset..).unwrap_or_default(),
                    pointer.tuple_count,
                    width,
                )?;
                let block = packed.hold(data);
                packed.vectors.extend((0..vectors).map(|v| PackedVector {
                    block,
                    byte: pointer.offset + v * bytes_of(8 * width),
                    bits: 8 * width as u32,
                    ..PackedVector::default()
                }));
            }
            (COMPRESSION_BITPACKING, Some((width, signed))) => {
                let data = segment(buffer, pointer)?;
                let Some(found) = packed_vectors(&data[pointer.offset..], pointer.tuple_count, width, signed)? else {
                    return Ok(None);
                };
                let block = packed.hold(data);
                packed.vectors.extend(found.into_iter().map(|vector| PackedVector {
                    block,
                    byte: pointer.offset + vector.byte,
                    ..vector
                }));
            }
            (COMPRESSION_DICT_FSST, None) => {
                let data = segment(buffer, pointer)?;
                let Some((entries, codes, bits)) =
                    dict_fsst_codes(&data[pointer.offset..], pointer.tuple_count, max_entries)?
                else {
                    return Ok(None);
                };
                let count = entries.len();
                let mut dictionary = Vector::new(ty.clone(), count);
                let (text, ends) = entries.into_parts();
                dictionary.set_strs_owned(text, &ends);
                dictionary.set_null(0, true);
                let block = packed.hold(data);
                packed.vectors.extend((0..vectors).map(|v| PackedVector {
                    block,
                    byte: pointer.offset + codes.start + v * bytes_of(bits),
                    bits: bits as u32,
                    dictionary: packed.dictionaries.len(),
                    ..PackedVector::default()
                }));
                packed
                    .dictionaries
                    .push(DataChunk::from_columns(vec![dictionary], count));
            }
            _ => return Ok(None),
        }
    }
    Ok(Some(packed))
}

impl PackedColumn {
    /// Keeps `block`, and gives its place.
    fn hold(&mut self, block: Arc<Vec<u8>>) -> usize {
        self.blocks.push(block);
        self.blocks.len() - 1
    }
}
