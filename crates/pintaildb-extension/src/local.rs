//! Whole columns between the host's vectors and an extension's own [`Vector`]s (PintailDB's vector type, compiled
//! into the extension): for an extension that works on vectors of its own and hands the host a chunk at a time.
//! The copies are typed, a column at a time; they take the scalar types (numbers, booleans, temporal types,
//! intervals, strings), not the nested ones.

use pintaildb_common::types::{Interval, LogicalType, PhysicalType};
use pintaildb_common::vector::Vector;
use pintaildb_common::{Error, ErrorKind, Result};

use crate::column::{Column, ColumnMut, OwnedColumn};

fn nested(ty: &LogicalType) -> Error {
    Error::new(
        ErrorKind::NotImplemented,
        format!("a {ty} column cannot be copied between the host and the extension's own vectors"),
    )
}

macro_rules! for_scalar_types {
    ($physical:expr, $ty:expr, $fixed:ident, $strings:block) => {
        match $physical {
            PhysicalType::Bool => $fixed!(bool),
            PhysicalType::Int8 => $fixed!(i8),
            PhysicalType::Int16 => $fixed!(i16),
            PhysicalType::Int32 => $fixed!(i32),
            PhysicalType::Int64 => $fixed!(i64),
            PhysicalType::Int128 => $fixed!(i128),
            PhysicalType::UInt8 => $fixed!(u8),
            PhysicalType::UInt16 => $fixed!(u16),
            PhysicalType::UInt32 => $fixed!(u32),
            PhysicalType::UInt64 => $fixed!(u64),
            PhysicalType::UInt128 => $fixed!(u128),
            PhysicalType::Float => $fixed!(f32),
            PhysicalType::Double => $fixed!(f64),
            PhysicalType::Interval => $fixed!(Interval),
            PhysicalType::Varchar => $strings,
            _ => return Err(nested($ty)),
        }
    };
}

impl ColumnMut<'_> {
    /// Writes rows `0..count` of `source`, a vector of the column's type, into rows `0..count`.
    pub fn write_vector(&mut self, source: &Vector, count: usize) -> Result<()> {
        if source.logical_type().physical_type() != self.logical_type().physical_type() {
            return Err(Error::new(
                ErrorKind::Internal,
                format!(
                    "cannot write a {} vector into a {} column",
                    source.logical_type(),
                    self.logical_type()
                ),
            ));
        }
        let unified = source.to_unified(count);
        let ty = self.logical_type().clone();
        macro_rules! fixed {
            ($t:ty) => {{
                let data = unified.data::<$t>();
                let out = self.data_mut::<$t>();
                for row in 0..count {
                    out[row] = data[unified.sel.get(row)];
                }
            }};
        }
        for_scalar_types!(ty.physical_type(), &ty, fixed, {
            self.set_strs(
                0,
                (0..count).map(|row| unified.is_valid(row).then(|| unified.str_at(row))),
            );
        });
        for row in 0..count {
            if !unified.is_valid(row) {
                self.set_null(row, true);
            }
        }
        Ok(())
    }
}

impl Column<'_> {
    /// Rows `0..count` as a flat vector of the extension's own.
    pub fn to_vector(&self, count: usize) -> Result<Vector> {
        let ty = self.logical_type().clone();
        let mut out = Vector::new(ty.clone(), count.max(1));
        macro_rules! fixed {
            ($t:ty) => {{
                let data = self.data::<$t>();
                let target = out.data_mut::<$t>();
                for row in 0..count {
                    target[row] = data[self.index(row)];
                }
            }};
        }
        for_scalar_types!(ty.physical_type(), &ty, fixed, {
            out.write_strs(count, |row, bytes| match self.str_at(row) {
                Some(text) => {
                    bytes.extend_from_slice(text);
                    true
                }
                None => false,
            });
        });
        for row in 0..count {
            if !self.is_valid(row) {
                out.set_null(row, true);
            }
        }
        Ok(out)
    }
}

impl OwnedColumn {
    /// A host vector with rows `0..count` of `source`.
    pub fn from_vector(source: &Vector, count: usize) -> Result<OwnedColumn> {
        let mut column = OwnedColumn::new(source.logical_type(), count.max(1))?;
        column.writer()?.write_vector(source, count)?;
        Ok(column)
    }
}

/// [`crate::cast`] of the extension's own vector: rows `0..count` of `source` as `ty`, cast by the host (with
/// `try_cast`, what does not cast is NULL; else it is an error).
pub fn cast_vector(source: &Vector, count: usize, ty: &LogicalType, try_cast: bool) -> Result<Vector> {
    let host = OwnedColumn::from_vector(source, count)?;
    let cast = crate::cast(&host.column()?, count, ty, try_cast)?;
    cast.column()?.to_vector(count)
}
