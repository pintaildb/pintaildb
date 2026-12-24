//! A stored column as its blocks have it, for what decodes it itself (`execution/gpu_scan.rs`): the blocks, and per
//! vector where its values are packed ([`PackedColumn`]). Nothing is decoded but the dictionaries of strings.

use std::sync::Arc;

use pintaildb_common::types::{LogicalType, LogicalTypeId, PhysicalType};
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_common::{Result, STANDARD_VECTOR_SIZE};
use pintaildb_gpu::scan::{DOUBLE_ROWS, double_key};

use super::buffer_manager::BufferManager;
use super::compression::{
    ALP_VECTOR_SIZE, AlpDoubles, COMPRESSION_ALP, COMPRESSION_BITPACKING, COMPRESSION_CONSTANT, COMPRESSION_DICT_FSST,
    COMPRESSION_EMPTY, COMPRESSION_RLE, COMPRESSION_ROARING, COMPRESSION_UNCOMPRESSED, ValidityBits, ValidityRows,
    alp_doubles, dict_fsst_codes, packed_vectors, rle_runs, scan_roaring, uncompressed_values, validity_words,
};
use super::table_data::{DataPointer, PersistentColumn, scan_validity_column, segment};
use crate::catalog::{PackedColumn, PackedExceptions, PackedForm, PackedRuns, PackedVector};

/// The width of integers of `physical` in bytes, and whether they have a sign; `None` for other types, and for those
/// whose values do not fit 64 bits with a sign.
fn integer(physical: PhysicalType) -> Option<(usize, bool)> {
    Some(match physical {
        PhysicalType::Int8 => (1, true),
        PhysicalType::UInt8 | PhysicalType::Bool => (1, false),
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

/// Whether each segment but the last ends where a vector of `rows` rows does.
fn in_vectors(column: &PersistentColumn, rows: usize) -> bool {
    let last = column.pointers.len().saturating_sub(1);
    let whole = |(at, p): (usize, &DataPointer)| at == last || p.tuple_count.is_multiple_of(rows);
    column.pointers.iter().enumerate().all(whole)
}

/// Which rows of `column` are not NULL, as 1 and 0: where its blocks have it as bits, there, and else as bits made here.
pub(super) fn packed_validity(buffer: &BufferManager, column: &PersistentColumn) -> Result<Option<PackedColumn>> {
    let Some(validity) = column.validity.as_deref() else {
        return Ok(None);
    };
    let mut packed = PackedColumn::default();
    let bits = |block: usize, start: usize, vectors: usize| {
        (0..vectors).map(move |v| PackedVector {
            block,
            byte: start + v * STANDARD_VECTOR_SIZE / 8,
            bits: 1,
            ..PackedVector::default()
        })
    };
    if !in_vectors(validity, STANDARD_VECTOR_SIZE) {
        let rows = validity.pointers.iter().map(|p| p.tuple_count).sum();
        let mut made = ValidityBits::default();
        made.grow(rows, true)?;
        for (row, _) in scan_validity_column(buffer, validity, rows)?
            .iter()
            .enumerate()
            .filter(|(_, valid)| !**valid)
        {
            made.set(row, false);
        }
        packed.made = made.words;
        packed
            .vectors
            .extend(bits(PackedVector::MADE, 0, rows.div_ceil(STANDARD_VECTOR_SIZE)));
        return Ok(Some(packed));
    }
    let mut made = ValidityBits::default();
    for pointer in &validity.pointers {
        let vectors = pointer.tuple_count.div_ceil(STANDARD_VECTOR_SIZE);
        match pointer.compression {
            COMPRESSION_CONSTANT | COMPRESSION_EMPTY => {
                let valid = pointer.compression == COMPRESSION_EMPTY || !pointer.statistics.has_null;
                let vector = PackedVector {
                    base: valid.into(),
                    ..PackedVector::default()
                };
                packed.vectors.extend(std::iter::repeat_n(vector, vectors));
            }
            COMPRESSION_UNCOMPRESSED => {
                let data = segment(buffer, pointer)?;
                validity_words(data.get(pointer.offset..).unwrap_or_default(), pointer.tuple_count)?;
                let block = packed.hold(data);
                packed.vectors.extend(bits(block, pointer.offset, vectors));
            }
            COMPRESSION_ROARING => {
                let data = segment(buffer, pointer)?;
                let start = made.words.len() * 8;
                scan_roaring(
                    data.get(pointer.offset..).unwrap_or_default(),
                    pointer.tuple_count,
                    &mut made,
                )?;
                packed.vectors.extend(bits(PackedVector::MADE, start, vectors));
            }
            _ => return Ok(None),
        }
    }
    packed.made = made.words;
    Ok(Some(packed))
}

/// `column` as it is in its blocks, or `None` where a [`PackedVector`] cannot say where its values are: a segment is of
/// another compression, ends within a vector, or has a dictionary of more than `max_entries`.
pub(super) fn packed_column(
    buffer: &BufferManager,
    column: &PersistentColumn,
    ty: &LogicalType,
    max_entries: usize,
) -> Result<Option<PackedColumn>> {
    let physical = ty.physical_type();
    if physical == PhysicalType::Double {
        return packed_doubles(buffer, column);
    }
    let strings = ty.id() == LogicalTypeId::Varchar;
    let integer = integer(physical);
    let Some(validity) = column.validity.as_deref() else {
        return Ok(None);
    };
    if (!strings && integer.is_none()) || !in_vectors(column, STANDARD_VECTOR_SIZE) {
        return Ok(None);
    }
    // strings: the dictionaries have the NULLs (the validity is empty), or all are NULL
    let apart = |p: &DataPointer| p.compression != COMPRESSION_EMPTY && p.statistics.has_null;
    if strings && validity.pointers.iter().any(apart) {
        let all = |p: &DataPointer| p.compression == COMPRESSION_CONSTANT && p.statistics.has_null;
        if !validity.pointers.iter().all(all) {
            return Ok(None);
        }
        let rows: usize = validity.pointers.iter().map(|p| p.tuple_count).sum();
        let mut dictionary = Vector::new(ty.clone(), 1);
        dictionary.set_null(0, true);
        return Ok(Some(PackedColumn {
            vectors: vec![PackedVector::default(); rows.div_ceil(STANDARD_VECTOR_SIZE)],
            dictionaries: vec![DataChunk::from_columns(vec![dictionary], 1)],
            nulls: true,
            ..PackedColumn::default()
        }));
    }
    let nulls = |column: &PersistentColumn| column.pointers.iter().any(|p| p.statistics.has_null);
    let mut packed = PackedColumn {
        nulls: nulls(column) || nulls(validity),
        ..PackedColumn::default()
    };
    // packed values have no sign
    let no_sign = |pointer: &DataPointer, width: usize, signed: bool| {
        let positive = |min: &[u8; 16]| bound(min, width, signed) >= 0;
        width == 8 || !signed || pointer.statistics.min.as_ref().is_some_and(positive)
    };
    for pointer in &column.pointers {
        let vectors = pointer.tuple_count.div_ceil(STANDARD_VECTOR_SIZE);
        // a vector's rows are a multiple of 8, so that each starts on a byte
        let bytes_of = |bits: usize| STANDARD_VECTOR_SIZE / 8 * bits;
        match (pointer.compression, integer) {
            (COMPRESSION_CONSTANT, Some((width, signed))) => {
                let base = match &pointer.statistics.min {
                    Some(value) => bound(value, width, signed),
                    // no row has a value
                    None if !pointer.statistics.has_no_null => 0,
                    None => return Ok(None),
                };
                let vector = PackedVector {
                    base,
                    ..PackedVector::default()
                };
                packed.vectors.extend(std::iter::repeat_n(vector, vectors));
            }
            (COMPRESSION_UNCOMPRESSED, Some((width, signed))) => {
                if !no_sign(pointer, width, signed) {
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
            (COMPRESSION_RLE, Some((width, signed))) => {
                let data = segment(buffer, pointer)?;
                let stored = data.get(pointer.offset..).unwrap_or_default();
                let Some((values, words)) = rle_runs(stored, pointer.tuple_count, width)? else {
                    return Ok(None);
                };
                let runs = (values.len() / width) as u32;
                let starts = packed.made.len() * 8;
                packed.made.extend(words);
                let (block, byte, bits) = if no_sign(pointer, width, signed) {
                    (packed.hold(data), pointer.offset + values.start, 8 * width as u32)
                } else {
                    // few, as there is one a run
                    let byte = packed.made.len() * 8;
                    packed.made.extend(stored[values].chunks_exact(width).map(|value| {
                        let mut wide = [0u8; 16];
                        wide[..width].copy_from_slice(value);
                        bound(&wide, width, signed)
                    }));
                    (PackedVector::MADE, byte, 64)
                };
                packed.vectors.extend((0..vectors).map(|v| PackedVector {
                    block,
                    byte,
                    bits,
                    runs: Some(PackedRuns {
                        byte: starts + v * STANDARD_VECTOR_SIZE / 32 * 8,
                        values: runs,
                    }),
                    ..PackedVector::default()
                }));
            }
            // only a BOOLEAN's: its values as bits
            (COMPRESSION_ROARING, Some(_)) => {
                let data = segment(buffer, pointer)?;
                let mut values = ValidityBits::default();
                scan_roaring(
                    data.get(pointer.offset..).unwrap_or_default(),
                    pointer.tuple_count,
                    &mut values,
                )?;
                let start = packed.made.len() * 8;
                packed.made.extend(values.words);
                packed.vectors.extend((0..vectors).map(|v| PackedVector {
                    block: PackedVector::MADE,
                    byte: start + v * bytes_of(1),
                    bits: 1,
                    ..PackedVector::default()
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

// a vector of the storage's is one of the kernel's
const _: () = assert!(ALP_VECTOR_SIZE == DOUBLE_ROWS && STANDARD_VECTOR_SIZE == 2 * DOUBLE_ROWS);

/// [`packed_column`] of a `DOUBLE` column.
fn packed_doubles(buffer: &BufferManager, column: &PersistentColumn) -> Result<Option<PackedColumn>> {
    let Some(validity) = column.validity.as_deref() else {
        return Ok(None);
    };
    if !in_vectors(column, DOUBLE_ROWS) {
        return Ok(None);
    }
    let read = |bytes: &[u8]| f64::from_le_bytes(bytes.try_into().expect("8 bytes"));
    let negative_zero = |value: f64| value == 0.0 && value.is_sign_negative();
    let mut packed = PackedColumn {
        nulls: column
            .pointers
            .iter()
            .chain(&validity.pointers)
            .any(|p| p.statistics.has_null),
        ..PackedColumn::default()
    };
    for pointer in &column.pointers {
        let vectors = pointer.tuple_count.div_ceil(DOUBLE_ROWS);
        match pointer.compression {
            COMPRESSION_CONSTANT => {
                let value = match &pointer.statistics.min {
                    Some(value) => read(&value[..8]),
                    // no row has a value
                    None if !pointer.statistics.has_no_null => 0.0,
                    None => return Ok(None),
                };
                packed.negative_zero |= negative_zero(value);
                let vector = PackedVector {
                    base: double_key(value),
                    ..PackedVector::default()
                };
                packed.vectors.extend(std::iter::repeat_n(vector, vectors));
            }
            COMPRESSION_UNCOMPRESSED => {
                let data = segment(buffer, pointer)?;
                let stored = data.get(pointer.offset..).unwrap_or_default();
                let values = uncompressed_values(stored, pointer.tuple_count, 8)?;
                packed.negative_zero |= values.chunks_exact(8).any(|value| negative_zero(read(value)));
                let block = packed.hold(data);
                packed.vectors.extend((0..vectors).map(|v| PackedVector {
                    block,
                    byte: pointer.offset + v * DOUBLE_ROWS * 8,
                    bits: 64,
                    form: PackedForm::Bits,
                    ..PackedVector::default()
                }));
            }
            COMPRESSION_RLE => {
                let data = segment(buffer, pointer)?;
                let stored = data.get(pointer.offset..).unwrap_or_default();
                let Some((values, words)) = rle_runs(stored, pointer.tuple_count, 8)? else {
                    return Ok(None);
                };
                let runs = (values.len() / 8) as u32;
                let starts = packed.made.len() * 8;
                packed.made.extend(words);
                // few, as there is one a run
                let byte = packed.made.len() * 8;
                for value in stored[values].chunks_exact(8).map(read) {
                    packed.negative_zero |= negative_zero(value);
                    packed.made.push(double_key(value));
                }
                packed.vectors.extend((0..vectors).map(|v| PackedVector {
                    block: PackedVector::MADE,
                    byte,
                    bits: 64,
                    runs: Some(PackedRuns {
                        byte: starts + v * DOUBLE_ROWS / 32 * 8,
                        values: runs,
                    }),
                    ..PackedVector::default()
                }));
            }
            COMPRESSION_ALP => {
                let data = segment(buffer, pointer)?;
                let stored = data.get(pointer.offset..).unwrap_or_default();
                let found = alp_doubles(stored, pointer.tuple_count)?;
                let block = packed.blocks.len();
                for (v, vector) in found.into_iter().enumerate() {
                    let vector = match vector {
                        AlpDoubles::Bits(byte) => {
                            let rows = DOUBLE_ROWS.min(pointer.tuple_count - v * DOUBLE_ROWS);
                            let mut values = stored[byte..byte + rows * 8].chunks_exact(8);
                            packed.negative_zero |= values.any(|value| negative_zero(read(value)));
                            PackedVector {
                                block,
                                byte: pointer.offset + byte,
                                bits: 64,
                                form: PackedForm::Bits,
                                ..PackedVector::default()
                            }
                        }
                        AlpDoubles::Decimals {
                            byte,
                            bits,
                            frame,
                            factor,
                            exponent,
                            exceptions,
                        } => {
                            packed.negative_zero |= exceptions.iter().any(|&(_, value)| negative_zero(value));
                            PackedVector {
                                block,
                                byte: pointer.offset + byte,
                                bits: bits as u32,
                                base: frame as i64,
                                form: PackedForm::Decimals {
                                    factor,
                                    exponent,
                                    exceptions: packed.exceptions(exceptions),
                                },
                                ..PackedVector::default()
                            }
                        }
                    };
                    packed.vectors.push(vector);
                }
                packed.hold(data);
            }
            _ => return Ok(None),
        }
    }
    Ok(Some(packed))
}

impl PackedColumn {
    /// Keeps the values of `rows` that the packed ones are not. If a row is there twice, the last counts, as for a scan.
    fn exceptions(&mut self, mut rows: Vec<(usize, f64)>) -> Option<PackedExceptions> {
        if rows.is_empty() {
            return None;
        }
        rows.reverse();
        rows.sort_by_key(|&(row, _)| row);
        rows.dedup_by_key(|&mut (row, _)| row);
        let byte = self.made.len() * 8;
        let mut words = [0i64; DOUBLE_ROWS / 32];
        for &(row, _) in &rows {
            words[row / 32] |= 1 << (row % 32);
        }
        let mut before = 0;
        for word in &mut words {
            let marked = i64::from(word.count_ones());
            *word |= before << 32;
            before += marked;
        }
        self.made.extend(words);
        self.made.extend(rows.iter().map(|&(_, value)| double_key(value)));
        Some(PackedExceptions {
            byte,
            values: rows.len(),
        })
    }

    /// Keeps `block`, and gives its place.
    fn hold(&mut self, block: Arc<Vec<u8>>) -> usize {
        self.blocks.push(block);
        self.blocks.len() - 1
    }
}
