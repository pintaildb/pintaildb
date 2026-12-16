// Ported from pintaildb-excel src/excel/include/xlsx/xlsx_parts.hpp @ 253b166: cell positions and ranges, cell
// types, and the style sheet that says which numbers are dates.

use pintaildb_common::types::LogicalType;
use pintaildb_common::{Error, ErrorKind, Result};

/// `XLSX_MAX_CELL_SIZE`
pub const MAX_CELL_SIZE: usize = 32767;
/// `XLSX_MAX_CELL_ROWS`
pub const MAX_CELL_ROWS: u64 = 1_048_576;
/// `XLSX_MAX_CELL_COLS`
pub const MAX_CELL_COLS: u64 = 16384;

/// `XLSXCellPos`: a cell of a worksheet, its row and column counted from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellPos {
    pub row: u64,
    pub col: u64,
}

impl CellPos {
    pub const fn new(row: u64, col: u64) -> Self {
        Self { row, col }
    }

    /// `TryParse`: a cell like "A1" at the start of `text`, where a missing column or row keeps this one's (but one
    /// of them must be there): the rest of `text`, or `None`.
    pub fn try_parse<'a>(&mut self, text: &'a [u8]) -> Option<&'a [u8]> {
        let mut at = 0;
        let mut col = 0u64;
        while at < text.len() && text[at].is_ascii_uppercase() {
            col = col.saturating_mul(26).saturating_add(u64::from(text[at] - b'A' + 1));
            at += 1;
        }
        let parsed_col = at > 0;
        let row_start = at;
        let mut row = 0u64;
        if at < text.len() && (b'1'..=b'9').contains(&text[at]) {
            while at < text.len() && text[at].is_ascii_digit() {
                row = row.saturating_mul(10).saturating_add(u64::from(text[at] - b'0'));
                at += 1;
            }
        }
        let parsed_row = at > row_start;
        if !parsed_col && !parsed_row {
            return None;
        }
        if parsed_col {
            self.col = col;
        }
        if parsed_row {
            self.row = row;
        }
        Some(&text[at..])
    }

    /// `GetColumnName`: "A", ..., "Z", "AA", ...
    pub fn column_name(&self) -> String {
        let mut letters = Vec::new();
        let mut col = self.col;
        while col > 0 {
            letters.push(b'A' + ((col - 1) % 26) as u8);
            col = (col - 1) / 26;
        }
        letters.reverse();
        String::from_utf8(letters).expect("ASCII letters")
    }
}

impl std::fmt::Display for CellPos {
    /// `ToString`: "A1"
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{}", self.column_name(), self.row)
    }
}

/// `XLSXCellRange`: the cells from `beg` (inclusive) to `end` (exclusive), by row and column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellRange {
    pub beg: CellPos,
    pub end: CellPos,
}

impl Default for CellRange {
    /// the whole sheet
    fn default() -> Self {
        Self {
            beg: CellPos::new(1, 1),
            end: CellPos::new(u64::MAX, MAX_CELL_COLS),
        }
    }
}

impl CellRange {
    pub const fn new(beg_row: u64, beg_col: u64, end_row: u64, end_col: u64) -> Self {
        Self {
            beg: CellPos::new(beg_row, beg_col),
            end: CellPos::new(end_row, end_col),
        }
    }

    /// `TryParse`: a range like "A1:B2" at the start of `text`, both ends inclusive as written; the rest of `text`.
    pub fn try_parse<'a>(&mut self, text: &'a [u8]) -> Option<&'a [u8]> {
        let mut beg = CellPos::new(1, 1);
        let rest = beg.try_parse(text)?;
        let rest = rest.strip_prefix(b":")?;
        let mut end = CellPos::new(MAX_CELL_ROWS, MAX_CELL_COLS);
        let rest = end.try_parse(rest)?;
        self.beg = beg;
        self.end = end;
        Some(rest)
    }

    pub fn contains_row(&self, row: u64) -> bool {
        row >= self.beg.row && row < self.end.row
    }

    pub fn contains_col(&self, col: u64) -> bool {
        col >= self.beg.col && col < self.end.col
    }

    pub fn contains(&self, pos: CellPos) -> bool {
        self.contains_col(pos.col) && self.contains_row(pos.row)
    }

    pub fn width(&self) -> u64 {
        self.end.col.wrapping_sub(self.beg.col)
    }

    pub fn is_valid(&self) -> bool {
        self.beg.row <= self.end.row && self.beg.col <= self.end.col
    }
}

/// `XLSXCellType`: the `t` attribute of a cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellType {
    Unknown,
    Number,
    Boolean,
    SharedString,
    InlineString,
    Date,
    Error,
    FormulaString,
}

impl CellType {
    /// `ParseCellType`
    pub fn parse(text: &[u8]) -> Self {
        match text {
            b"n" => Self::Number,
            b"s" => Self::SharedString,
            b"str" => Self::FormulaString,
            b"d" => Self::Date,
            b"b" => Self::Boolean,
            b"e" => Self::Error,
            b"inlineStr" => Self::InlineString,
            [b'n', ..] => Self::Number,
            [b'd', ..] => Self::Date,
            [b'b', ..] => Self::Boolean,
            [b'e', ..] => Self::Error,
            _ => Self::Unknown,
        }
    }
}

/// `XLSXStyleSheet`: the type of a number in a cell of each style (`cellXfs`), by the style's index.
#[derive(Debug, Clone, Default)]
pub struct StyleSheet {
    pub formats: Vec<LogicalType>,
}

/// `XLSXCell`: a cell as the sniffers keep it.
#[derive(Debug, Clone)]
pub struct Cell {
    pub ty: CellType,
    pub pos: CellPos,
    pub data: String,
    pub style: u64,
}

impl Cell {
    pub fn new(ty: CellType, pos: CellPos, data: String, style: u64) -> Self {
        Self { ty, pos, data, style }
    }

    /// `GetPintailDBType`: the type of a column whose first data cell is this one.
    pub fn column_type(&self, all_varchar: bool, styles: &StyleSheet) -> Result<LogicalType> {
        if all_varchar {
            return Ok(LogicalType::VARCHAR);
        }
        if self.data.eq_ignore_ascii_case("true") || self.data.eq_ignore_ascii_case("false") {
            return Ok(LogicalType::BOOLEAN);
        }
        Ok(match self.ty {
            // a number's type is its style's: a date, a time, ... or a DOUBLE
            CellType::Number => usize::try_from(self.style)
                .ok()
                .and_then(|style| styles.formats.get(style))
                .cloned()
                .unwrap_or(LogicalType::DOUBLE),
            CellType::Boolean => LogicalType::BOOLEAN,
            CellType::SharedString | CellType::InlineString | CellType::FormulaString | CellType::Error => {
                LogicalType::VARCHAR
            }
            CellType::Date => LogicalType::DATE,
            CellType::Unknown => {
                return Err(Error::new(ErrorKind::Binder, "Unknown cell type in xlsx file"));
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions() {
        let mut pos = CellPos::new(1, 1);
        assert_eq!(pos.try_parse(b"AB12:"), Some(&b":"[..]));
        assert_eq!(pos, CellPos::new(12, 28));
        assert_eq!(pos.to_string(), "AB12");
        assert_eq!(CellPos::new(1, 16384).column_name(), "XFD");
        assert!(CellPos::new(1, 1).try_parse(b"a1").is_none());
    }

    #[test]
    fn ranges() {
        let mut range = CellRange::default();
        assert!(range.try_parse(b"B2:D").is_some());
        assert_eq!(range, CellRange::new(2, 2, MAX_CELL_ROWS, 4));
        assert!(range.try_parse(b"B2").is_none());
    }
}
