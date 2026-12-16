// Ported from pintaildb-excel src/excel/include/xlsx/parsers/{workbook_parser,relationship_parser,stylesheet_parser,
// shared_strings_parser}.hpp and string_table.hpp @ 253b166: the parts of a workbook other than its sheets.

use std::collections::HashMap;

use pintaildb_common::types::LogicalType;
use pintaildb_common::{Error, ErrorKind, Result};

use crate::xml::{XmlEvent, XmlReader, attribute, match_tag};

fn invalid_input(message: &str) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

/// `WorkBookParser::GetSheets`: the sheets of "xl/workbook.xml", each its name and relationship id.
pub fn workbook_sheets(xml: &mut XmlReader) -> Result<Vec<(String, String)>> {
    #[derive(PartialEq)]
    enum State {
        Start,
        Workbook,
        Sheets,
        Sheet,
    }
    let mut state = State::Start;
    let mut sheets = Vec::new();
    loop {
        match xml.next()? {
            XmlEvent::Start(start) => {
                let name = start.name();
                match state {
                    State::Start if match_tag(b"workbook", name.as_ref()) => state = State::Workbook,
                    State::Workbook if match_tag(b"sheets", name.as_ref()) => state = State::Sheets,
                    State::Sheets if match_tag(b"sheet", name.as_ref()) => {
                        state = State::Sheet;
                        match (attribute(&start, b"name")?, attribute(&start, b"r:id")?) {
                            (Some(sheet_name), Some(id)) => sheets.push((sheet_name, id)),
                            _ => return Err(invalid_input("Invalid sheet entry in workbook.xml")),
                        }
                    }
                    _ => {}
                }
            }
            XmlEvent::End(name) => match state {
                State::Sheet if match_tag(b"sheet", &name) => state = State::Sheets,
                State::Sheets if match_tag(b"sheets", &name) => state = State::Workbook,
                State::Workbook if match_tag(b"workbook", &name) => break,
                _ => {}
            },
            XmlEvent::Text(_) => {}
            XmlEvent::Eof => break,
        }
    }
    Ok(sheets)
}

/// `XLSXRelation`
pub struct Relation {
    pub id: String,
    pub ty: String,
    pub target: String,
}

/// `RelParser::ParseRelations`: the relationships of a ".rels" part.
pub fn relations(xml: &mut XmlReader) -> Result<Vec<Relation>> {
    #[derive(PartialEq)]
    enum State {
        Start,
        Relationships,
        Relationship,
    }
    let mut state = State::Start;
    let mut relations = Vec::new();
    loop {
        match xml.next()? {
            XmlEvent::Start(start) => {
                let name = start.name();
                match state {
                    State::Start if match_tag(b"Relationships", name.as_ref()) => state = State::Relationships,
                    State::Relationships if match_tag(b"Relationship", name.as_ref()) => {
                        state = State::Relationship;
                        match (
                            attribute(&start, b"Id")?,
                            attribute(&start, b"Type")?,
                            attribute(&start, b"Target")?,
                        ) {
                            (Some(id), Some(ty), Some(target)) => relations.push(Relation { id, ty, target }),
                            _ => return Err(invalid_input("Invalid relationship entry in _rels/.rels")),
                        }
                    }
                    _ => {}
                }
            }
            XmlEvent::End(name) => match state {
                State::Relationship if match_tag(b"Relationship", &name) => state = State::Relationships,
                State::Relationships if match_tag(b"Relationships", &name) => break,
                _ => {}
            },
            XmlEvent::Text(_) => {}
            XmlEvent::Eof => break,
        }
    }
    Ok(relations)
}

/// `XLSXStyleParser`: the type of a number in a cell of each style of "xl/styles.xml" (`cell_styles`).
pub fn cell_styles(xml: &mut XmlReader) -> Result<Vec<LogicalType>> {
    #[derive(PartialEq)]
    enum State {
        Start,
        StyleSheet,
        NumFmts,
        NumFmt,
        CellXfs,
        Xf,
    }
    let contains_any = |text: &str, parts: &[&str]| parts.iter().any(|part| text.contains(part));
    let parse_id = |text: &str| -> i64 { leading_integer(text.as_bytes()) };
    let mut state = State::Start;
    let mut number_formats: HashMap<i64, LogicalType> = HashMap::new();
    let mut styles = Vec::new();
    loop {
        match xml.next()? {
            XmlEvent::Start(start) => {
                let name = start.name();
                match state {
                    State::Start if match_tag(b"styleSheet", name.as_ref()) => state = State::StyleSheet,
                    State::StyleSheet if match_tag(b"numFmts", name.as_ref()) => state = State::NumFmts,
                    State::StyleSheet if match_tag(b"cellXfs", name.as_ref()) => state = State::CellXfs,
                    State::NumFmts => {
                        state = State::NumFmt;
                        let Some(id) = attribute(&start, b"numFmtId")? else {
                            return Err(invalid_input("Invalid numFmt entry in styles.xml"));
                        };
                        let id = parse_id(&id);
                        let Some(format) = attribute(&start, b"formatCode")? else {
                            continue;
                        };
                        if id <= 163 {
                            continue;
                        }
                        let date = contains_any(&format, &["DD", "dd", "YY", "yy"]);
                        let time = contains_any(&format, &["HH", "hh", "h", "H"]);
                        let ty = match (date, time) {
                            (true, true) => LogicalType::TIMESTAMP,
                            (true, false) => LogicalType::DATE,
                            (false, true) => LogicalType::TIME,
                            // a format we cannot tell: the number
                            (false, false) => LogicalType::DOUBLE,
                        };
                        number_formats.entry(id).or_insert(ty);
                    }
                    State::CellXfs => {
                        state = State::Xf;
                        let Some(id) = attribute(&start, b"numFmtId")? else {
                            return Err(invalid_input("Invalid xf entry in styles.xml"));
                        };
                        let id = parse_id(&id);
                        if id < 164 {
                            // the built-in formats
                            styles.push(match id {
                                14..=17 => LogicalType::DATE,
                                18..=21 => LogicalType::TIME,
                                22 => LogicalType::TIMESTAMP,
                                _ => LogicalType::DOUBLE,
                            });
                        } else if let Some(ty) = number_formats.get(&id) {
                            styles.push(ty.clone());
                        }
                    }
                    _ => {}
                }
            }
            XmlEvent::End(name) => match state {
                State::NumFmt if match_tag(b"numFmt", &name) => state = State::NumFmts,
                State::Xf if match_tag(b"xf", &name) => state = State::CellXfs,
                State::NumFmts if match_tag(b"numFmts", &name) => state = State::StyleSheet,
                State::CellXfs if match_tag(b"cellXfs", &name) => state = State::StyleSheet,
                State::StyleSheet if match_tag(b"styleSheet", &name) => break,
                _ => {}
            },
            XmlEvent::Text(_) => {}
            XmlEvent::Eof => break,
        }
    }
    Ok(styles)
}

/// `strtol(text, nullptr, 10)`: the integer at the start of `text` (after spaces), or 0.
pub fn leading_integer(text: &[u8]) -> i64 {
    let text = text.trim_ascii_start();
    let (negative, digits) = match text.first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let mut value: i64 = 0;
    for &c in digits.iter().take_while(|c| c.is_ascii_digit()) {
        value = value.saturating_mul(10).saturating_add(i64::from(c - b'0'));
    }
    if negative { -value } else { value }
}

/// `SharedStringParserBase`: calls `on_string` with each string of "xl/sharedStrings.xml" in turn, and
/// `on_count` with its `uniqueCount`, until `on_string` says to stop.
fn shared_strings(
    xml: &mut XmlReader,
    mut on_count: impl FnMut(usize),
    mut on_string: impl FnMut(&[u8]) -> bool,
) -> Result<()> {
    #[derive(PartialEq)]
    enum State {
        Start,
        Sst,
        Si,
        T,
        Rph,
    }
    let mut state = State::Start;
    let mut data = Vec::new();
    loop {
        match xml.next()? {
            XmlEvent::Start(start) => {
                let name = start.name();
                match state {
                    State::Start if match_tag(b"sst", name.as_ref()) => {
                        state = State::Sst;
                        if let Some(count) = attribute(&start, b"uniqueCount")? {
                            on_count(usize::try_from(leading_integer(count.as_bytes())).unwrap_or(0));
                        }
                    }
                    State::Sst if match_tag(b"si", name.as_ref()) => state = State::Si,
                    State::Si if match_tag(b"t", name.as_ref()) => state = State::T,
                    // phonetic text is not part of the string
                    State::Si if match_tag(b"rPh", name.as_ref()) => state = State::Rph,
                    _ => {}
                }
            }
            XmlEvent::End(name) => match state {
                State::T if match_tag(b"t", &name) => state = State::Si,
                State::Si if match_tag(b"si", &name) => {
                    state = State::Sst;
                    if !on_string(&data) {
                        break;
                    }
                    data.clear();
                }
                State::Sst if match_tag(b"sst", &name) => break,
                State::Rph if match_tag(b"rPh", &name) => state = State::Si,
                _ => {}
            },
            XmlEvent::Text(text) if state == State::T => data.extend_from_slice(&text),
            XmlEvent::Text(_) => {}
            XmlEvent::Eof => break,
        }
    }
    Ok(())
}

/// `StringTable`: the shared strings, by index.
#[derive(Debug, Default)]
pub struct StringTable {
    bytes: Vec<u8>,
    /// where each string ends in `bytes`
    ends: Vec<usize>,
}

impl StringTable {
    /// `SharedStringParser::ParseStringTable`
    pub fn parse(xml: &mut XmlReader) -> Result<Self> {
        let mut table = Self::default();
        let reserve = std::cell::Cell::new(0);
        shared_strings(
            xml,
            |count| reserve.set(count),
            |string| {
                if table.ends.is_empty() && reserve.get() > 0 {
                    table.ends.reserve(reserve.get().min(1 << 24));
                }
                table.bytes.extend_from_slice(string);
                table.ends.push(table.bytes.len());
                true
            },
        )?;
        Ok(table)
    }

    /// `Get`: the string at `index`, if there is one.
    pub fn get(&self, index: usize) -> Option<&[u8]> {
        let end = *self.ends.get(index)?;
        let start = if index == 0 { 0 } else { self.ends[index - 1] };
        Some(&self.bytes[start..end])
    }
}

/// `SharedStringSearcher`: the shared strings at `ids` only, read until the last of them.
pub fn search_shared_strings(xml: &mut XmlReader, ids: &[usize]) -> Result<HashMap<usize, String>> {
    let mut ids = ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    let mut result = HashMap::new();
    let mut current_idx = 0;
    let mut current_str = 0;
    shared_strings(
        xml,
        |_| {},
        |string| {
            if current_idx >= ids.len() {
                return false;
            }
            if ids[current_idx] == current_str {
                result.insert(current_str, String::from_utf8_lossy(string).into_owned());
                current_idx += 1;
            }
            current_str += 1;
            true
        },
    )?;
    Ok(result)
}
