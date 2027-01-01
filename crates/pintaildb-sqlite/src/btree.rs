//! The b-trees of a SQLite database, which hold the rows of its tables, and the records their cells hold.
//!
//! A table's rows are in the leaves of its tree. A WITHOUT ROWID table is an index tree, which has rows in its inner
//! pages as well.

use std::borrow::Cow;

use pintaildb_common::Result;

use crate::file::{SqliteFile, be_u16, be_u32};

/// How deep a tree can be: SQLite's own limit.
const MAX_DEPTH: usize = 20;
/// How much of a table is read at once where its pages lie next to each other.
const READ_AT_ONCE: usize = 1 << 20;

const INNER_INDEX: u8 = 2;
const INNER_TABLE: u8 = 5;
const LEAF_INDEX: u8 = 10;
const LEAF_TABLE: u8 = 13;

/// A varint at `at`, and where what follows it starts.
fn varint(bytes: &[u8], at: usize) -> Option<(u64, usize)> {
    let mut value = 0u64;
    for index in 0..8 {
        let byte = *bytes.get(at + index)?;
        value = value << 7 | u64::from(byte & 0x7f);
        if byte < 0x80 {
            return Some((value, at + index + 1));
        }
    }
    Some((value << 8 | u64::from(*bytes.get(at + 8)?), at + 9))
}

/// A value as a record stores it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Stored<'a> {
    Null,
    Integer(i64),
    Real(f64),
    /// in the encoding of the database
    Text(&'a [u8]),
    Blob(&'a [u8]),
}

/// How many bytes a value of a serial type takes; `None` for a type there is not.
fn serial_size(serial: u64) -> Option<usize> {
    Some(match serial {
        0 | 8 | 9 => 0,
        1..=4 => serial as usize,
        5 => 6,
        6 | 7 => 8,
        10 | 11 => return None,
        _ => usize::try_from((serial - 12) / 2).ok()?,
    })
}

fn stored(serial: u64, bytes: &[u8]) -> Stored<'_> {
    match serial {
        0 => Stored::Null,
        8 => Stored::Integer(0),
        9 => Stored::Integer(1),
        7 => {
            let bits = u64::from_be_bytes(bytes.try_into().expect("eight bytes"));
            let value = f64::from_bits(bits);
            // SQLite has no NaN: it reads one as NULL
            if value.is_nan() {
                Stored::Null
            } else {
                Stored::Real(value)
            }
        }
        1..=6 => {
            let sign = if bytes[0] >= 0x80 { -1 } else { 0 };
            Stored::Integer(bytes.iter().fold(sign, |value, &byte| value << 8 | i64::from(byte)))
        }
        _ if serial.is_multiple_of(2) => Stored::Blob(bytes),
        _ => Stored::Text(bytes),
    }
}

/// The parts of a page every kind has.
struct Page<'a> {
    bytes: &'a [u8],
    kind: u8,
    cells: usize,
    /// where the pointers to the cells start
    pointers: usize,
    right_child: Option<u32>,
}

impl<'a> Page<'a> {
    fn parse(file: &SqliteFile, number: u32, bytes: &'a [u8]) -> Result<Page<'a>> {
        // page 1 starts with the header of the file
        let start = if number == 1 { 100 } else { 0 };
        let kind = bytes[start];
        let inner = matches!(kind, INNER_INDEX | INNER_TABLE);
        if !inner && !matches!(kind, LEAF_INDEX | LEAF_TABLE) {
            return Err(file.corrupt(format!("page {number} is no page of a table")));
        }
        let page = Page {
            bytes,
            kind,
            cells: usize::from(be_u16(bytes, start + 3).unwrap_or(0)),
            pointers: start + if inner { 12 } else { 8 },
            right_child: if inner { be_u32(bytes, start + 8) } else { None },
        };
        if page.pointers + 2 * page.cells > file.usable() {
            return Err(file.corrupt(format!("page {number} has more rows than fit")));
        }
        Ok(page)
    }

    fn cell(&self, index: usize) -> usize {
        usize::from(be_u16(self.bytes, self.pointers + 2 * index).unwrap_or(u16::MAX))
    }

    fn children(&self, file: &SqliteFile) -> Result<Vec<u32>> {
        let mut children = Vec::with_capacity(self.cells + 1);
        for index in 0..self.cells {
            children.push(be_u32(self.bytes, self.cell(index)));
        }
        children.push(self.right_child);
        children
            .into_iter()
            .collect::<Option<Vec<u32>>>()
            .ok_or_else(|| file.corrupt("an inner page is cut off"))
    }
}

/// Pages next to each other in a tree that is walked, from the last to the first.
struct Level {
    pages: Vec<u32>,
    /// known once one was read, as all leaves are at the same depth
    leaves: bool,
}

/// Walks the rows of a tree in order (an inner page's own rows come before those of its children).
pub struct Rows {
    /// whether it is the tree of a WITHOUT ROWID table
    index: bool,
    levels: Vec<Level>,
    visited: u32,
    /// pages with rows: `count` from page `first` on
    buffer: Vec<u8>,
    first: u32,
    count: usize,
    /// the page and the cell in it that come next
    page: usize,
    cell: usize,
    overflow: Vec<u8>,
    /// the overflow pages read so far
    overflow_pages: u32,
}

/// One row: its rowid and its record.
pub struct Row<'a> {
    pub rowid: i64,
    record: Cell<'a>,
}

/// The bytes of a cell: those in its page, and the page with the rest.
struct Cell<'a> {
    local: &'a [u8],
    size: usize,
    overflow_page: u32,
    overflow: &'a mut Vec<u8>,
    overflow_pages: &'a mut u32,
}

impl Cell<'_> {
    /// The first `needed` bytes of the record.
    fn prefix(&mut self, file: &SqliteFile, needed: usize) -> Result<&[u8]> {
        if needed <= self.local.len() {
            return Ok(self.local);
        }
        if needed > self.size {
            return Err(file.corrupt("a row is cut off"));
        }
        if self.overflow.is_empty() {
            self.overflow.extend_from_slice(self.local);
        }
        while self.overflow.len() < needed {
            // each page belongs to one row, which is read once: more would let a small file cause endless work
            *self.overflow_pages += 1;
            if *self.overflow_pages > file.pages_there() {
                return Err(file.corrupt("rows share the pages of their long values"));
            }
            let page = file.page(self.overflow_page)?;
            self.overflow_page = be_u32(&page, 0).unwrap_or(0);
            let take = (self.size - self.overflow.len()).min(file.usable() - 4);
            self.overflow.extend_from_slice(&page[4..4 + take]);
        }
        Ok(self.overflow)
    }
}

impl Row<'_> {
    /// Calls `value` with each of the values at `wanted` (ascending places in the record) and its index in `wanted`;
    /// with `None` for one the record is too short for, as it is older than the column.
    pub fn values(
        &mut self,
        file: &SqliteFile,
        wanted: &[usize],
        mut value: impl FnMut(usize, Option<Stored<'_>>) -> Result<()>,
    ) -> Result<()> {
        if wanted.is_empty() {
            return Ok(());
        }
        let damaged = || file.corrupt("a row has no valid header");
        let start = self.record.size.min(9);
        let (header_size, first) = varint(self.record.prefix(file, start)?, 0).ok_or_else(damaged)?;
        let header_size = usize::try_from(header_size).map_err(|_| damaged())?;
        let header: Cow<'_, [u8]> = if header_size <= self.record.local.len() {
            Cow::Borrowed(self.record.local.get(..header_size).ok_or_else(damaged)?)
        } else {
            Cow::Owned(self.record.prefix(file, header_size)?[..header_size].to_vec())
        };
        let (mut at, mut offset, mut column) = (first, header_size, 0);
        for (index, &place) in wanted.iter().enumerate() {
            let mut found = None;
            while column <= place && at < header.len() {
                let (serial, next) = varint(&header, at).ok_or_else(damaged)?;
                let size = serial_size(serial).ok_or_else(damaged)?;
                if column == place {
                    found = Some((serial, offset, size));
                }
                at = next;
                offset = offset.checked_add(size).ok_or_else(damaged)?;
                column += 1;
            }
            match found {
                Some((serial, start, size)) => {
                    let end = start.checked_add(size).ok_or_else(damaged)?;
                    let bytes = &self.record.prefix(file, end)?[start..end];
                    value(index, Some(stored(serial, bytes)))?;
                }
                None => value(index, None)?,
            }
        }
        Ok(())
    }
}

impl Rows {
    pub fn new(root: u32, index: bool) -> Rows {
        Rows {
            index,
            levels: vec![Level {
                pages: vec![root],
                leaves: false,
            }],
            visited: 0,
            buffer: Vec::new(),
            first: 0,
            count: 0,
            page: 0,
            cell: 0,
            overflow: Vec::new(),
            overflow_pages: 0,
        }
    }

    /// Reads the next pages with rows; `false` at the end of the tree.
    fn load(&mut self, file: &SqliteFile) -> Result<bool> {
        self.page = 0;
        self.cell = 0;
        self.count = 0;
        loop {
            let depth = self.levels.len();
            let Some(level) = self.levels.last_mut() else {
                return Ok(false);
            };
            let Some(first) = level.pages.pop() else {
                self.levels.pop();
                continue;
            };
            let mut count = 1;
            if level.leaves && file.in_main_file(first) {
                let most = (READ_AT_ONCE / file.page_size()).max(1);
                while count < most
                    && level.pages.last().is_some_and(|&next| {
                        u64::from(next) == u64::from(first) + count as u64 && file.in_main_file(next)
                    })
                {
                    level.pages.pop();
                    count += 1;
                }
            }
            // each page is in one tree once: more are a circle
            self.visited = self.visited.saturating_add(count as u32);
            if self.visited > file.pages_there() || depth > MAX_DEPTH {
                return Err(file.corrupt("the pages of a table form a circle"));
            }
            file.read_pages(first, count, &mut self.buffer)?;
            self.first = first;
            self.count = count;
            if level.leaves {
                return Ok(true);
            }
            let page = Page::parse(file, first, &self.buffer)?;
            if page.right_child.is_none() {
                level.leaves = true;
                return Ok(true);
            }
            let mut pages = page.children(file)?;
            pages.reverse();
            self.levels.push(Level { pages, leaves: false });
            if self.index {
                return Ok(true);
            }
        }
    }

    /// Moves to the next page with a row left; `false` at the end.
    fn advance(&mut self, file: &SqliteFile) -> Result<bool> {
        loop {
            while self.page < self.count {
                if self.cell < self.current(file)?.cells {
                    return Ok(true);
                }
                self.page += 1;
                self.cell = 0;
            }
            if !self.load(file)? {
                return Ok(false);
            }
        }
    }

    fn current(&self, file: &SqliteFile) -> Result<Page<'_>> {
        let number = self.first + self.page as u32;
        let start = self.page * file.page_size();
        let page = Page::parse(file, number, &self.buffer[start..start + file.page_size()])?;
        let fits = match page.kind {
            LEAF_TABLE => !self.index,
            LEAF_INDEX | INNER_INDEX => self.index,
            _ => false,
        };
        if !fits {
            return Err(file.corrupt(format!("page {number} is of another kind than its table")));
        }
        Ok(page)
    }

    /// Goes past up to `most` rows without reading them, and gives how many.
    pub fn skip(&mut self, file: &SqliteFile, most: usize) -> Result<usize> {
        let mut rows = 0;
        while rows < most && self.advance(file)? {
            let left = self.current(file)?.cells - self.cell;
            let take = left.min(most - rows);
            self.cell += take;
            rows += take;
        }
        Ok(rows)
    }

    pub fn next(&mut self, file: &SqliteFile) -> Result<Option<Row<'_>>> {
        if !self.advance(file)? {
            return Ok(None);
        }
        let mut overflow = std::mem::take(&mut self.overflow);
        overflow.clear();
        self.overflow = overflow;
        let cell = self.cell;
        self.cell += 1;
        let number = self.first + self.page as u32;
        let page_start = self.page * file.page_size();
        let bytes = &self.buffer[page_start..page_start + file.usable()];
        let page = Page::parse(file, number, bytes)?;
        let damaged = || file.corrupt(format!("a row on page {number} is cut off"));
        let mut at = page.cell(cell);
        if page.right_child.is_some() {
            at += 4;
        }
        let (size, next) = varint(bytes, at).ok_or_else(damaged)?;
        let (rowid, start) = if self.index {
            (0, next)
        } else {
            varint(bytes, next).ok_or_else(damaged)?
        };
        // a record is not longer than the database
        let size = usize::try_from(size)
            .ok()
            .filter(|&size| size as u64 <= u64::from(file.pages_there()) * file.page_size() as u64)
            .ok_or_else(damaged)?;
        let usable = file.usable();
        let most = if self.index {
            (usable - 12) * 64 / 255 - 23
        } else {
            usable - 35
        };
        let local = if size <= most {
            size
        } else {
            let least = (usable - 12) * 32 / 255 - 23;
            let fitting = least + (size - least) % (usable - 4);
            if fitting <= most { fitting } else { least }
        };
        let overflow_page = if local < size {
            be_u32(bytes, start + local).ok_or_else(damaged)?
        } else {
            0
        };
        Ok(Some(Row {
            rowid: rowid.cast_signed(),
            record: Cell {
                local: bytes.get(start..start + local).ok_or_else(damaged)?,
                size,
                overflow_page,
                overflow: &mut self.overflow,
                overflow_pages: &mut self.overflow_pages,
            },
        }))
    }
}

/// About how many rows a tree has, from the first page of each level.
pub fn estimate_rows(file: &SqliteFile, root: u32) -> Result<u64> {
    let mut number = root;
    let mut rows = 1u64;
    for _ in 0..MAX_DEPTH {
        let bytes = file.page(number)?;
        let page = Page::parse(file, number, &bytes)?;
        if page.right_child.is_none() {
            return Ok(rows.saturating_mul(page.cells as u64));
        }
        let children = page.children(file)?;
        rows = rows.saturating_mul(children.len() as u64);
        number = children[0];
    }
    Err(file.corrupt("the pages of a table form a circle"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varints() {
        assert_eq!(varint(&[0x7f], 0), Some((127, 1)));
        assert_eq!(varint(&[0x81, 0x00], 0), Some((128, 2)));
        assert_eq!(varint(&[0xff; 9], 0), Some((u64::MAX, 9)));
        assert_eq!(varint(&[0xff; 8], 0), None);
        assert_eq!(varint(&[], 0), None);
    }

    #[test]
    fn integers_of_every_size() {
        assert_eq!(stored(1, &[0xff]), Stored::Integer(-1));
        assert_eq!(stored(2, &[0x01, 0x00]), Stored::Integer(256));
        assert_eq!(stored(3, &[0x80, 0, 0]), Stored::Integer(-8_388_608));
        assert_eq!(stored(6, &i64::MIN.to_be_bytes()), Stored::Integer(i64::MIN));
        assert_eq!(stored(7, &f64::NAN.to_be_bytes()), Stored::Null);
        assert_eq!(serial_size(10), None);
        assert_eq!(serial_size(13), Some(0));
    }
}
