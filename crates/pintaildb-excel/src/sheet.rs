// Ported from pintaildb-excel src/excel/include/xlsx/parsers/worksheet_parser.hpp @ 253b166: the rows and cells of a
// worksheet (`SheetParserBase`), and the readers built on them: `RangeSniffer`, `HeaderSniffer` and `SheetParser`.

use pintaildb_common::{Error, ErrorKind, Result};

use crate::parsers::leading_integer;
use crate::parts::{Cell, CellPos, CellRange, CellType, MAX_CELL_SIZE};
use crate::xml::{XmlEvent, XmlReader, attribute, match_tag};

fn invalid_input(message: String) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

/// What [`SheetEvents`] gives: the rows and their cells, in the order of the sheet.
pub enum SheetEvent<'a> {
    BeginRow(u64),
    /// a cell: where it is, its type, its text (a shared string's index, for one of those) and its style
    Cell(CellPos, CellType, &'a [u8], u64),
    EndRow(u64),
    /// the end of `sheetData`, or of the document
    End,
}

/// A cell of a plain form, and the bytes it takes.
#[derive(Debug, PartialEq)]
struct PlainCell<'a> {
    ty: CellType,
    reference: Option<&'a [u8]>,
    style: u64,
    data: &'a [u8],
    len: usize,
}

/// The cell `bytes` starts with, if all of it is there, in one of the forms nearly all cells have, which need no XML
/// parser: `<c r="A1" s="1" t="s"><v>0</v></c>`, `<c r="A1" t="inlineStr"><is><t>text</t></is></c>` and
/// `<c r="A1" s="1"/>`, with any attributes, and text in ASCII with no references in it. `None` for the others (a
/// formula, say), which the parser reads.
fn plain_cell(bytes: &[u8]) -> Option<PlainCell<'_>> {
    let mut rest = bytes.strip_prefix(b"<c")?;
    let mut cell = PlainCell {
        ty: CellType::Number,
        reference: None,
        style: 0,
        data: &[],
        len: 0,
    };
    while let Some(attribute) = rest.strip_prefix(b" ") {
        let equals = attribute
            .iter()
            .position(|b| !(b.is_ascii_alphanumeric() || *b == b':'))?;
        let value = attribute[equals..].strip_prefix(b"=\"")?;
        let end = value.iter().position(|&b| b == b'"')?;
        match &attribute[..equals] {
            b"" => return None,
            b"t" => cell.ty = CellType::parse(&value[..end]),
            b"r" => cell.reference = Some(&value[..end]),
            b"s" => cell.style = leading_integer(&value[..end]).max(0) as u64,
            _ => {}
        }
        rest = &value[end + 1..];
    }
    if let Some(after) = rest.strip_prefix(b"/>") {
        cell.len = bytes.len() - after.len();
        return Some(cell);
    }
    let (text, close): (_, &[u8]) = match rest.strip_prefix(b"><v>") {
        Some(text) => (text, b"</v></c>"),
        None => (rest.strip_prefix(b"><is><t>")?, b"</t></is></c>"),
    };
    let end = text
        .iter()
        .position(|&b| matches!(b, b'<' | b'&' | b'\r') || !b.is_ascii())?;
    let after = text[end..].strip_prefix(close)?;
    cell.data = &text[..end];
    cell.len = bytes.len() - after.len();
    Some(cell)
}

/// Moves `pos` to the next cell of its row: where `reference` says, or the column after.
fn move_to_cell(pos: &mut CellPos, reference: Option<&[u8]>) -> Result<()> {
    let Some(reference) = reference else {
        pos.col += 1;
        return Ok(());
    };
    let mut cell = CellPos::new(1, 1);
    if cell.try_parse(reference).is_none() {
        return Err(invalid_input(format!(
            "Invalid cell reference in sheet: {}",
            String::from_utf8_lossy(reference)
        )));
    }
    if cell.row != pos.row {
        return Err(invalid_input(
            "Cell reference does not match row reference in sheet".to_string(),
        ));
    }
    pos.col = cell.col;
    Ok(())
}

/// `SheetParserBase`: the events of a worksheet's `sheetData`.
pub struct SheetEvents {
    xml: XmlReader,
    state: State,
    pos: CellPos,
    cell_type: CellType,
    cell_data: Vec<u8>,
    cell_style: u64,
    done: bool,
    /// whether cells of a plain form are read without the XML parser ([`plain_cell`]); a test reads them with it
    plain_cells: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Start,
    SheetData,
    Row,
    Cell,
    V,
    Is,
    T,
}

impl SheetEvents {
    pub fn new(xml: XmlReader) -> Self {
        Self {
            xml,
            state: State::Start,
            pos: CellPos::new(0, 0),
            cell_type: CellType::Number,
            cell_data: Vec::new(),
            cell_style: 0,
            done: false,
            plain_cells: true,
        }
    }

    /// The next row or cell event.
    pub fn next(&mut self) -> Result<SheetEvent<'_>> {
        if self.done {
            return Ok(SheetEvent::End);
        }
        // (the event before was the start of the row or a cell of it, so the parser is between elements)
        if self.state == State::Row
            && self.plain_cells
            && let Some(cell) = plain_cell(self.xml.buffered())
            && cell.data.len() <= MAX_CELL_SIZE * 2
        {
            move_to_cell(&mut self.pos, cell.reference)?;
            self.cell_data.clear();
            self.cell_data.extend_from_slice(cell.data);
            self.cell_type = cell.ty;
            self.cell_style = cell.style;
            let len = cell.len;
            self.xml.skip(len);
            return Ok(SheetEvent::Cell(
                self.pos,
                self.cell_type,
                &self.cell_data,
                self.cell_style,
            ));
        }
        loop {
            match self.xml.next()? {
                XmlEvent::Start(start) => {
                    let name = start.name();
                    let name = name.as_ref();
                    match self.state {
                        State::Start if match_tag(b"sheetData", name) => self.state = State::SheetData,
                        State::SheetData if match_tag(b"row", name) => {
                            self.state = State::Row;
                            self.pos.col = 0;
                            match attribute(&start, b"r")? {
                                // TODO (as the extension has it): verify this
                                Some(r) => self.pos.row = leading_integer(r.as_bytes()).max(0) as u64,
                                None => self.pos.row += 1,
                            }
                            return Ok(SheetEvent::BeginRow(self.pos.row));
                        }
                        State::Row if match_tag(b"c", name) => {
                            self.state = State::Cell;
                            self.cell_data.clear();
                            self.cell_type = CellType::Number;
                            self.cell_style = 0;
                            let mut reference = None;
                            for attr in start.attributes().with_checks(false) {
                                let attr = attr.map_err(|e| invalid_input(format!("XML parse error: {e}")))?;
                                match attr.key.as_ref() {
                                    b"t" => self.cell_type = CellType::parse(&attr.value),
                                    b"r" => reference = Some(attr.value),
                                    b"s" => self.cell_style = leading_integer(&attr.value).max(0) as u64,
                                    _ => {}
                                }
                            }
                            move_to_cell(&mut self.pos, reference.as_deref())?;
                        }
                        State::Cell if match_tag(b"v", name) => self.state = State::V,
                        State::Cell if match_tag(b"is", name) => self.state = State::Is,
                        State::Is if match_tag(b"t", name) => self.state = State::T,
                        _ => {}
                    }
                }
                XmlEvent::End(name) => match self.state {
                    State::SheetData if match_tag(b"sheetData", &name) => {
                        self.done = true;
                        return Ok(SheetEvent::End);
                    }
                    State::Row if match_tag(b"row", &name) => {
                        self.state = State::SheetData;
                        return Ok(SheetEvent::EndRow(self.pos.row));
                    }
                    State::Cell if match_tag(b"c", &name) => {
                        self.state = State::Row;
                        return Ok(SheetEvent::Cell(
                            self.pos,
                            self.cell_type,
                            &self.cell_data,
                            self.cell_style,
                        ));
                    }
                    State::V if match_tag(b"v", &name) => self.state = State::Cell,
                    State::Is if match_tag(b"is", &name) => self.state = State::Cell,
                    State::T if match_tag(b"t", &name) => self.state = State::Is,
                    _ => {}
                },
                XmlEvent::Text(text) if matches!(self.state, State::V | State::T) => {
                    if self.cell_data.len() + text.len() > MAX_CELL_SIZE * 2 {
                        return Err(invalid_input(
                            "XLSX: Cell data too large (is the file corrupted?)".to_string(),
                        ));
                    }
                    self.cell_data.extend_from_slice(&text);
                }
                XmlEvent::Text(_) => {}
                XmlEvent::Eof => {
                    self.done = true;
                    return Ok(SheetEvent::End);
                }
            }
        }
    }
}

/// `RangeSniffer`: the columns of the first row with data (from its first cell with data to the cell before the
/// first empty one after), which the rest of the sheet is read in.
pub fn sniff_range(events: &mut SheetEvents) -> Result<CellRange> {
    #[derive(PartialEq)]
    enum Sniff {
        Empty,
        Found,
        Ended,
    }
    let mut state = Sniff::Empty;
    let (mut beg_col, mut end_col, mut beg_row) = (0, 0, 0);
    loop {
        match events.next()? {
            SheetEvent::Cell(pos, _, data, _) => match state {
                Sniff::Empty if !data.is_empty() => {
                    state = Sniff::Found;
                    beg_col = pos.col;
                    end_col = pos.col;
                }
                Sniff::Found if data.is_empty() => state = Sniff::Ended,
                Sniff::Found => end_col = pos.col,
                _ => {}
            },
            SheetEvent::EndRow(row) => {
                if state != Sniff::Empty {
                    beg_row = row;
                    break;
                }
                beg_col = 0;
                end_col = 0;
            }
            SheetEvent::BeginRow(_) => {}
            SheetEvent::End => break,
        }
    }
    if beg_row == 0 {
        // no row: the whole sheet
        return Ok(CellRange::default());
    }
    Ok(CellRange::new(beg_row, beg_col, u64::MAX, end_col + 1))
}

/// `XLSXHeaderMode`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderMode {
    Never,
    Maybe,
    Force,
}

/// What [`sniff_header`] finds.
pub struct SniffedHeader {
    /// the range of the data, without the header
    pub range: CellRange,
    pub header_cells: Vec<Cell>,
    /// the first data row, whose cells give the types of the columns
    pub column_cells: Vec<Cell>,
}

/// `HeaderSniffer`: the header of the range (or names for its columns) and its first row of data.
pub fn sniff_header(
    events: &mut SheetEvents,
    mut range: CellRange,
    header_mode: HeaderMode,
    absolute_range: bool,
    default_cell_type: CellType,
) -> Result<SniffedHeader> {
    let mut header_cells: Vec<Cell> = Vec::new();
    let mut column_cells: Vec<Cell> = Vec::new();
    let mut last_col = range.beg.col.wrapping_sub(1);
    let mut first_row = true;
    loop {
        match events.next()? {
            SheetEvent::BeginRow(row) => {
                if range.contains_row(row) {
                    column_cells.clear();
                    last_col = range.beg.col.wrapping_sub(1);
                }
            }
            SheetEvent::Cell(pos, ty, data, style) => {
                if !range.contains_col(pos.col) {
                    continue;
                }
                // pad the columns skipped with empty cells
                let mut col = last_col.wrapping_add(1);
                while col < pos.col {
                    column_cells.push(Cell::new(
                        default_cell_type,
                        CellPos::new(pos.row, col),
                        String::new(),
                        0,
                    ));
                    col += 1;
                }
                let data =
                    String::from_utf8(data.to_vec()).map_err(|_| invalid_input("XLSX: invalid UTF-8".to_string()))?;
                column_cells.push(Cell::new(ty, pos, data, style));
                last_col = pos.col;
            }
            SheetEvent::EndRow(row) => {
                if !range.contains_row(row) {
                    column_cells.clear();
                    last_col = range.beg.col.wrapping_sub(1);
                    continue;
                }
                // pad the columns missing at the end with empty cells
                let mut col = last_col.wrapping_add(1);
                while col < range.end.col {
                    column_cells.push(Cell::new(default_cell_type, CellPos::new(row, col), String::new(), 0));
                    col += 1;
                }
                if !first_row {
                    // the first data row
                    break;
                }
                let has_header = match header_mode {
                    HeaderMode::Never => false,
                    HeaderMode::Force => true,
                    // a header is a row of strings, none of them empty
                    HeaderMode::Maybe => column_cells.iter().all(|cell| {
                        matches!(cell.ty, CellType::SharedString | CellType::InlineString) && !cell.data.is_empty()
                    }),
                };
                if !has_header {
                    // names for the columns, by their cells
                    header_cells = column_cells.clone();
                    for cell in &mut header_cells {
                        cell.ty = CellType::InlineString;
                        cell.style = 0;
                        cell.data = if absolute_range {
                            cell.pos.column_name()
                        } else {
                            cell.pos.to_string()
                        };
                    }
                    break;
                }
                header_cells = std::mem::take(&mut column_cells);
                last_col = range.beg.col.wrapping_sub(1);
                first_row = false;
                // the data starts below the header
                range.beg.row = row + 1;
            }
            SheetEvent::End => break,
        }
    }
    Ok(SniffedHeader {
        range,
        header_cells,
        column_cells,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zip::EntryReader;

    /// The events of the sheet `xml`, read `step` bytes at a time, as text, up to its end or first error.
    fn events(xml: &str, step: usize, plain_cells: bool) -> Vec<String> {
        let mut events = SheetEvents::new(XmlReader::new(EntryReader::of_bytes(xml.as_bytes(), step)));
        events.plain_cells = plain_cells;
        let mut seen = Vec::new();
        loop {
            seen.push(match events.next() {
                Ok(SheetEvent::BeginRow(row)) => format!("row {row}"),
                Ok(SheetEvent::Cell(pos, ty, data, style)) => {
                    format!("{pos} {ty:?} {style} {}", String::from_utf8_lossy(data))
                }
                Ok(SheetEvent::EndRow(row)) => format!("end {row}"),
                Ok(SheetEvent::End) => return seen,
                Err(error) => {
                    seen.push(error.to_string());
                    return seen;
                }
            });
        }
    }

    #[test]
    fn plain_cells_are_the_parsers() {
        let cells = [
            r#"<c r="A1" s="5"><v>536365</v></c>"#,
            r#"<c r="B1" s="6" t="s"><v>8</v></c>"#,
            r#"<c><v>1.5E-3</v></c>"#,
            r#"<c t="b"><v>1</v></c>"#,
            r#"<c r="D1" s="3"/>"#,
            r#"<c/>"#,
            r#"<c r="E1" t="inlineStr"><is><t>some > text</t></is></c>"#,
            r#"<c r="E1" t="inlineStr"><is><t>a &amp; b &#65;</t></is></c>"#,
            r#"<c r="E1" t="inlineStr"><is><t xml:space="preserve"> a </t></is></c>"#,
            r#"<c r="E1" t="inlineStr"><is><r><t>rich</t></r></is></c>"#,
            r#"<c r="E1" t="inlineStr"><is><t>café</t></is></c>"#,
            "<c r=\"E1\" t=\"inlineStr\"><is><t>café\r\ntwo\nlines</t></is></c>",
            "<c r=\"E1\" t=\"str\"><v>one\r\ntwo</v></c>",
            r#"<c r="F1"><f>SUM(A1:B1)</f><v>3</v></c>"#,
            r#"<c r="F1"><v></v></c>"#,
            r#"<c r="F1"><v/></c>"#,
            r#"<c r="F1"></c>"#,
            r#"<c r='G1' s='2'><v>2</v></c>"#,
            r#"<c  r = "G1"  s="2" ><v>2</v></c >"#,
            r#"<c r="H1" s="1" s="4" cm="1" x:y="a>b"><v>2</v></c>"#,
            r#"<c r="H1"><v>1</v><v>2</v></c>"#,
            r#"<c r="H1"><!-- none --><v>1<!-- one -->2</v></c>"#,
            r#"<c r="H1"><v><![CDATA[3]]></v></c>"#,
            r#"<x:c r="H1"><x:v>4</x:v></x:c>"#,
            r#"<cell r="H1"><v>4</v></cell>"#,
            "\n  ",
            // errors
            r#"<c r="A2"><v>1</v></c>"#,
            r#"<c r="?"><v>1</v></c>"#,
            r#"<c r="A1"><v>1</c></v>"#,
            r#"<c r="A1"><v>&none;</v></c>"#,
        ];
        let sheet =
            |rows: &str| format!("<worksheet><cols><c r=\"A1\"/></cols><sheetData>{rows}</sheetData></worksheet>");
        let mut sheets = vec![
            // an empty row, and what is in no row
            sheet(r#"<row r="1"/><c r="A1"><v>1</v></c><row r="3"><c r="A3"><v>1</v></c></row><row/>"#),
            sheet(r#"<row/><row><c/></row>"#),
            sheet(r#"<row r="1"><c r="A1"><v>1</v></c>"#),
            r#"<worksheet><sheetData><row r="1"><c r="A1"><v>1</v></c><c r="B1"><v>"#.to_string(),
        ];
        for first in cells {
            for second in cells {
                sheets.push(sheet(&format!(
                    "<row r=\"1\" spans=\"1:8\">{first}{second}</row><row>{second}</row>"
                )));
            }
        }
        for xml in &sheets {
            let parsed = events(xml, usize::MAX, false);
            for step in [usize::MAX, 1, 7, 40] {
                assert_eq!(events(xml, step, true), parsed, "{xml}, {step} bytes at a time");
            }
        }
    }

    #[test]
    fn plain_cells_of_each_form() {
        for (xml, ty, data) in [
            (r#"<c r="B2" s="5"><v>12</v></c>"#, CellType::Number, "12"),
            (r#"<c r="B2" s="5" t="s"><v>8</v></c>"#, CellType::SharedString, "8"),
            (
                r#"<c r="B2" s="5" t="inlineStr"><is><t>text</t></is></c>"#,
                CellType::InlineString,
                "text",
            ),
            (r#"<c r="B2" s="5"/>"#, CellType::Number, ""),
        ] {
            let cell = PlainCell {
                ty,
                reference: Some(b"B2"),
                style: 5,
                data: data.as_bytes(),
                len: xml.len(),
            };
            assert_eq!(plain_cell(format!("{xml}<c").as_bytes()), Some(cell));
            // not one that is cut short
            for len in 0..xml.len() {
                assert_eq!(plain_cell(&xml.as_bytes()[..len]), None);
            }
        }
    }
}
