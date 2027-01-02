// Ported from cpp-baseline/src/common/csv_writer.cpp @ rust-port-baseline
//
//! The text of rows in a CSV file, from the typed data of their columns.

use std::borrow::Cow;

use pintaildb_common::Result;
use pintaildb_common::string_cast::{
    append_date, append_decimal, append_double, append_float, append_integer, append_timestamp, append_unsigned,
};
use pintaildb_common::types::{Date, LogicalType, LogicalTypeId, PhysicalType, Timestamp, extension_type_text};
use pintaildb_common::vector::{DataChunk, SelectionVector, UnifiedFormat, Vector};

use super::csv::CsvWriteOptions;
use crate::function::cast::{CastMode, cast_vector};
use crate::function::dates::strftime_column;

/// What the text of numbers, booleans, dates, timestamps, times, intervals and UUIDs is made of.
const PLAIN_BYTES: &[u8] = b"0123456789+-.: ()BCabcdefhilmnorstuy";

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
}

impl<'a> Cells<'a> {
    /// `None` for a column that is made into texts first ([`CsvWriteOptions::texts`]).
    fn new(options: &CsvWriteOptions, vector: &'a Vector, data: &'a UnifiedFormat) -> Option<Self> {
        let ty = vector.logical_type();
        if extension_type_text(ty).is_some() {
            return None;
        }
        Some(match ty.id() {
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
                _ => return None,
            },
            LogicalTypeId::Enum => match vector.physical_type() {
                PhysicalType::UInt8 => Self::Enum8(data.data(), ty.enum_values()),
                PhysicalType::UInt16 => Self::Enum16(data.data(), ty.enum_values()),
                PhysicalType::UInt32 => Self::Enum32(data.data(), ty.enum_values()),
                _ => return None,
            },
            _ => return None,
        })
    }
}

struct Column<'a> {
    cells: Cells<'a>,
    data: &'a UnifiedFormat,
    /// Whether the data is of the written rows alone, in their order.
    gathered: bool,
    /// Whether these are texts of [`PLAIN_BYTES`] alone.
    plain: bool,
    /// `FORCE_QUOTE`
    force: bool,
}

impl CsvWriteOptions {
    /// The texts of `rows` of `vector`, which has `count`: by strftime with the format the COPY gave for its type, or by
    /// the cast to VARCHAR (`CreateCastExpressions`).
    fn texts(&self, vector: &Vector, count: usize, rows: &[usize]) -> Result<UnifiedFormat> {
        let format = match vector.logical_type().id() {
            LogicalTypeId::Date => &self.date_format,
            LogicalTypeId::Timestamp
            | LogicalTypeId::TimestampTz
            | LogicalTypeId::TimestampNs
            | LogicalTypeId::TimestampTzNs => &self.timestamp_format,
            _ => &None,
        };
        let mut vector = vector.clone();
        if rows.len() != count || rows.iter().enumerate().any(|(position, &row)| position != row) {
            let selection = SelectionVector::from_vec(rows.iter().map(|&row| row as u32).collect());
            vector.slice(&selection, rows.len());
        }
        let texts = match format {
            Some(format) => strftime_column(&vector, format, rows.len())?,
            None => {
                let mut texts = Vector::new(LogicalType::VARCHAR, 0);
                cast_vector(&vector, &mut texts, rows.len(), CastMode::Strict)?;
                texts
            }
        };
        Ok(texts.to_unified(rows.len()))
    }

    /// Whether [`Self::texts`] of a column of type `ty` have [`PLAIN_BYTES`] alone.
    fn has_plain_texts(&self, ty: &LogicalType) -> bool {
        let plain = match ty.id() {
            LogicalTypeId::HugeInt
            | LogicalTypeId::UHugeInt
            | LogicalTypeId::Uuid
            | LogicalTypeId::Interval
            | LogicalTypeId::Time
            | LogicalTypeId::TimeNs
            | LogicalTypeId::TimeTz
            | LogicalTypeId::TimestampSec
            | LogicalTypeId::TimestampMs => true,
            LogicalTypeId::TimestampNs => self.timestamp_format.is_none(),
            _ => false,
        };
        plain && extension_type_text(ty).is_none()
    }

    /// Appends `columns` of `rows` of `chunk` as lines of CSV.
    pub(super) fn write_csv_rows(
        &self,
        out: &mut Vec<u8>,
        chunk: &DataChunk,
        rows: &[usize],
        columns: &[usize],
    ) -> Result<()> {
        let vectors = || columns.iter().map(|&column| chunk.column(column));
        let data: Vec<UnifiedFormat> = vectors().map(|vector| vector.to_unified(chunk.len())).collect();
        let typed: Vec<Option<Cells<'_>>> = vectors()
            .zip(&data)
            .map(|(vector, data)| Cells::new(self, vector, data))
            .collect();
        let texts = vectors()
            .zip(&typed)
            .map(|(vector, typed)| match typed {
                Some(_) => Ok(None),
                None => self.texts(vector, chunk.len(), rows).map(Some),
            })
            .collect::<Result<Vec<Option<UnifiedFormat>>>>()?;
        let cells: Vec<Column<'_>> = typed
            .into_iter()
            .zip(data.iter().zip(&texts))
            .zip(columns)
            .map(|((typed, (data, texts)), &column)| Column {
                plain: texts.is_some() && self.has_plain_texts(chunk.column(column).logical_type()),
                cells: typed.unwrap_or(Cells::Text),
                data: texts.as_ref().unwrap_or(data),
                gathered: texts.is_some(),
                force: self.force_quote.get(column).copied().unwrap_or(false),
            })
            .collect();
        // the bytes that a value is quoted for
        let mut special = [false; 256];
        let single = [Some(b'\n'), Some(b'\r'), self.quote, self.comment];
        for byte in single.into_iter().chain([self.delimiter.first().copied()]).flatten() {
            special[usize::from(byte)] = true;
        }
        for &byte in self.other_delimiters(columns.len()) {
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
        for (position, &row) in rows.iter().enumerate() {
            for (i, column) in cells.iter().enumerate() {
                if i > 0 {
                    out.extend_from_slice(&self.delimiter);
                }
                let row = if column.gathered { position } else { row };
                let index = column.data.sel.get(row);
                if !column.data.validity.is_valid(index) {
                    out.extend_from_slice(self.null_str.as_bytes());
                    continue;
                }
                let start = out.len();
                match &column.cells {
                    Cells::Text if column.plain && !check_plain && !column.force => {
                        out.extend_from_slice(column.data.str_at(row));
                        continue;
                    }
                    Cells::Text => {
                        self.write_text(out, column.data.str_at(row), column.force, &special);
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
                    Cells::Bool(values) => out.extend_from_slice(if values[index] { b"true" } else { b"false" }),
                    Cells::Int8(values) => append_integer(out, values[index].into()),
                    Cells::Int16(values) => append_integer(out, values[index].into()),
                    Cells::Int32(values) => append_integer(out, values[index].into()),
                    Cells::Int64(values) => append_integer(out, values[index]),
                    Cells::UInt8(values) => append_unsigned(out, values[index].into()),
                    Cells::UInt16(values) => append_unsigned(out, values[index].into()),
                    Cells::UInt32(values) => append_unsigned(out, values[index].into()),
                    Cells::UInt64(values) => append_unsigned(out, values[index]),
                    Cells::Float(values) => append_float(out, values[index]),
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
        let quoted = force
            || *bytes == *self.null_str.as_bytes()
            || bytes.iter().any(|&byte| special[usize::from(byte)])
            || self.looks_single_quoted(&bytes);
        if quoted {
            self.write_value(out, &bytes, true);
        } else {
            out.extend_from_slice(&bytes);
        }
    }
}
