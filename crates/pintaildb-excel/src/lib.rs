//! `read_xlsx` and COPY TO/FROM xlsx for PintailDB: a port of the C++ baseline's excel extension
//! (its repository @ 253b166, `src/excel/xlsx/read_xlsx.cpp` and
//! `copy_xlsx.cpp`, with `xlsx_appender.hpp` for MODE 'append' and 'replace'), and the `text`/`excel_text` number-format
//! functions (`excel_extension.cpp`, with the formatter in `numformat`).
//!
//! The extension reads the zip archive with minizip-ng and its XML with expat; this crate reads the zip format
//! itself (`zip`, `zip_write`) and its XML with quick-xml (`xml`). It is built on the extension SDK (`pintaildb-extension`): `pintaildb-database`
//! links it in with the `excel` feature and registers it on every new database through [`entry`], and
//! `extensions/excel` builds it as a `.pintaildb_extension` file that `LOAD` takes.

mod append;
mod copy;
pub mod numformat;
mod parsers;
mod parts;
mod read;
mod sheet;
mod text;
mod xml;
mod zip;
mod zip_write;

use pintaildb_common::Result;
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;
use pintaildb_extension::{Copy, Extension, Replacement, Table};

/// `ReadXLSX::GetFunction`: `read_xlsx(file_path, ...)` with its named parameters.
pub fn read_xlsx_function() -> Table {
    Table::new("read_xlsx", vec![LogicalType::VARCHAR], read::ReadXlsx)
        .named("header", LogicalType::BOOLEAN)
        .named("all_varchar", LogicalType::BOOLEAN)
        .named("ignore_errors", LogicalType::BOOLEAN)
        .named("range", LogicalType::VARCHAR)
        .named("sheet", LogicalType::VARCHAR)
        .named("stop_at_empty", LogicalType::BOOLEAN)
        .named("empty_as_varchar", LogicalType::BOOLEAN)
        .named("normalize_names", LogicalType::BOOLEAN)
}

/// `XLSXReplacementScan`: a table named like a file that ends in ".xlsx" is `read_xlsx` of that file.
fn replacement_scan(name: &str) -> Option<Result<Replacement>> {
    if !name.to_lowercase().ends_with(".xlsx") {
        return None;
    }
    Some(Ok(Replacement {
        function: "read_xlsx".to_string(),
        parameters: vec![Value::varchar(name)],
    }))
}

/// `LoadInternal`: `read_xlsx`, the copy function "xlsx" (COPY TO a workbook, COPY FROM with `read_xlsx`), the
/// replacement scan of ".xlsx" files, and `text` and `excel_text`.
pub fn init(ext: &mut Extension) -> Result<()> {
    ext.table(read_xlsx_function())?;
    ext.copy(Copy::new("xlsx").to(copy::WriteXlsx).from(read_xlsx_function()))?;
    for function in text::functions() {
        ext.scalar(function)?;
    }
    ext.replacement_scan(replacement_scan)
}

/// The entry point of the extension linked into PintailDB, which registers it as a loaded one does.
pub fn entry() -> pintaildb_extension::abi::ExtensionInitFn {
    pintaildb_extension::static_extension!(name: "excel", version: env!("CARGO_PKG_VERSION"), init: init)
}
