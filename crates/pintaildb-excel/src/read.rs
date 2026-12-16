// Ported from pintaildb-excel src/excel/xlsx/read_xlsx.cpp and the `SheetParser` of
// src/excel/include/xlsx/parsers/worksheet_parser.hpp @ 253b166: the table function read_xlsx.

use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::Vector;
use pintaildb_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
use pintaildb_extension::{
    ChunkMut, TableBindInput, TableBinding, TableFunction, TableRun, TableScan, cast_value, cast_vector,
};
use std::collections::HashMap;
use unicode_normalization::UnicodeNormalization;

use crate::parsers::{StringTable, cell_styles, leading_integer, relations, search_shared_strings, workbook_sheets};
use crate::parts::{Cell, CellPos, CellRange, CellType, MAX_CELL_COLS, StyleSheet};
use crate::sheet::{HeaderMode, SheetEvent, SheetEvents, sniff_header, sniff_range};
use crate::xml::XmlReader;
use crate::zip::ZipArchive;

fn binder_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Binder, message)
}

fn invalid_input(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

// ------------------------------------------------------------------------------------------------------------------
// Names
// ------------------------------------------------------------------------------------------------------------------

/// Unicode's space separators (category Zs), which `TrimWhitespace` trims.
fn is_space_separator(c: char) -> bool {
    matches!(
        c,
        '\u{0020}' | '\u{00A0}' | '\u{1680}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}'
    )
}

/// `TrimWhitespace`
fn trim_whitespace(name: &str) -> &str {
    name.trim_matches(is_space_separator)
}

/// `NormalizeColumnName`: ASCII letters, digits and underscores, in lower case, with runs of spaces one underscore.
fn normalize_column_name(name: &str) -> String {
    let ascii: String = name
        .nfkd()
        .filter_map(|c| match c {
            '_' | '0'..='9' | 'A'..='Z' | 'a'..='z' => Some(c),
            ' ' | '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' => Some(' '),
            _ => None,
        })
        .collect();
    let mut cleaned = String::with_capacity(ascii.len());
    let mut in_whitespace = false;
    for c in trim_whitespace(&ascii).chars() {
        if c == ' ' {
            if !in_whitespace {
                cleaned.push('_');
                in_whitespace = true;
            }
        } else {
            cleaned.push(c);
            in_whitespace = false;
        }
    }
    if cleaned.is_empty() {
        return "_".to_string();
    }
    let cleaned = cleaned.to_lowercase();
    use pintaildb_extension::abi::keyword as category;
    let keyword = pintaildb_extension::keyword_categories(&cleaned);
    let reserved_or_function = keyword & category::RESERVED != 0
        || (keyword & category::TYPE_FUNC != 0 && keyword & category::UNRESERVED == 0);
    if reserved_or_function || cleaned.starts_with(|c: char| c.is_ascii_digit()) {
        format!("_{cleaned}")
    } else {
        cleaned
    }
}

/// `QueryResult::DeduplicateColumns`: a name that is there already gets `_1`, `_2`, ...
fn deduplicate_columns(names: &mut [String]) {
    let mut seen: HashMap<String, usize> = HashMap::new();
    for name in names.iter_mut() {
        let key = name.to_lowercase();
        match seen.get(&key).copied() {
            None => {
                seen.insert(key, 1);
            }
            Some(mut count) => {
                let mut candidate = format!("{name}_{count}");
                while seen.contains_key(&candidate.to_lowercase()) {
                    count += 1;
                    candidate = format!("{name}_{count}");
                }
                seen.insert(key, count);
                seen.insert(candidate.to_lowercase(), 1);
                *name = candidate;
            }
        }
    }
}

/// `EscapeXMLString`
fn escape_xml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\0' => {}
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// `XLSXUnescapeXMLEntities`: the five entities of XML; anything else is kept as it is.
fn unescape_xml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let entity = rest.find(';').map(|semi| &rest[..=semi]);
        let replacement = match entity {
            Some("&lt;") => Some('<'),
            Some("&gt;") => Some('>'),
            Some("&amp;") => Some('&'),
            Some("&quot;") => Some('"'),
            Some("&apos;") => Some('\''),
            _ => None,
        };
        match (replacement, entity) {
            (Some(c), Some(entity)) => {
                out.push(c);
                rest = &rest[entity.len()..];
            }
            _ => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

// ------------------------------------------------------------------------------------------------------------------
// Options and bind
// ------------------------------------------------------------------------------------------------------------------

/// `XLSXReadOptions`
#[derive(Debug, Clone)]
struct ReadOptions {
    /// escaped for XML, as the extension keeps it
    sheet: String,
    header_mode: HeaderMode,
    all_varchar: bool,
    ignore_errors: bool,
    stop_at_empty: bool,
    has_explicit_range: bool,
    normalize_names: bool,
    default_cell_type: CellType,
    range: CellRange,
}

impl Default for ReadOptions {
    fn default() -> Self {
        Self {
            sheet: String::new(),
            header_mode: HeaderMode::Maybe,
            all_varchar: false,
            ignore_errors: false,
            stop_at_empty: true,
            has_explicit_range: false,
            normalize_names: false,
            default_cell_type: CellType::Number,
            range: CellRange::default(),
        }
    }
}

fn bool_value(value: &Value) -> bool {
    matches!(value.data(), ValueData::Bool(true))
}

fn string_value(value: &Value) -> String {
    match value.data() {
        ValueData::Bytes(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        _ => String::new(),
    }
}

/// `ReadXLSX::ParseOptions`
fn parse_options(named: &[(String, Value)]) -> Result<ReadOptions> {
    let mut options = ReadOptions::default();
    let get = |name: &str| named.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v);
    if let Some(sheet) = get("sheet") {
        // user-supplied strings are escaped to be searched for in the XML
        options.sheet = escape_xml(&string_value(sheet));
    }
    if let Some(header) = get("header") {
        options.header_mode = if bool_value(header) {
            HeaderMode::Force
        } else {
            HeaderMode::Never
        };
    }
    if let Some(value) = get("all_varchar") {
        options.all_varchar = bool_value(value);
    }
    if let Some(value) = get("ignore_errors") {
        options.ignore_errors = bool_value(value);
    }
    if let Some(value) = get("normalize_names") {
        options.normalize_names = bool_value(value);
    }
    if let Some(value) = get("range") {
        let text = string_value(value);
        let invalid = || binder_error(format!("Invalid range '{text}' specified"));
        let mut range = CellRange::default();
        if range.try_parse(text.as_bytes()).is_none() || !range.is_valid() {
            return Err(invalid());
        }
        // more rows than the maximum are allowed, more columns are not
        if range.width() > MAX_CELL_COLS {
            return Err(invalid());
        }
        // the last cell is in the range
        range.end.col += 1;
        range.end.row += 1;
        options.range = range;
        options.has_explicit_range = true;
        // with a range, empty rows are read by default
        options.stop_at_empty = false;
    }
    if let Some(value) = get("stop_at_empty") {
        options.stop_at_empty = bool_value(value);
    }
    if let Some(value) = get("empty_as_varchar") {
        options.default_cell_type = if bool_value(value) {
            CellType::InlineString
        } else {
            CellType::Number
        };
    }
    Ok(options)
}

/// The XML of the part `name` of the archive, if it has that part.
fn open_xml(archive: &ZipArchive, name: &str) -> Result<Option<XmlReader>> {
    Ok(archive.open_entry(name)?.map(XmlReader::new))
}

/// `XLSXReadData`: a bound call.
struct ReadData {
    file_path: String,
    sheet_path: String,
    options: ReadOptions,
    return_types: Vec<LogicalType>,
    source_types: Vec<CellType>,
}

/// `ParseXLSXFileMeta`: the path in the archive of the sheet to read.
fn resolve_sheet_path(archive: &ZipArchive, options: &mut ReadOptions, file_path: &str) -> Result<String> {
    if archive.open_entry("[Content_Types].xml")?.is_none() {
        return Err(binder_error("No [Content_Types].xml found in xlsx file"));
    }
    let Some(mut workbook) = open_xml(archive, "xl/workbook.xml")? else {
        return Err(binder_error("No xl/workbook.xml found in xlsx file"));
    };
    let sheets = workbook_sheets(&mut workbook)?;
    let Some(mut rels) = open_xml(archive, "xl/_rels/workbook.xml.rels")? else {
        return Err(binder_error("No xl/_rels/workbook.xml.rels found in xlsx file"));
    };
    let relations = relations(&mut rels)?;

    let sheet_paths: HashMap<&str, &str> = relations
        .iter()
        .filter(|rel| rel.ty.ends_with("/worksheet"))
        .map(|rel| (rel.id.as_str(), rel.target.as_str()))
        .collect();
    let mut candidates: Vec<(String, String)> = Vec::new();
    let mut primary_sheet = None;
    for (name, id) in &sheets {
        let Some(target) = sheet_paths.get(id.as_str()) else {
            continue;
        };
        // every path absolute in the archive
        let path = match target.strip_prefix("/xl/") {
            Some(_) => target[1..].to_string(),
            None => format!("xl/{target}"),
        };
        let key = unescape_xml(name);
        match candidates.iter_mut().find(|(n, _)| *n == key) {
            Some(slot) => slot.1 = path,
            None => candidates.push((key, path)),
        }
        primary_sheet.get_or_insert_with(|| name.clone());
    }
    let Some(primary_sheet) = primary_sheet else {
        return Err(binder_error("No sheets found in xlsx file (is the file corrupt?)"));
    };
    if options.sheet.is_empty() {
        options.sheet = primary_sheet;
    }
    let wanted = unescape_xml(&options.sheet);
    match candidates.iter().find(|(name, _)| *name == wanted) {
        Some((_, path)) => Ok(path.clone()),
        None => {
            let names: Vec<String> = candidates.into_iter().map(|(name, _)| name).collect();
            Err(binder_error(format!(
                "Sheet \"{}\" not found in xlsx file \"{file_path}\"{}",
                options.sheet,
                pintaildb_common::string_util::candidates_error_message(&names, &options.sheet, "Did you mean")
            )))
        }
    }
}

/// `ResolveColumnNames`: the shared strings of the header, looked up.
fn resolve_column_names(archive: &ZipArchive, header: &mut [Cell]) -> Result<()> {
    let ids: Vec<usize> = header
        .iter()
        .filter(|cell| cell.ty == CellType::SharedString)
        .map(|cell| usize::try_from(leading_integer(cell.data.as_bytes())).unwrap_or(usize::MAX))
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let Some(mut xml) = open_xml(archive, "xl/sharedStrings.xml")? else {
        return Err(binder_error("No shared strings found in xlsx file"));
    };
    let strings = search_shared_strings(&mut xml, &ids)?;
    for cell in header.iter_mut().filter(|cell| cell.ty == CellType::SharedString) {
        let id = usize::try_from(leading_integer(cell.data.as_bytes())).unwrap_or(usize::MAX);
        cell.data = strings
            .get(&id)
            .cloned()
            .ok_or_else(|| invalid_input(format!("XLSX: shared string {id} not found")))?;
    }
    Ok(())
}

/// `Bind`
pub(crate) fn bind(input: &TableBindInput) -> Result<TableBinding> {
    let path = input.parameters.first().map(string_value).unwrap_or_default();
    // globbed so that a remote file system is found; only the first file is read
    let files = pintaildb_extension::glob(&path)?;
    let Some(file_path) = files.into_iter().next() else {
        return Err(Error::new(
            ErrorKind::Io,
            format!("Cannot open file \"{path}\": No such file or directory"),
        ));
    };
    let archive = ZipArchive::open(&file_path)?;
    let mut options = parse_options(&input.named_parameters)?;

    // `ResolveSheet`
    let sheet_path = resolve_sheet_path(&archive, &mut options, &file_path)?;
    let styles = match open_xml(&archive, "xl/styles.xml")? {
        Some(mut xml) => StyleSheet {
            formats: cell_styles(&mut xml)?,
        },
        None => StyleSheet::default(),
    };
    let open_sheet = || -> Result<SheetEvents> {
        match open_xml(&archive, &sheet_path)? {
            Some(xml) => Ok(SheetEvents::new(xml)),
            None => Err(binder_error(format!("Sheet '{sheet_path}' not found in xlsx file"))),
        }
    };
    if !options.has_explicit_range {
        options.range = sniff_range(&mut open_sheet()?)?;
    }
    let sniffed = sniff_header(
        &mut open_sheet()?,
        options.range,
        options.header_mode,
        options.has_explicit_range,
        options.default_cell_type,
    )?;
    options.range = sniffed.range;
    let mut header_cells = sniffed.header_cells;
    let mut column_cells = sniffed.column_cells;
    if column_cells.is_empty() {
        if header_cells.is_empty() {
            if !options.has_explicit_range {
                return Err(binder_error("No rows found in xlsx file"));
            }
            // the columns of the range, by name
            for col in options.range.beg.col..options.range.end.col {
                let pos = CellPos::new(options.range.beg.row, col);
                header_cells.push(Cell::new(options.default_cell_type, pos, pos.to_string(), 0));
            }
        }
        // a header and no data: a row of empty cells gives the types
        for cell in &header_cells {
            column_cells.push(Cell::new(options.default_cell_type, cell.pos, String::new(), 0));
        }
    }
    resolve_column_names(&archive, &mut header_cells)?;

    let mut names: Vec<String> = header_cells
        .iter()
        .map(|cell| {
            if options.normalize_names {
                normalize_column_name(&cell.data)
            } else {
                trim_whitespace(&cell.data).to_string()
            }
        })
        .collect();
    deduplicate_columns(&mut names);
    let mut return_types = Vec::with_capacity(column_cells.len());
    let mut source_types = Vec::with_capacity(column_cells.len());
    for cell in &column_cells {
        return_types.push(cell.column_type(options.all_varchar, &styles)?);
        source_types.push(cell.ty);
    }
    // `CopyFromBind`: the table's columns, which the cells are cast to
    if !input.expected_types.is_empty() {
        if input.expected_types.len() != return_types.len() {
            let columns = |names: &[String], types: &[LogicalType]| {
                names
                    .iter()
                    .zip(types)
                    .map(|(name, ty)| format!("{name} {ty}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            return Err(Error::new(
                ErrorKind::Conversion,
                format!(
                    "Failed to read file(s) \"{file_path}\" - column count mismatch: expected {} columns but found \
                     {}\nTable schema: {}\nXLSX schema: {}\n\nPossible solutions:\n* Manually specify which \
                     columns to insert using \"INSERT INTO tbl SELECT ... FROM read_xlsx(...)\"\n* Provide an \
                     explicit range option with the same width as the table schema using e.g.\"COPY tbl FROM ... \
                     (FORMAT 'xlsx', range 'A1:Z10')\"",
                    input.expected_types.len(),
                    return_types.len(),
                    columns(&input.expected_names, &input.expected_types),
                    columns(&names, &return_types),
                ),
            ));
        }
        return_types = input.expected_types.clone();
        names = input.expected_names.clone();
    }
    Ok(TableBinding {
        names,
        types: return_types.clone(),
        cardinality: None,
        scan: Box::new(ReadData {
            file_path,
            sheet_path,
            options,
            return_types,
            source_types,
        }),
    })
}

// ------------------------------------------------------------------------------------------------------------------
// Scan
// ------------------------------------------------------------------------------------------------------------------

/// The table function itself.
pub struct ReadXlsx;

impl TableFunction for ReadXlsx {
    fn bind(&self, input: &TableBindInput) -> Result<TableBinding> {
        bind(input)
    }
}

impl TableScan for ReadData {
    /// `InitGlobal`: the shared strings, and the sheet opened for reading.
    fn init(&self, _column_ids: &[usize]) -> Result<Box<dyn TableRun>> {
        let archive = ZipArchive::open(&self.file_path)?;
        let strings = match open_xml(&archive, "xl/sharedStrings.xml")? {
            Some(mut xml) => StringTable::parse(&mut xml)?,
            None => StringTable::default(),
        };
        let Some(xml) = open_xml(&archive, &self.sheet_path)? else {
            return Err(invalid_input(format!(
                "Sheet '{}' not found in xlsx file",
                self.sheet_path
            )));
        };
        let range = self.options.range;
        Ok(Box::new(ReadRun {
            events: SheetEvents::new(xml),
            strings,
            options: self.options.clone(),
            return_types: self.return_types.clone(),
            source_types: self.source_types.clone(),
            range,
            last_col: range.beg.col.wrapping_sub(1),
            last_row: range.beg.row.wrapping_sub(1),
            curr_row: range.beg.row,
            is_row_empty: false,
            gap: false,
            ended: false,
            aborted: false,
        }))
    }
}

/// `XLSXGlobalState` with its `SheetParser`.
struct ReadRun {
    events: SheetEvents,
    strings: StringTable,
    options: ReadOptions,
    return_types: Vec<LogicalType>,
    source_types: Vec<CellType>,
    range: CellRange,
    /// the last column written in the current row
    last_col: u64,
    /// the last row written
    last_row: u64,
    /// the row being read
    curr_row: u64,
    is_row_empty: bool,
    /// rows were skipped before `curr_row`: they are padded before it (`FoundSkippedRow`)
    gap: bool,
    /// the sheet has no more rows
    ended: bool,
    /// an empty row stopped the scan
    aborted: bool,
}

impl ReadRun {
    fn set_nulls(columns: &mut [Vector], cols: std::ops::Range<usize>, row: usize) {
        for column in &mut columns[cols] {
            column.set_null(row, true);
        }
    }

    /// The strings of the next rows of the range, into `columns`: their count, and the row of the sheet of each.
    fn read_rows(&mut self, columns: &mut [Vector], sheet_rows: &mut Vec<u64>) -> Result<usize> {
        let width = columns.len();
        let beg_col = self.range.beg.col;
        let mut out = 0;
        while out < STANDARD_VECTOR_SIZE {
            if self.gap {
                if self.options.stop_at_empty {
                    self.aborted = true;
                    break;
                }
                // `SkipRows`: the rows skipped are NULL
                while self.last_row.wrapping_add(1) < self.curr_row && out < STANDARD_VECTOR_SIZE {
                    self.last_row = self.last_row.wrapping_add(1);
                    Self::set_nulls(columns, 0..width, out);
                    sheet_rows.push(self.last_row);
                    out += 1;
                }
                if self.last_row.wrapping_add(1) < self.curr_row {
                    break;
                }
                self.gap = false;
                continue;
            }
            if self.ended || self.aborted {
                break;
            }
            match self.events.next()? {
                SheetEvent::BeginRow(row) => {
                    if !self.range.contains_row(row) {
                        continue;
                    }
                    self.last_col = beg_col.wrapping_sub(1);
                    self.is_row_empty = true;
                    self.curr_row = row;
                    if self.last_row.wrapping_add(1) < self.curr_row {
                        self.gap = true;
                    }
                }
                SheetEvent::Cell(pos, ty, data, _) => {
                    if !self.range.contains(pos) {
                        continue;
                    }
                    let skipped_from = (self.last_col.wrapping_add(1).wrapping_sub(beg_col)) as usize;
                    let col = (pos.col - beg_col) as usize;
                    if skipped_from < col {
                        Self::set_nulls(columns, skipped_from..col, out);
                    }
                    let column = &mut columns[col];
                    if ty == CellType::SharedString {
                        let index = usize::try_from(leading_integer(data)).unwrap_or(usize::MAX);
                        let Some(string) = self.strings.get(index) else {
                            return Err(invalid_input(format!(
                                "XLSX: shared string {index} of cell '{pos}' not found (is the file corrupted?)"
                            )));
                        };
                        column.set_str(out, string);
                    } else if data.is_empty() && ty != CellType::InlineString {
                        // an empty cell that is no string is NULL
                        column.set_null(out, true);
                    } else {
                        column.set_str(out, data);
                    }
                    if !data.is_empty() {
                        self.is_row_empty = false;
                    }
                    self.last_col = pos.col;
                }
                SheetEvent::EndRow(row) => {
                    if !self.range.contains_row(row) {
                        continue;
                    }
                    self.last_row = row;
                    if self.options.stop_at_empty && self.is_row_empty {
                        self.aborted = true;
                        break;
                    }
                    let from = (self.last_col.wrapping_add(1).wrapping_sub(beg_col)) as usize;
                    if from < width {
                        Self::set_nulls(columns, from..width, out);
                    }
                    sheet_rows.push(row);
                    out += 1;
                }
                SheetEvent::End => self.ended = true,
            }
        }
        // `FillRows`: an explicit range is read to its end, with NULL rows past the sheet's
        if self.options.has_explicit_range && !self.options.stop_at_empty && out < STANDARD_VECTOR_SIZE {
            let remaining = self.range.end.row.wrapping_sub(1).saturating_sub(self.last_row);
            let fill = usize::try_from(remaining)
                .unwrap_or(usize::MAX)
                .min(STANDARD_VECTOR_SIZE - out);
            for _ in 0..fill {
                Self::set_nulls(columns, 0..width, out);
                self.last_row += 1;
                sheet_rows.push(self.last_row);
                out += 1;
            }
        }
        Ok(out)
    }

    /// `TryCastFromString`: `source` (strings) cast to `ty`; a cell that does not cast is an error that names it,
    /// or NULL with `ignore_errors`. An empty string may be NULL.
    fn cast_strings(
        &self,
        source: &Vector,
        ty: &LogicalType,
        count: usize,
        col: usize,
        rows: &[u64],
    ) -> Result<Vector> {
        let result = cast_vector(source, count, ty, true)?;
        if self.options.ignore_errors {
            return Ok(result);
        }
        let failed = |row: &usize| source.is_valid(*row) && !result.is_valid(*row);
        let Some(first) = (0..count).find(failed) else {
            return Ok(result);
        };
        if let Some(row) = (0..count)
            .filter(failed)
            .find(|&row| !source.str_at(row).unwrap_or_default().is_empty())
        {
            // the error of the first cell that failed, as `TryCast` keeps it
            let text = String::from_utf8_lossy(source.str_at(first).unwrap_or_default()).into_owned();
            let message = match cast_value(&Value::varchar(text), ty) {
                Err(error) => error.message,
                Ok(_) => format!("Could not convert to {ty}"),
            };
            let cell = CellPos::new(rows[row], self.range.beg.col + col as u64);
            return Err(invalid_input(format!(
                "read_xlsx: Failed to parse cell '{cell}': {message}"
            )));
        }
        Ok(result)
    }
}

/// `ExcelToEpochUS`: an Excel serial date (days since 1899-12-30) as microseconds since the epoch.
fn excel_to_epoch_us(serial: f64) -> i64 {
    const SECONDS_PER_DAY: f64 = 86400.0;
    const DAYS_BETWEEN_1900_AND_1970: f64 = 25569.0;
    let mut serial_secs = serial * SECONDS_PER_DAY;
    if (serial_secs - serial_secs.round()).abs() < 1e-3 {
        serial_secs = serial_secs.round();
    }
    let epoch_micros = (serial_secs - DAYS_BETWEEN_1900_AND_1970 * SECONDS_PER_DAY) * 1_000_000.0;
    if epoch_micros <= i64::MIN as f64 {
        return i64::MIN;
    }
    if epoch_micros >= i64::MAX as f64 {
        return i64::MAX;
    }
    epoch_micros as i64
}

const MICROS_PER_DAY: i64 = 86_400_000_000;

/// `TryCastTime`, `TryCastDate` and `TryCastTimestamp`: numbers of `doubles` as `ty`.
fn serials_to(doubles: &Vector, ty: &LogicalType, count: usize) -> Vector {
    let mut result = Vector::new(ty.clone(), count.max(1));
    let serials = doubles.data::<f64>();
    let valid: Vec<bool> = (0..count).map(|row| doubles.is_valid(row)).collect();
    match ty.id() {
        LogicalTypeId::Date => {
            let out = result.data_mut::<i32>();
            for row in 0..count {
                let micros = excel_to_epoch_us(serials[row]);
                out[row] = match micros {
                    // `Timestamp::GetDate` of the infinities
                    i64::MAX => i32::MAX,
                    _ => i32::try_from(micros.div_euclid(MICROS_PER_DAY)).unwrap_or(i32::MIN),
                };
            }
        }
        LogicalTypeId::Time => {
            let out = result.data_mut::<i64>();
            for row in 0..count {
                out[row] = excel_to_epoch_us(serials[row]).rem_euclid(MICROS_PER_DAY);
            }
        }
        _ => {
            let out = result.data_mut::<i64>();
            for row in 0..count {
                out[row] = excel_to_epoch_us(serials[row]);
            }
        }
    }
    for (row, valid) in valid.into_iter().enumerate() {
        if !valid {
            result.set_null(row, true);
        }
    }
    result
}

impl TableRun for ReadRun {
    /// `Execute`
    fn next(&mut self, output: &mut ChunkMut<'_>) -> Result<()> {
        let width = self.return_types.len();
        let mut columns: Vec<Vector> = (0..width)
            .map(|_| Vector::new(LogicalType::VARCHAR, STANDARD_VECTOR_SIZE))
            .collect();
        let mut rows = Vec::with_capacity(STANDARD_VECTOR_SIZE);
        let count = self.read_rows(&mut columns, &mut rows)?;
        if count == 0 {
            output.set_len(0);
            return Ok(());
        }
        for (col, source) in columns.into_iter().enumerate() {
            let ty = &self.return_types[col];
            let target = if ty.id() == LogicalTypeId::Varchar {
                source
            } else if self.source_types[col] == CellType::Number
                && matches!(
                    ty.id(),
                    LogicalTypeId::Time | LogicalTypeId::Date | LogicalTypeId::Timestamp
                )
            {
                let doubles = self.cast_strings(&source, &LogicalType::DOUBLE, count, col, &rows)?;
                serials_to(&doubles, ty, count)
            } else {
                self.cast_strings(&source, ty, count, col, &rows)?
            };
            output.column_mut(col).write_vector(&target, count)?;
        }
        output.set_len(count);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        // the keyword list comes from the host
        pintaildb_extension::host::set_host(pintaildb_ext_host::host_api());
        assert_eq!(normalize_column_name("  Café  Name "), "cafe_name");
        assert_eq!(normalize_column_name("1st"), "_1st");
        assert_eq!(normalize_column_name("select"), "_select");
        assert_eq!(normalize_column_name("!!"), "_");
        let mut names = vec!["a".to_string(), "a".to_string(), "a_1".to_string(), "A".to_string()];
        deduplicate_columns(&mut names);
        assert_eq!(names, ["a", "a_1", "a_1_1", "A_2"]);
    }

    #[test]
    fn entities() {
        assert_eq!(unescape_xml(&escape_xml("a&b <c> 'd' \"e\"")), "a&b <c> 'd' \"e\"");
        assert_eq!(unescape_xml("a & b &unknown; c"), "a & b &unknown; c");
    }

    #[test]
    fn serials() {
        assert_eq!(excel_to_epoch_us(25569.0), 0);
        assert_eq!(excel_to_epoch_us(25569.5), MICROS_PER_DAY / 2);
    }
}
