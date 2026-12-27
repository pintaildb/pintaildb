//! Ported from `EnumType::VerifyValues` of newer versions of the C++ baseline.
//!
//! What a damaged file has as an ENUM: a number that no value of the type has. Everything that reads an ENUM looks its
//! value up by the number, so the numbers are checked as they come out of the file.

use pintaildb_common::types::{ListEntry, LogicalType, LogicalTypeId, PhysicalType};
use pintaildb_common::vector::{Vector, VectorType};
use pintaildb_common::{Error, ErrorKind, Result};

/// Whether values of type `ty` are ENUMs or have some in them.
pub(super) fn holds_enums(ty: &LogicalType) -> bool {
    match ty.physical_type() {
        PhysicalType::Struct => ty.struct_children().iter().any(|(_, ty)| holds_enums(ty)),
        PhysicalType::List | PhysicalType::Array => ty.child_type().is_some_and(holds_enums),
        _ => ty.id() == LogicalTypeId::Enum,
    }
}

/// Fails if one of the first `count` rows of `vector` has a number in an ENUM that is none of its values. What is under
/// a NULL is not looked at.
pub(super) fn check_enums(vector: &Vector, count: usize) -> Result<()> {
    let ty = vector.logical_type();
    if ty.id() == LogicalTypeId::Enum && vector.vector_type() == VectorType::Flat {
        let values = ty.enum_values().len();
        let highest = match ty.physical_type() {
            PhysicalType::UInt8 => usize::from(vector.data::<u8>()[..count].iter().copied().max().unwrap_or(0)),
            PhysicalType::UInt16 => usize::from(vector.data::<u16>()[..count].iter().copied().max().unwrap_or(0)),
            _ => vector.data::<u32>()[..count].iter().copied().max().unwrap_or(0) as usize,
        };
        if highest < values {
            return Ok(());
        }
    }
    let rows: Vec<usize> = (0..count).collect();
    check_rows(vector, &rows)
}

fn check_rows(vector: &Vector, rows: &[usize]) -> Result<()> {
    let ty = vector.logical_type();
    if rows.is_empty() || !holds_enums(ty) {
        return Ok(());
    }
    if let Some((selection, child)) = vector.dictionary() {
        let rows: Vec<usize> = rows.iter().map(|&row| selection.get(row)).collect();
        return check_rows(child, &rows);
    }
    let first = [0];
    let rows = match vector.vector_type() {
        VectorType::Constant => &first,
        _ => rows,
    };
    let valid = rows.iter().copied().filter(|&row| vector.is_valid(row));
    match ty.physical_type() {
        PhysicalType::Struct => {
            let rows: Vec<usize> = valid.collect();
            vector
                .struct_children()
                .iter()
                .try_for_each(|child| check_rows(child, &rows))
        }
        PhysicalType::List => {
            let entries = vector.data::<ListEntry>();
            let elements: Vec<usize> = valid
                .flat_map(|row| {
                    let entry = &entries[row];
                    entry.offset as usize..(entry.offset + entry.length) as usize
                })
                .collect();
            check_rows(vector.list_child(), &elements)
        }
        PhysicalType::Array => {
            let size = ty.array_size().unwrap_or(0) as usize;
            let elements: Vec<usize> = valid.flat_map(|row| row * size..(row + 1) * size).collect();
            check_rows(vector.array_child(), &elements)
        }
        physical => {
            let number = |row: usize| match physical {
                PhysicalType::UInt8 => u32::from(vector.data::<u8>()[row]),
                PhysicalType::UInt16 => u32::from(vector.data::<u16>()[row]),
                _ => vector.data::<u32>()[row],
            };
            let values = ty.enum_values().len();
            match valid.map(number).find(|&number| number as usize >= values) {
                Some(number) => Err(Error::new(
                    ErrorKind::DataCorruption,
                    format!("ENUM value {number} is out of range for an ENUM type with {values} values"),
                )),
                None => Ok(()),
            }
        }
    }
}
