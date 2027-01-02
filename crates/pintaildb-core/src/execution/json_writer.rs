//! The text of rows in a JSON file, from the typed data of their columns: what `value_to_json` makes of their values.

use std::io::Write;

use pintaildb_common::Result;
use pintaildb_common::string_cast::{
    append_date, append_decimal, append_integer, append_short_double, append_timestamp, append_unsigned,
};
use pintaildb_common::types::{Date, ListEntry, LogicalTypeId, PhysicalType, Timestamp, extension_type_text};
use pintaildb_common::vector::{DataChunk, UnifiedFormat, Vector};

use super::csv::CsvWriteOptions;
use crate::function::json::{Json, is_json_type, parse_exact, write_real};

/// The DECIMALs of more digits than a DOUBLE holds are written as they are, the others as DOUBLEs.
const MAX_REAL_DECIMAL_WIDTH: u8 = 15;

/// What the values of a column are written by.
enum Kind<'a> {
    Bool,
    Int8,
    Int16,
    Int32,
    Int64,
    Int128,
    UInt8,
    UInt16,
    UInt32,
    UInt64,
    UInt128,
    Float,
    Double,
    Date,
    Timestamp,
    /// a DECIMAL's digits are read as the physical type, then divided by the power of ten
    RealDecimal(PhysicalType, f64),
    Decimal(PhysicalType, u8, u8),
    Text,
    Json,
    Enum(PhysicalType, &'a [String]),
    List(Box<Column<'a>>),
    Array(Box<Column<'a>>, usize),
    /// the fields, each with what is in front of its value
    Struct(Vec<(Vec<u8>, Column<'a>)>),
    /// any other type: the JSON of its values
    Values(&'a Vector),
}

struct Column<'a> {
    data: UnifiedFormat,
    kind: Kind<'a>,
}

/// `{"name":` of the first field of an object, `,"name":` of the others.
fn field_start(first: bool, name: &str) -> Vec<u8> {
    let mut start = vec![if first { b'{' } else { b',' }];
    append_string(&mut start, name.as_bytes());
    start.push(b':');
    start
}

/// Appends valid UTF-8 as a JSON string, as [`pintaildb_common::json::write_string`] writes it.
fn append_string(out: &mut Vec<u8>, text: &[u8]) {
    out.push(b'"');
    let mut rest = text;
    while let Some(at) = rest
        .iter()
        .position(|&byte| byte < 0x20 || byte == b'"' || byte == b'\\')
    {
        out.extend_from_slice(&rest[..at]);
        let escape = match rest[at] {
            b'"' => b'"',
            b'\\' => b'\\',
            b'\n' => b'n',
            b'\r' => b'r',
            b'\t' => b't',
            0x08 => b'b',
            0x0c => b'f',
            control => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.extend_from_slice(b"\\u00");
                out.push(HEX[usize::from(control >> 4)]);
                out.push(HEX[usize::from(control & 15)]);
                rest = &rest[at + 1..];
                continue;
            }
        };
        out.extend_from_slice(&[b'\\', escape]);
        rest = &rest[at + 1..];
    }
    out.extend_from_slice(rest);
    out.push(b'"');
}

/// [`append_string`] of text that may not be valid UTF-8, which is repaired.
fn append_text(out: &mut Vec<u8>, text: &[u8]) {
    if text.is_ascii() {
        append_string(out, text);
    } else {
        append_string(out, String::from_utf8_lossy(text).as_bytes());
    }
}

/// Appends what [`write_real`] gives.
fn append_real(out: &mut Vec<u8>, value: f64) {
    if !append_short_double(out, value) {
        let mut text = String::new();
        write_real(&mut text, value);
        out.extend_from_slice(text.as_bytes());
    }
}

fn append_display(out: &mut Vec<u8>, value: impl std::fmt::Display) {
    write!(out, "{value}").expect("writing to a vector");
}

/// The digits of a DECIMAL.
fn decimal_at(data: &UnifiedFormat, physical: PhysicalType, index: usize) -> i128 {
    match physical {
        PhysicalType::Int16 => data.data::<i16>()[index].into(),
        PhysicalType::Int32 => data.data::<i32>()[index].into(),
        PhysicalType::Int64 => data.data::<i64>()[index].into(),
        _ => data.data::<i128>()[index],
    }
}

impl<'a> Column<'a> {
    /// The first `count` rows of `vector`, which is flat if it is nested.
    fn new(options: &CsvWriteOptions, vector: &'a Vector, count: usize) -> Self {
        let ty = vector.logical_type();
        let physical = vector.physical_type();
        let kind = match ty.id() {
            _ if extension_type_text(ty).is_some() => Kind::Values(vector),
            LogicalTypeId::Boolean => Kind::Bool,
            LogicalTypeId::TinyInt => Kind::Int8,
            LogicalTypeId::SmallInt => Kind::Int16,
            LogicalTypeId::Integer => Kind::Int32,
            LogicalTypeId::BigInt => Kind::Int64,
            LogicalTypeId::HugeInt => Kind::Int128,
            LogicalTypeId::UTinyInt => Kind::UInt8,
            LogicalTypeId::USmallInt => Kind::UInt16,
            LogicalTypeId::UInteger => Kind::UInt32,
            LogicalTypeId::UBigInt => Kind::UInt64,
            LogicalTypeId::UHugeInt => Kind::UInt128,
            LogicalTypeId::Float => Kind::Float,
            LogicalTypeId::Double => Kind::Double,
            LogicalTypeId::Date if options.date_format.is_none() => Kind::Date,
            LogicalTypeId::Timestamp if options.timestamp_format.is_none() => Kind::Timestamp,
            LogicalTypeId::Varchar if is_json_type(ty) => Kind::Json,
            LogicalTypeId::Varchar | LogicalTypeId::Char => Kind::Text,
            LogicalTypeId::Decimal => match ty.decimal_properties() {
                Some((width, scale)) if width > MAX_REAL_DECIMAL_WIDTH => Kind::Decimal(physical, width, scale),
                Some((_, scale)) => Kind::RealDecimal(physical, 10f64.powi(i32::from(scale))),
                None => Kind::Values(vector),
            },
            LogicalTypeId::Enum => Kind::Enum(physical, ty.enum_values()),
            LogicalTypeId::List => Kind::List(Box::new(Self::new(options, vector.list_child(), vector.list_size()))),
            LogicalTypeId::Array => match ty.array_size() {
                Some(size) => {
                    let size = size as usize;
                    Kind::Array(Box::new(Self::new(options, vector.array_child(), count * size)), size)
                }
                None => Kind::Values(vector),
            },
            LogicalTypeId::Struct => Kind::Struct(
                ty.struct_children()
                    .iter()
                    .zip(vector.struct_children())
                    .enumerate()
                    .map(|(i, ((name, _), child))| (field_start(i == 0, name), Self::new(options, child, count)))
                    .collect(),
            ),
            _ => Kind::Values(vector),
        };
        Self {
            data: vector.to_unified(count),
            kind,
        }
    }

    /// Appends the JSON of row `row`.
    fn write(&self, options: &CsvWriteOptions, out: &mut Vec<u8>, row: usize) -> Result<()> {
        let data = &self.data;
        let index = data.sel.get(row);
        if !data.validity.is_valid(index) {
            out.extend_from_slice(b"null");
            return Ok(());
        }
        match &self.kind {
            Kind::Bool => out.extend_from_slice(if data.data::<bool>()[index] { b"true" } else { b"false" }),
            Kind::Int8 => append_integer(out, data.data::<i8>()[index].into()),
            Kind::Int16 => append_integer(out, data.data::<i16>()[index].into()),
            Kind::Int32 => append_integer(out, data.data::<i32>()[index].into()),
            Kind::Int64 => append_integer(out, data.data::<i64>()[index]),
            Kind::Int128 => append_display(out, data.data::<i128>()[index]),
            Kind::UInt8 => append_unsigned(out, data.data::<u8>()[index].into()),
            Kind::UInt16 => append_unsigned(out, data.data::<u16>()[index].into()),
            Kind::UInt32 => append_unsigned(out, data.data::<u32>()[index].into()),
            Kind::UInt64 => append_unsigned(out, data.data::<u64>()[index]),
            Kind::UInt128 => append_display(out, data.data::<u128>()[index]),
            Kind::Float => {
                let value = data.data::<f32>()[index];
                if value.is_finite() {
                    write!(out, "{value:?}").expect("writing to a vector");
                } else {
                    append_real(out, value.into());
                }
            }
            Kind::Double => append_real(out, data.data::<f64>()[index]),
            Kind::Date => {
                out.push(b'"');
                append_date(out, Date(data.data::<i32>()[index]));
                out.push(b'"');
            }
            Kind::Timestamp => {
                out.push(b'"');
                append_timestamp(out, Timestamp(data.data::<i64>()[index]));
                out.push(b'"');
            }
            Kind::RealDecimal(physical, power) => append_real(out, decimal_at(data, *physical, index) as f64 / power),
            Kind::Decimal(physical, width, scale) => {
                let start = out.len();
                append_decimal(out, decimal_at(data, *physical, index), *width, *scale);
                // a DECIMAL of only fractional digits leaves out the integer part, which JSON needs
                if width == scale {
                    let start = start + usize::from(out[start] == b'-');
                    out.insert(start, b'0');
                }
            }
            Kind::Text => append_text(out, data.str_at(row)),
            Kind::Json => {
                let text = String::from_utf8_lossy(data.str_at(row));
                match parse_exact(&text) {
                    Ok(value) => out.extend_from_slice(value.text().as_bytes()),
                    Err(_) => out.extend_from_slice(text.as_bytes()),
                }
            }
            Kind::Enum(physical, names) => {
                let value = match physical {
                    PhysicalType::UInt8 => data.data::<u8>()[index].into(),
                    PhysicalType::UInt16 => data.data::<u16>()[index].into(),
                    _ => data.data::<u32>()[index] as usize,
                };
                append_string(out, names[value].as_bytes());
            }
            Kind::List(items) => {
                let entry = data.data::<ListEntry>()[index];
                items.write_items(options, out, entry.offset as usize, entry.length as usize)?;
            }
            Kind::Array(items, size) => items.write_items(options, out, index * size, *size)?,
            Kind::Struct(fields) => {
                for (start, field) in fields {
                    out.extend_from_slice(start);
                    field.write(options, out, index)?;
                }
                out.push(b'}');
            }
            Kind::Values(vector) => {
                let value: Json = options.formatted_json(&vector.get_value(row))?;
                out.extend_from_slice(value.text().as_bytes());
            }
        }
        Ok(())
    }

    /// Appends the JSON array of `count` rows from `first` on.
    fn write_items(&self, options: &CsvWriteOptions, out: &mut Vec<u8>, first: usize, count: usize) -> Result<()> {
        out.push(b'[');
        for row in first..first + count {
            if row > first {
                out.push(b',');
            }
            self.write(options, out, row)?;
        }
        out.push(b']');
        Ok(())
    }
}

/// `vector` with flat vectors where it is nested, all the way down.
fn flat_if_nested(vector: &Vector, count: usize) -> Vector {
    let mut flat = vector.clone();
    match vector.physical_type() {
        PhysicalType::List => {
            flat.flatten(count);
            let size = flat.list_size();
            let child = flat_if_nested(flat.list_child(), size);
            *flat.list_child_mut() = child;
        }
        PhysicalType::Array => {
            flat.flatten(count);
            let size = flat.logical_type().array_size().unwrap_or(0) as usize;
            let child = flat_if_nested(flat.array_child(), count * size);
            *flat.array_child_mut() = child;
        }
        PhysicalType::Struct => {
            flat.flatten(count);
            for child in flat.struct_children_mut() {
                *child = flat_if_nested(child, count);
            }
        }
        _ => {}
    }
    flat
}

impl CsvWriteOptions {
    /// Appends `columns` of `rows` of `chunk` as JSON objects with the names `names`, each with the
    /// [`Self::separator`] in front of it.
    pub(super) fn write_json_rows(
        &self,
        out: &mut Vec<u8>,
        chunk: &DataChunk,
        rows: &[usize],
        columns: &[usize],
        names: &[String],
    ) -> Result<()> {
        let vectors: Vec<Vector> = columns
            .iter()
            .map(|&column| flat_if_nested(chunk.column(column), chunk.len()))
            .collect();
        let fields: Vec<(Vec<u8>, Column<'_>)> = columns
            .iter()
            .zip(&vectors)
            .enumerate()
            .map(|(i, (&column, vector))| {
                (
                    field_start(i == 0, &names[column]),
                    Column::new(self, vector, chunk.len()),
                )
            })
            .collect();
        for &row in rows {
            out.extend_from_slice(self.separator());
            if fields.is_empty() {
                out.push(b'{');
            }
            for (start, field) in &fields {
                out.extend_from_slice(start);
                field.write(self, out, row)?;
            }
            out.push(b'}');
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pintaildb_common::json::write_string;

    #[test]
    fn strings_and_numbers_are_written_as_json_writes_them() {
        let every: String = (0u8..128).map(char::from).collect();
        for text in [
            "",
            "plain",
            "\"",
            "a\\b\"c\n",
            "é ü 漢字 \u{1f986}\u{1}\u{1f}",
            "\u{7f}\u{0}",
            &every,
        ] {
            let (mut out, mut expected) = (Vec::new(), String::new());
            append_text(&mut out, text.as_bytes());
            write_string(&mut expected, text);
            assert_eq!(String::from_utf8(out).unwrap(), expected);
        }
        let mut numbers = vec![
            0.0,
            -0.0,
            1e-4,
            0.00012,
            9.9e-5,
            1e11,
            1e15,
            1e16,
            1e300,
            f64::MIN_POSITIVE,
            f64::MAX,
        ];
        numbers.extend([
            f64::NAN,
            -f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            0.1 + 0.2,
            99_999_999_999.999_9,
        ]);
        numbers.extend((1..20_000).map(|i| f64::from(i) * 0.37 / 100.0));
        numbers.extend((1..20_000).map(|i| f64::from(i) / 7.0));
        for number in numbers.iter().flat_map(|&number| [number, -number]) {
            let (mut out, mut expected) = (Vec::new(), String::new());
            append_real(&mut out, number);
            write_real(&mut expected, number);
            assert_eq!(String::from_utf8(out).unwrap(), expected);
        }
    }
}
