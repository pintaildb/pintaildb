// Ported from cpp-baseline/src/common/csv_writer.cpp @ rust-port-baseline
//
//! The text of rows in a CSV file, from the typed data of their columns.

use std::borrow::Cow;

use pintaildb_common::Result;
use pintaildb_common::string_cast::{
    append_date, append_decimal, append_double, append_integer, append_timestamp, append_unsigned, format_float,
};
use pintaildb_common::types::{Date, LogicalTypeId, PhysicalType, Timestamp, extension_type_text};
use pintaildb_common::vector::{DataChunk, UnifiedFormat, Vector};

use super::csv::CsvWriteOptions;

/// What the text of numbers, booleans, dates and timestamps is made of.
const PLAIN_BYTES: &[u8] = b"0123456789+-.: ()BCaefilnrstuy";

/// What a value is written by.
enum Cells<'a> {
    Bool(&'a [bool]),
    Int8(&'a [i8]),
    Int16(&'a [i16]),
    Int32(&'a [i32]),
    Int64(&'a [i64]),
    UInt8(&'a [u8]),
    UInt16(&'a [u16]),
    UInt32(&'a [u32]),
    UInt64(&'a [u64]),
    Float(&'a [f32]),
    Double(&'a [f64]),
    Date(&'a [i32]),
    Timestamp(&'a [i64]),
    Decimal16(&'a [i16], u8, u8),
    Decimal32(&'a [i32], u8, u8),
    Decimal64(&'a [i64], u8, u8),
    Decimal128(&'a [i128], u8, u8),
    Text,
    Enum8(&'a [u8], &'a [String]),
    Enum16(&'a [u16], &'a [String]),
    Enum32(&'a [u32], &'a [String]),
    /// any other type: the text of its values
    Values(&'a Vector),
}

impl<'a> Cells<'a> {
    fn new(options: &CsvWriteOptions, vector: &'a Vector, data: &'a UnifiedFormat) -> Self {
        let ty = vector.logical_type();
        if extension_type_text(ty).is_some() {
            return Self::Values(vector);
        }
        match ty.id() {
            LogicalTypeId::Boolean => Self::Bool(data.data()),
            LogicalTypeId::TinyInt => Self::Int8(data.data()),
            LogicalTypeId::SmallInt => Self::Int16(data.data()),
            LogicalTypeId::Integer => Self::Int32(data.data()),
            LogicalTypeId::BigInt => Self::Int64(data.data()),
            LogicalTypeId::UTinyInt => Self::UInt8(data.data()),
            LogicalTypeId::USmallInt => Self::UInt16(data.data()),
            LogicalTypeId::UInteger => Self::UInt32(data.data()),
            LogicalTypeId::UBigInt => Self::UInt64(data.data()),
            LogicalTypeId::Float => Self::Float(data.data()),
            LogicalTypeId::Double => Self::Double(data.data()),
            LogicalTypeId::Date if options.date_format.is_none() => Self::Date(data.data()),
            LogicalTypeId::Timestamp if options.timestamp_format.is_none() => Self::Timestamp(data.data()),
            LogicalTypeId::Varchar | LogicalTypeId::Char => Self::Text,
            LogicalTypeId::Decimal => match (ty.decimal_properties(), vector.physical_type()) {
                (Some((width, scale)), PhysicalType::Int16) => Self::Decimal16(data.data(), width, scale),
                (Some((width, scale)), PhysicalType::Int32) => Self::Decimal32(data.data(), width, scale),
                (Some((width, scale)), PhysicalType::Int64) => Self::Decimal64(data.data(), width, scale),
                (Some((width, scale)), PhysicalType::Int128) => Self::Decimal128(data.data(), width, scale),
                _ => Self::Values(vector),
            },
            LogicalTypeId::Enum => match vector.physical_type() {
                PhysicalType::UInt8 => Self::Enum8(data.data(), ty.enum_values()),
                PhysicalType::UInt16 => Self::Enum16(data.data(), ty.enum_values()),
                PhysicalType::UInt32 => Self::Enum32(data.data(), ty.enum_values()),
                _ => Self::Values(vector),
            },
            _ => Self::Values(vector),
        }
    }
}

struct Column<'a> {
    cells: Cells<'a>,
    data: Option<&'a UnifiedFormat>,
    /// `FORCE_QUOTE`
    force: bool,
}

impl CsvWriteOptions {
    /// Appends `columns` of `rows` of `chunk` as lines of CSV.
    pub(super) fn write_csv_rows(
        &self,
        out: &mut Vec<u8>,
        chunk: &DataChunk,
        rows: &[usize],
        columns: &[usize],
    ) -> Result<()> {
        let nested = |vector: &Vector| {
            matches!(
                vector.physical_type(),
                PhysicalType::List | PhysicalType::Struct | PhysicalType::Array
            )
        };
        let data: Vec<Option<UnifiedFormat>> = columns
            .iter()
            .map(|&column| chunk.column(column))
            .map(|vector| (!nested(vector)).then(|| vector.to_unified(chunk.len())))
            .collect();
        let cells: Vec<Column<'_>> = columns
            .iter()
            .zip(&data)
            .map(|(&column, data)| Column {
                cells: match data {
                    Some(data) => Cells::new(self, chunk.column(column), data),
                    None => Cells::Values(chunk.column(column)),
                },
                data: data.as_ref(),
                force: self.force_quote.get(column).copied().unwrap_or(false),
            })
            .collect();
        // the bytes that a value is quoted for
        let mut special = [false; 256];
        let single = [Some(b'\n'), Some(b'\r'), self.quote, self.comment];
        for byte in single.into_iter().chain([self.delimiter.first().copied()]).flatten() {
            special[usize::from(byte)] = true;
        }
        // whether a number may have to be quoted
        let check_plain = PLAIN_BYTES.iter().any(|&byte| special[usize::from(byte)])
            || self
                .null_str
                .bytes()
                .next()
                .is_some_and(|byte| PLAIN_BYTES.contains(&byte));
        let mut scratch = Vec::new();
        for &row in rows {
            for (i, column) in cells.iter().enumerate() {
                if i > 0 {
                    out.extend_from_slice(&self.delimiter);
                }
                let index = match column.data {
                    Some(data) => {
                        let index = data.sel.get(row);
                        if !data.validity.is_valid(index) {
                            out.extend_from_slice(self.null_str.as_bytes());
                            continue;
                        }
                        index
                    }
                    None => row,
                };
                let start = out.len();
                match &column.cells {
                    Cells::Text => {
                        let bytes = column.data.map_or(&b""[..], |data| data.str_at(row));
                        self.write_text(out, bytes, column.force, &special);
                        continue;
                    }
                    Cells::Enum8(values, names) => {
                        self.write_text(
                            out,
                            names[usize::from(values[index])].as_bytes(),
                            column.force,
                            &special,
                        );
                        continue;
                    }
                    Cells::Enum16(values, names) => {
                        self.write_text(
                            out,
                            names[usize::from(values[index])].as_bytes(),
                            column.force,
                            &special,
                        );
                        continue;
                    }
                    Cells::Enum32(values, names) => {
                        self.write_text(out, names[values[index] as usize].as_bytes(), column.force, &special);
                        continue;
                    }
                    Cells::Values(vector) => {
                        let value = vector.get_value(row);
                        if value.is_null() {
                            out.extend_from_slice(self.null_str.as_bytes());
                        } else {
                            self.write_text(out, self.formatted(&value)?.as_bytes(), column.force, &special);
                        }
                        continue;
                    }
                    Cells::Bool(values) => out.extend_from_slice(if values[index] { b"true" } else { b"false" }),
                    Cells::Int8(values) => append_integer(out, values[index].into()),
                    Cells::Int16(values) => append_integer(out, values[index].into()),
                    Cells::Int32(values) => append_integer(out, values[index].into()),
                    Cells::Int64(values) => append_integer(out, values[index]),
                    Cells::UInt8(values) => append_unsigned(out, values[index].into()),
                    Cells::UInt16(values) => append_unsigned(out, values[index].into()),
                    Cells::UInt32(values) => append_unsigned(out, values[index].into()),
                    Cells::UInt64(values) => append_unsigned(out, values[index]),
                    Cells::Float(values) => out.extend_from_slice(format_float(values[index]).as_bytes()),
                    Cells::Double(values) => append_double(out, values[index]),
                    Cells::Date(values) => append_date(out, Date(values[index])),
                    Cells::Timestamp(values) => append_timestamp(out, Timestamp(values[index])),
                    Cells::Decimal16(values, width, scale) => append_decimal(out, values[index].into(), *width, *scale),
                    Cells::Decimal32(values, width, scale) => append_decimal(out, values[index].into(), *width, *scale),
                    Cells::Decimal64(values, width, scale) => append_decimal(out, values[index].into(), *width, *scale),
                    Cells::Decimal128(values, width, scale) => append_decimal(out, values[index], *width, *scale),
                }
                if check_plain || column.force {
                    scratch.clear();
                    scratch.extend_from_slice(&out[start..]);
                    out.truncate(start);
                    self.write_text(out, &scratch, column.force, &special);
                }
            }
            out.extend_from_slice(self.new_line.as_bytes());
        }
        Ok(())
    }

    /// [`Self::write_value`] of text, with the bytes that it is quoted for.
    #[inline]
    fn write_text(&self, out: &mut Vec<u8>, bytes: &[u8], force: bool, special: &[bool; 256]) {
        let bytes = if bytes.is_ascii() {
            Cow::Borrowed(bytes)
        } else {
            match String::from_utf8_lossy(bytes) {
                Cow::Borrowed(_) => Cow::Borrowed(bytes),
                Cow::Owned(repaired) => Cow::Owned(repaired.into_bytes()),
            }
        };
        let quoted =
            force || *bytes == *self.null_str.as_bytes() || bytes.iter().any(|&byte| special[usize::from(byte)]);
        if quoted {
            self.write_value(out, &bytes, force);
        } else {
            out.extend_from_slice(&bytes);
        }
    }
}
