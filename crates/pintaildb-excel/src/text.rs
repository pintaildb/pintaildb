// Ported from pintaildb-excel src/excel/excel_extension.cpp (`NumberFormatFunction`, `LoadInternal`) @ 253b166:
// the scalar functions `text` and `excel_text`, a number formatted by an Excel number format.

use pintaildb_common::types::LogicalType;
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_extension::{Chunk, ColumnMut, Scalar};

/// `NumberFormatFunction`: `BinaryExecutor::Execute<double, string_t, string_t>`, NULL in, NULL out.
fn number_format(arguments: &Chunk<'_>, result: &mut ColumnMut<'_>) -> Result<()> {
    let (numbers, formats) = (arguments.column(0), arguments.column(1));
    let values = numbers.data::<f64>();
    let mut texts = Vec::with_capacity(arguments.len());
    for row in 0..arguments.len() {
        let (Some(format), true) = (formats.str_at(row), numbers.is_valid(row)) else {
            texts.push(None);
            continue;
        };
        let format = String::from_utf8_lossy(format);
        match crate::numformat::try_format_number(values[numbers.index(row)], &format) {
            Some(text) => texts.push(Some(text)),
            // `NumberFormatScalarFunction`: whatever the formatter throws becomes an InternalException
            None => return Err(Error::new(ErrorKind::Internal, "Unexpected result for number format")),
        }
    }
    result.set_strs(0, texts.iter().map(|text| text.as_deref().map(str::as_bytes)));
    Ok(())
}

/// `text(DOUBLE, VARCHAR)` and its alias `excel_text`.
pub fn functions() -> Vec<Scalar> {
    ["text", "excel_text"]
        .into_iter()
        .map(|name| {
            Scalar::new(
                name,
                vec![LogicalType::DOUBLE, LogicalType::VARCHAR],
                LogicalType::VARCHAR,
                number_format,
            )
        })
        .collect()
}
