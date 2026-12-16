// Ported from pintaildb-excel src/excel/xlsx/copy_xlsx.cpp and src/excel/include/xlsx/xlsx_writer.hpp @ 253b166:
// COPY ... TO 'file.xlsx' (the copy function "xlsx"), which writes one sheet of inline strings and numbers.

use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::Vector;
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_extension::{Chunk, Column, CopyTo, CopyToBindInput, CopyToBound, CopyToSink, cast, cast_value};

use crate::append::{Appender, StyleIndices};
use crate::parts::{CellPos, MAX_CELL_ROWS};

fn binder_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Binder, message)
}

const ENCODING_FRAGMENT: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n";

// the style indices of the cells of each type in the cellXfs of `STYLES_XML` (date, timestamp without
// milliseconds, time, timestamp, boolean); an appended sheet has those of its workbook
const OWN_STYLES: StyleIndices = [1, 2, 3, 4, 5];
const STYLE_DATE: usize = 0;
const STYLE_TIMESTAMP_NO_MS: usize = 1;
const STYLE_TIME: usize = 2;
const STYLE_TIMESTAMP: usize = 3;
const STYLE_BOOLEAN: usize = 4;

const WORKSHEET_XML_START: &str = r#"
	<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
	           xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
	           xmlns:mx="http://schemas.microsoft.com/office/mac/excel/2008/main"
	           xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006"
	           xmlns:mv="urn:schemas-microsoft-com:mac:vml"
	           xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main"
	           xmlns:x15="http://schemas.microsoft.com/office/spreadsheetml/2010/11/main"
	           xmlns:x14ac="http://schemas.microsoft.com/office/spreadsheetml/2009/9/ac"
	           xmlns:xm="http://schemas.microsoft.com/office/excel/2006/main">
	<sheetData>
	"#;

const WORKSHEET_XML_END: &str = "</sheetData></worksheet>";

// the number formats of the styles:
// 0 | 164: GENERAL (default), 1 | 165: DD/MM/YY (date), 2 | 166: DD/MM/YYYY HH:MM:SS (timestamp),
// 3 | 167: HH:MM:SS (time), 4 | 168: DD/MM/YYYY HH:MM:SS.000 (timestamp with milliseconds), 5 | 169: TRUE/FALSE
const STYLES_XML: &str = r#"
	<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
		<numFmts count="6">
		    <numFmt formatCode="General" numFmtId="164"/>
		    <numFmt formatCode="dd/mm/yy" numFmtId="165"/>
		    <numFmt formatCode="dd/mm/yyyy\ hh:mm:ss" numFmtId="166"/>
		    <numFmt formatCode="hh:mm:ss" numFmtId="167"/>
			<numFmt formatCode="dd/mm/yyyy\ hh:mm:ss.000" numFmtId="168"/>
			<numFmt formatCode="&quot;TRUE&quot;;&quot;TRUE&quot;;&quot;FALSE&quot;" numFmtId="169"/>
		</numFmts>
		<fonts count="1">
			<font>
				<name val="Arial"/>
				<family val="2"/>
				<sz val="12"/>
			</font>
		</fonts>
		<fills count="1">
			<fill>
				<patternFill patternType="none"/>
			</fill>
		</fills>
		<borders count="1">
			<border diagonalDown="false" diagonalUp="false">
				<left/>
				<right/>
				<top/>
				<bottom/>
				<diagonal/>
			</border>
		</borders>
		<cellStyleXfs count="1">
			<xf numFmtId="164"></xf>
		</cellStyleXfs>
		<cellXfs count="6">
			<xf numFmtId="164" xfId="0"/>
			<xf numFmtId="165" xfId="0"/>
			<xf numFmtId="166" xfId="0"/>
			<xf numFmtId="167" xfId="0"/>
			<xf numFmtId="168" xfId="0"/>
			<xf numFmtId="169" xfId="0"/>
		</cellXfs>
		<cellStyles count="1">
			<cellStyle builtinId="0" customBuiltin="false" name="Normal" xfId="0"/>
		</cellStyles>
	</styleSheet>
	"#;

const CONTENT_TYPES_XML_START: &str = concat!(
    r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">"#,
    r#"<Default Extension="xml" ContentType="application/xml"/>"#,
    r#"<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>"#,
    r#"<Override PartName="/docProps/core.xml" ContentType="application/vnd.openxmlformats-package.core-properties+xml"/>"#,
    r#"<Override PartName="/docProps/app.xml" ContentType="application/vnd.openxmlformats-officedocument.extended-properties+xml"/>"#,
    r#"<Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>"#,
    r#"<Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>"#,
    r#"<Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/>"#,
);

const APP_PROPS_XML: &str = concat!(
    r#"<Properties xmlns="http://schemas.openxmlformats.org/officeDocument/2006/extended-properties" xmlns:vt="http://schemas.openxmlformats.org/officeDocument/2006/docPropsVTypes">"#,
    r#"<Application>PintailDB</Application>"#,
    r#"<TotalTime>0</TotalTime>"#,
    r#"</Properties>"#,
);

const CORE_PROPS_XML: &str = concat!(
    r#"<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:dcmitype="http://purl.org/dc/dcmitype/" xmlns:dcterms="http://purl.org/dc/terms/" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">"#,
    r#"<dcterms:created xsi:type="dcterms:W3CDTF">2024-11-15T13:37:00.00Z</dcterms:created>"#,
    r#"<dc:creator>PintailDB</dc:creator>"#,
    r#"<cp:lastModifiedBy>PintailDB</cp:lastModifiedBy>"#,
    r#"<dcterms:modified xsi:type="dcterms:W3CDTF">2024-11-15T13:37:00.00Z</dcterms:modified>"#,
    r#"<cp:revision>1</cp:revision>"#,
    r#"</cp:coreProperties>"#,
);

const WORKBOOK_REL_XML_START: &str = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/>"#;

const WORKBOOK_XML_START: &str = r#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:mx="http://schemas.microsoft.com/office/mac/excel/2008/main" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" xmlns:mv="urn:schemas-microsoft-com:mac:vml" xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main" xmlns:x15="http://schemas.microsoft.com/office/spreadsheetml/2010/11/main" xmlns:x14ac="http://schemas.microsoft.com/office/spreadsheetml/2009/9/ac" xmlns:xm="http://schemas.microsoft.com/office/excel/2006/main"><workbookPr/><sheets>"#;

const SHARED_STRINGS_XML: &str =
    r#"<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="0" uniqueCount="0"/>"#;

const ROOT_RELS: &str = concat!(
    r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
    r#"<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>"#,
    r#"<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties" Target="docProps/core.xml"/>"#,
    r#"<Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/extended-properties" Target="docProps/app.xml"/>"#,
    r#"</Relationships>"#,
);

/// `EscapeXMLString`, appended to `out`.
pub(crate) fn escape_xml_into(text: &[u8], out: &mut Vec<u8>) {
    for &c in text {
        match c {
            0 => {}
            b'&' => out.extend_from_slice(b"&amp;"),
            b'<' => out.extend_from_slice(b"&lt;"),
            b'>' => out.extend_from_slice(b"&gt;"),
            b'"' => out.extend_from_slice(b"&quot;"),
            b'\'' => out.extend_from_slice(b"&apos;"),
            _ => out.push(c),
        }
    }
}

// ------------------------------------------------------------------------------------------------------------------
// Bind
// ------------------------------------------------------------------------------------------------------------------

/// `WriteXLSXData`
struct WriteData {
    names: Vec<String>,
    types: Vec<LogicalType>,
    sheet_name: String,
    sheet_row_limit: u64,
    header: bool,
    mode: Mode,
}

/// The MODE option: a new workbook, a sheet added to the workbook there, or one of its sheets rewritten.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Create,
    Append,
    Replace,
}

/// The single value of an option, if it has exactly one that is not NULL.
fn single(values: &[Value]) -> Option<&Value> {
    match values {
        [value] if !value.is_null() => Some(value),
        _ => None,
    }
}

/// `ParseCopyToOptions`
fn parse_copy_to_options(options: &[(String, Vec<Value>)]) -> Result<(bool, String, u64, Mode)> {
    let mut mode = Mode::Create;
    let mut header = false;
    let mut sheet = "Sheet1".to_string();
    let mut sheet_row_limit = MAX_CELL_ROWS;
    for (name, values) in options {
        match name.to_lowercase().as_str() {
            "header" => {
                let error = || binder_error("Header option must be a single boolean value");
                let value = single(values).ok_or_else(error)?;
                let value = cast_value(value, &LogicalType::BOOLEAN).map_err(|_| error())?;
                header = matches!(value.data(), ValueData::Bool(true));
            }
            "sheet" => {
                let error = || binder_error("Sheet name option must be a single string value");
                let value = single(values).ok_or_else(error)?;
                match value.data() {
                    ValueData::Bytes(bytes) if value.logical_type().id() == LogicalTypeId::Varchar => {
                        sheet = String::from_utf8_lossy(bytes).into_owned();
                    }
                    _ => return Err(error()),
                }
            }
            "sheet_row_limit" => {
                let error = || binder_error("Sheet row limit option must be a single integer value");
                let value = single(values).ok_or_else(error)?;
                let value = cast_value(value, &LogicalType::INTEGER).map_err(|_| error())?;
                let limit = value.as_i128().ok_or_else(error)?;
                // `idx_t` of an INTEGER: a negative limit wraps to a huge one
                sheet_row_limit = i64::try_from(limit).map_or(u64::MAX, |l| l as u64);
            }
            "mode" => {
                let error = || binder_error("MODE option must be a string ('create', 'append', or 'replace')");
                let value = single(values).ok_or_else(error)?;
                let text = match value.data() {
                    ValueData::Bytes(bytes) if value.logical_type().id() == LogicalTypeId::Varchar => {
                        String::from_utf8_lossy(bytes).to_lowercase()
                    }
                    _ => return Err(error()),
                };
                mode = match text.as_str() {
                    "create" => Mode::Create,
                    "append" => Mode::Append,
                    "replace" => Mode::Replace,
                    _ => {
                        return Err(binder_error(format!(
                            "Invalid MODE '{text}' (expected 'create', 'append', or 'replace')"
                        )));
                    }
                };
            }
            // the options of other copy functions are ignored, as the extension does
            _ => {}
        }
    }
    Ok((header, sheet, sheet_row_limit, mode))
}

/// The copy function "xlsx" (`WriteXLSX`).
pub struct WriteXlsx;

impl CopyTo for WriteXlsx {
    fn bind(&self, input: &CopyToBindInput) -> Result<Box<dyn CopyToBound>> {
        let (header, sheet_name, sheet_row_limit, mode) = parse_copy_to_options(&input.options)?;
        Ok(Box::new(WriteData {
            names: input.names.clone(),
            types: input.types.clone(),
            sheet_name,
            sheet_row_limit,
            header,
            mode,
        }))
    }
}

// ------------------------------------------------------------------------------------------------------------------
// The writer
// ------------------------------------------------------------------------------------------------------------------

/// How a column's cells are written (the switch of `Sink`).
#[derive(Clone, Copy)]
enum CellKind {
    Number,
    Boolean,
    Date,
    Time,
    Timestamp,
    TimestampNoMilliseconds,
    InlineString,
}

impl CellKind {
    fn of(ty: &LogicalType) -> Self {
        use LogicalTypeId as L;
        match ty.id() {
            L::Boolean => Self::Boolean,
            L::Date => Self::Date,
            L::Time | L::TimeTz => Self::Time,
            L::TimestampTz | L::TimestampMs | L::TimestampNs | L::Timestamp => Self::Timestamp,
            L::TimestampSec => Self::TimestampNoMilliseconds,
            L::TinyInt
            | L::SmallInt
            | L::Integer
            | L::BigInt
            | L::HugeInt
            | L::Float
            | L::Double
            | L::Decimal
            | L::UTinyInt
            | L::USmallInt
            | L::UInteger
            | L::UBigInt
            | L::UHugeInt => Self::Number,
            _ => Self::InlineString,
        }
    }
}

/// `XLXSWriter` with the state of a COPY (`GlobalWriteXLSXData`).
struct Writer {
    zip: Option<crate::zip_write::ZipWriter>,
    types: Vec<LogicalType>,
    kinds: Vec<CellKind>,
    /// "A", "B", ... of each column
    column_letters: Vec<String>,
    sheet_name: String,
    sheet_row_limit: u64,
    row_idx: u64,
    buffer: Vec<u8>,
    styles: StyleIndices,
    /// MODE 'append' or 'replace' of a workbook that is there
    appender: Option<Appender>,
}

impl Drop for Writer {
    fn drop(&mut self) {
        // a COPY that failed leaves no half-written archive beside the workbook
        if let (Some(appender), Some(_)) = (&self.appender, &self.zip) {
            appender.abandon();
        }
    }
}

impl CopyToBound for WriteData {
    /// `InitGlobal`: the archive, the sheet begun, and its header.
    fn init(&self, path: &str) -> Result<Box<dyn CopyToSink>> {
        let rebuild = self.mode != Mode::Create;
        // the archive is rebuilt beside the workbook and moved in its place, which a remote file system cannot do
        if rebuild && pintaildb_common::file_system::is_remote(path) {
            return Err(Error::not_implemented(format!(
                "XLSX MODE '{}' is only supported for local files; '{path}' is on a remote filesystem. Write the \
                 workbook to a local path and upload it instead.",
                if self.mode == Mode::Replace {
                    "replace"
                } else {
                    "append"
                }
            )));
        }
        let (mut zip, appender) = if rebuild && std::path::Path::new(path).is_file() {
            let (appender, zip) = Appender::begin(path, &self.sheet_name, self.mode == Mode::Replace)?;
            (zip, Some(appender))
        } else {
            let mut zip = crate::zip_write::ZipWriter::create(path)?;
            zip.add_directory("xl/")?;
            zip.add_directory("xl/worksheets/")?;
            (zip, None)
        };
        let styles = appender.as_ref().map_or(OWN_STYLES, |appender| appender.styles);
        let sheet_path = appender
            .as_ref()
            .map_or("xl/worksheets/sheet1.xml", |appender| appender.sheet_path.as_str())
            .to_string();
        zip.begin_file(&sheet_path)?;
        zip.write(ENCODING_FRAGMENT.as_bytes())?;
        zip.write(WORKSHEET_XML_START.as_bytes())?;
        let mut writer = Writer {
            zip: Some(zip),
            types: self.types.clone(),
            kinds: self.types.iter().map(CellKind::of).collect(),
            column_letters: (1..=self.types.len() as u64)
                .map(|col| CellPos::new(1, col).column_name())
                .collect(),
            sheet_name: self.sheet_name.clone(),
            sheet_row_limit: self.sheet_row_limit,
            row_idx: 0,
            buffer: Vec::with_capacity(1 << 16),
            styles,
            appender,
        };
        if self.header {
            writer.begin_row();
            for (col, name) in self.names.iter().enumerate() {
                writer.inline_string_cell(col, name.as_bytes());
            }
            writer.end_row()?;
            writer.flush()?;
        }
        Ok(Box::new(writer))
    }
}

impl Writer {
    fn zip(&mut self) -> &mut crate::zip_write::ZipWriter {
        self.zip.as_mut().expect("the writer is not finished")
    }

    fn flush(&mut self) -> Result<()> {
        let buffer = std::mem::take(&mut self.buffer);
        self.zip().write(&buffer)?;
        self.buffer = buffer;
        self.buffer.clear();
        Ok(())
    }

    /// `<c r="B3"`
    fn cell_start(&mut self, col: usize) {
        self.buffer.extend_from_slice(b"<c r=\"");
        self.buffer.extend_from_slice(self.column_letters[col].as_bytes());
        self.buffer.extend_from_slice((self.row_idx + 1).to_string().as_bytes());
        self.buffer.push(b'"');
    }

    /// `WriteNumberCell` and those of a style: the value as a number
    fn number_cell(&mut self, col: usize, style: Option<(&str, usize)>, value: &[u8]) {
        self.cell_start(col);
        if let Some((ty, style)) = style {
            let style = self.styles[style];
            self.buffer.extend_from_slice(ty.as_bytes());
            self.buffer.extend_from_slice(format!(" s=\"{style}\"").as_bytes());
        }
        self.buffer.extend_from_slice(b"><v>");
        self.buffer.extend_from_slice(value);
        self.buffer.extend_from_slice(b"</v></c>");
    }

    /// `WriteInlineStringCell`
    fn inline_string_cell(&mut self, col: usize, value: &[u8]) {
        self.cell_start(col);
        self.buffer.extend_from_slice(b" t=\"inlineStr\"><is><t>");
        escape_xml_into(value, &mut self.buffer);
        self.buffer.extend_from_slice(b"</t></is></c>");
    }

    fn begin_row(&mut self) {
        self.buffer.extend_from_slice(b"<row r=\"");
        self.buffer.extend_from_slice((self.row_idx + 1).to_string().as_bytes());
        self.buffer.extend_from_slice(b"\">");
    }

    fn end_row(&mut self) -> Result<()> {
        self.buffer.extend_from_slice(b"</row>");
        self.row_idx += 1;
        if self.row_idx > self.sheet_row_limit {
            let limit = self.sheet_row_limit;
            return Err(Error::new(
                ErrorKind::InvalidInput,
                if limit >= MAX_CELL_ROWS {
                    format!(
                        "XLSX: Sheet row limit of '{limit}' rows exceeded!\n * XLSX files and compatible \
                         applications generally have a limit of '{MAX_CELL_ROWS}' rows\n * You can export larger \
                         sheets at your own risk by setting the 'sheet_row_limit' parameter to a higher value"
                    )
                } else {
                    format!("XLSX: Sheet row limit of '{limit}' rows exceeded!")
                },
            ));
        }
        Ok(())
    }

    /// The column `col` of `chunk` as the text of its cells (the conversion expressions of `InitGlobal`): dates,
    /// times and timestamps as Excel serial numbers, booleans as 1 and 0, everything else cast to VARCHAR.
    fn column_text(&self, column: &Column<'_>, col: usize, count: usize) -> Result<Vector> {
        use LogicalTypeId as L;
        let ty = &self.types[col];
        // cast by the host, strictly: a value that does not cast is an error
        let cast = |source: &Column<'_>, to: &LogicalType| -> Result<Vector> {
            cast(source, count, to, false)?.column()?.to_vector(count)
        };
        let serials = |source: &Vector, convert: &dyn Fn(i64) -> f64| -> Vector {
            let mut doubles = Vector::new(LogicalType::DOUBLE, count.max(1));
            let data = source.data::<i64>();
            let out = doubles.data_mut::<f64>();
            for row in 0..count {
                out[row] = convert(data[row]);
            }
            for row in 0..count {
                if !source.is_valid(row) {
                    doubles.set_null(row, true);
                }
            }
            doubles
        };
        let numbers = match ty.id() {
            L::Timestamp | L::TimestampTz | L::TimestampSec | L::TimestampMs | L::TimestampNs => {
                let timestamps = if ty.id() == L::Timestamp {
                    column.to_vector(count)?
                } else {
                    cast(column, &LogicalType::TIMESTAMP)?
                };
                // `TimestampToExcelNumberFunction`
                serials(&timestamps, &|micros| micros as f64 / 1_000_000.0 / 86400.0 + 25569.0)
            }
            L::Time | L::TimeTz => {
                let times = if ty.id() == L::Time {
                    column.to_vector(count)?
                } else {
                    cast(column, &LogicalType::TIME)?
                };
                // `TimeToExcelNumberFunction`: 1.0 is a full day
                serials(&times, &|micros| micros as f64 / 86_400_000_000.0)
            }
            L::Date => {
                let dates = column.to_vector(count)?;
                let mut doubles = Vector::new(LogicalType::DOUBLE, count.max(1));
                let data = dates.data::<i32>();
                let out = doubles.data_mut::<f64>();
                for row in 0..count {
                    // `DateToExcelNumberFunction`: whole days
                    out[row] = f64::from(data[row]) + 25569.0;
                }
                for row in 0..count {
                    if !dates.is_valid(row) {
                        doubles.set_null(row, true);
                    }
                }
                doubles
            }
            L::Boolean => {
                let integers = pintaildb_extension::cast(column, count, &LogicalType::INTEGER, false)?;
                return cast(&integers.column()?, &LogicalType::VARCHAR);
            }
            _ => return cast(column, &LogicalType::VARCHAR),
        };
        pintaildb_extension::cast_vector(&numbers, count, &LogicalType::VARCHAR, false)
    }
}

impl CopyToSink for Writer {
    /// `Sink`: the rows of `chunk`, as XML.
    fn sink(&mut self, chunk: &Chunk<'_>) -> Result<()> {
        let count = chunk.len();
        let texts: Vec<Vector> = (0..chunk.column_count())
            .map(|col| self.column_text(chunk.column(col), col, count))
            .collect::<Result<_>>()?;
        for row in 0..count {
            self.begin_row();
            for (col, text) in texts.iter().enumerate() {
                let Some(value) = text.str_at(row).filter(|_| text.is_valid(row)) else {
                    // `WriteEmptyCell`: no cell
                    continue;
                };
                match self.kinds[col] {
                    CellKind::Number => self.number_cell(col, None, value),
                    CellKind::Boolean => self.number_cell(col, Some((" t=\"b\"", STYLE_BOOLEAN)), value),
                    CellKind::Date => self.number_cell(col, Some(("", STYLE_DATE)), value),
                    CellKind::Time => self.number_cell(col, Some(("", STYLE_TIME)), value),
                    CellKind::Timestamp => self.number_cell(col, Some(("", STYLE_TIMESTAMP)), value),
                    CellKind::TimestampNoMilliseconds => {
                        self.number_cell(col, Some(("", STYLE_TIMESTAMP_NO_MS)), value)
                    }
                    CellKind::InlineString => self.inline_string_cell(col, value),
                }
            }
            self.end_row()?;
            if self.buffer.len() >= 1 << 16 {
                self.flush()?;
            }
        }
        self.flush()
    }

    /// `Finalize`: the sheet ended, and the other parts of the workbook.
    fn finalize(&mut self) -> Result<()> {
        self.flush()?;
        let mut sheet_name = Vec::new();
        escape_xml_into(self.sheet_name.as_bytes(), &mut sheet_name);
        let sheet_name = String::from_utf8_lossy(&sheet_name).into_owned();
        let Some(mut zip) = self.zip.take() else {
            return Ok(());
        };
        zip.write(WORKSHEET_XML_END.as_bytes())?;
        zip.end_file()?;
        if let Some(appender) = self.appender.take() {
            return appender.finish(zip);
        }
        let file = |zip: &mut crate::zip_write::ZipWriter, name: &str, parts: &[&str]| -> Result<()> {
            zip.begin_file(name)?;
            zip.write(ENCODING_FRAGMENT.as_bytes())?;
            for part in parts {
                zip.write(part.as_bytes())?;
            }
            zip.end_file()
        };
        // `Finish`
        let sheet_type = r#"<Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>"#;
        file(
            &mut zip,
            "[Content_Types].xml",
            &[CONTENT_TYPES_XML_START, sheet_type, "</Types>"],
        )?;
        zip.add_directory("_rels/")?;
        file(&mut zip, "_rels/.rels", &[ROOT_RELS])?;
        let sheet = format!(r#"<sheet name="{sheet_name}" state="visible" sheetId="1" r:id="rId3"/>"#);
        file(
            &mut zip,
            "xl/workbook.xml",
            &[
                WORKBOOK_XML_START,
                &sheet,
                "</sheets><definedNames/><calcPr/></workbook>",
            ],
        )?;
        zip.add_directory("xl/_rels/")?;
        let rel = r#"<Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>"#;
        file(
            &mut zip,
            "xl/_rels/workbook.xml.rels",
            &[WORKBOOK_REL_XML_START, rel, "</Relationships>"],
        )?;
        file(&mut zip, "xl/styles.xml", &[STYLES_XML])?;
        file(&mut zip, "xl/sharedStrings.xml", &[SHARED_STRINGS_XML])?;
        zip.add_directory("docProps/")?;
        file(&mut zip, "docProps/app.xml", &[APP_PROPS_XML])?;
        file(&mut zip, "docProps/core.xml", &[CORE_PROPS_XML])?;
        zip.finalize()
    }
}
