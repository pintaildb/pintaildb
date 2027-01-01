//! A SQLite database file and its pages (<https://www.sqlite.org/fileformat2.html>): the header, the write-ahead log
//! beside it, and whether another program changed the file since it was opened.
//!
//! The file is read without SQLite's locks, so a reader has to notice a writer: [`SqliteFile::check_unchanged`] says
//! whether the pages read so far are those of the moment the file was opened, and a scan asks before it gives rows on.

use std::collections::HashMap;

use pintaildb_common::file_system::{FileSystem, is_remote};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::execution::file_system::{FileReader, file_system, opener, with_database_files};

pub const MAGIC: &[u8; 16] = b"SQLite format 3\0";
/// The first bytes of a rollback journal that has something to roll back.
const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
const HEADER_SIZE: usize = 100;
const WAL_HEADER_SIZE: usize = 32;
const FRAME_HEADER_SIZE: usize = 24;
/// How often a file that changes while it is opened is opened again.
const OPEN_ATTEMPTS: usize = 20;
const OPEN_WAIT: std::time::Duration = std::time::Duration::from_millis(25);

pub fn io_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Io, message)
}

pub fn be_u16(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

pub fn be_u32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

/// The encoding of the texts of a database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextEncoding {
    Utf8,
    Utf16Le,
    Utf16Be,
}

/// The size and time of the file, which change when it is written.
type Stamp = Option<(u64, Option<std::time::SystemTime>)>;

/// What of the write-ahead log counts: for each page, where its newest committed copy is.
struct Wal {
    reader: FileReader,
    header: [u8; WAL_HEADER_SIZE],
    pages: HashMap<u32, u64>,
    /// the pages of the database after the last commit
    page_count: u32,
}

/// An open SQLite database, as it was when it was opened.
pub struct SqliteFile {
    path: String,
    /// where its log and its journal are: beside the file itself, not beside a link to it
    real_path: String,
    reader: FileReader,
    /// the header in the file, whose change counter goes up with each transaction outside a log
    header: [u8; HEADER_SIZE],
    stamp: Stamp,
    wal: Option<Wal>,
    /// the size of the log when it was opened, whether or not it counts
    log_size: u64,
    page_size: usize,
    /// the bytes of a page that hold content
    usable: usize,
    page_count: u32,
    /// the pages that are there: a damaged file can claim more
    pages_there: u32,
    encoding: TextEncoding,
}

/// Why opening did not work.
enum Failure {
    /// another program is writing: trying again may help
    Busy(Error),
    Error(Error),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Failure {
        Failure::Error(error)
    }
}

impl SqliteFile {
    pub fn open(path: &str) -> Result<SqliteFile> {
        let mut attempt = 1;
        loop {
            match Self::try_open(path) {
                Ok(file) => return Ok(file),
                Err(Failure::Error(error)) => return Err(error),
                Err(Failure::Busy(error)) if attempt == OPEN_ATTEMPTS => return Err(error),
                Err(Failure::Busy(_)) => {
                    attempt += 1;
                    std::thread::sleep(OPEN_WAIT);
                }
            }
        }
    }

    fn try_open(path: &str) -> std::result::Result<SqliteFile, Failure> {
        let stamp = stamp(path);
        let reader = FileReader::open_sqlite(path)?;
        let mut header = [0u8; HEADER_SIZE];
        let not_sqlite = || io_error(format!("The file \"{path}\" is not a SQLite database"));
        if reader.size() < HEADER_SIZE as u64 {
            return Err(not_sqlite().into());
        }
        reader
            .read_exact_at(&mut header, 0)
            .map_err(|e| io_error(format!("Cannot read \"{path}\": {e}")))?;
        if &header[..16] != MAGIC {
            return Err(not_sqlite().into());
        }
        let page_size = match be_u16(&header, 16) {
            Some(1) => 65536,
            Some(size) if size >= 512 && size.is_power_of_two() => usize::from(size),
            _ => return Err(corrupt_file(path, "its page size is not valid").into()),
        };
        let usable = page_size - usize::from(header[20]);
        if usable < 480 {
            return Err(corrupt_file(path, "its pages have too little room").into());
        }
        if header[19] > 2 {
            return Err(io_error(format!(
                "The SQLite database \"{path}\" has a newer file format ({}), which cannot be read",
                header[19]
            ))
            .into());
        }
        let real_path = real_path(path);
        check_journal(path, &real_path)?;
        let log_size = size_beside(&format!("{real_path}-wal"))?;
        // only a database in WAL mode has a log that counts
        let wal = if header[19] == 2 {
            Wal::open(&real_path, page_size)?
        } else {
            None
        };
        let in_header = be_u32(&header, 28).unwrap_or(0);
        // the size in the header counts if the last writer knew of it
        let page_count = match &wal {
            Some(wal) => wal.page_count,
            None if in_header != 0 && header[24..28] == header[92..96] => in_header,
            None => u32::try_from(reader.size() / page_size as u64).unwrap_or(u32::MAX),
        };
        // the log has copies of pages, and those that are new since it was last copied into the file
        let there = reader.size() / page_size as u64 + wal.as_ref().map_or(0, |wal| wal.pages.len() as u64);
        let pages_there = u32::try_from(there).unwrap_or(u32::MAX).min(page_count);
        let mut file = SqliteFile {
            path: path.to_string(),
            real_path,
            reader,
            header,
            stamp,
            wal,
            log_size,
            page_size,
            usable,
            page_count,
            pages_there,
            encoding: TextEncoding::Utf8,
        };
        // the header of page 1 as the log has it
        let first = file.page(1)?;
        file.encoding = match be_u32(&first, 56) {
            // 0: a database without a table yet
            Some(0 | 1) => TextEncoding::Utf8,
            Some(2) => TextEncoding::Utf16Le,
            Some(3) => TextEncoding::Utf16Be,
            _ => return Err(corrupt_file(path, "its text encoding is not valid").into()),
        };
        if file.is_unchanged() {
            Ok(file)
        } else {
            Err(Failure::Busy(changed(path)))
        }
    }

    pub fn path(&self) -> &str {
        &self.path
    }
    pub fn usable(&self) -> usize {
        self.usable
    }
    pub fn page_size(&self) -> usize {
        self.page_size
    }
    /// How many different pages can be read. What walks pages ends after so many: the size the file claims would let
    /// a small damaged one cause endless work.
    pub fn pages_there(&self) -> u32 {
        self.pages_there
    }
    pub fn encoding(&self) -> TextEncoding {
        self.encoding
    }

    pub fn corrupt(&self, what: impl std::fmt::Display) -> Error {
        // what looks damaged may be pages of different moments
        if self.is_unchanged() {
            corrupt_file(&self.path, what)
        } else {
            changed(&self.path)
        }
    }

    pub fn page(&self, number: u32) -> Result<Vec<u8>> {
        let mut page = Vec::new();
        self.read_pages(number, 1, &mut page)?;
        Ok(page)
    }

    /// Whether page `number` is read from the database file, not from its log.
    pub fn in_main_file(&self, number: u32) -> bool {
        self.wal.as_ref().is_none_or(|wal| !wal.pages.contains_key(&number))
    }

    /// Reads `count` pages from page `first` on into `buffer`. More than one have to be in the main file.
    pub fn read_pages(&self, first: u32, count: usize, buffer: &mut Vec<u8>) -> Result<()> {
        let last = u64::from(first) + count as u64 - 1;
        if first == 0 || last > u64::from(self.page_count) {
            return Err(self.corrupt(format!("it refers to page {last} of {}", self.page_count)));
        }
        buffer.clear();
        buffer.resize(self.page_size * count, 0);
        let in_log = self
            .wal
            .as_ref()
            .and_then(|wal| Some((&wal.reader, *wal.pages.get(&first)?)));
        let (reader, offset) = match in_log {
            Some(place) => place,
            None => (&self.reader, u64::from(first - 1) * self.page_size as u64),
        };
        reader
            .read_exact_at(buffer, offset)
            .map_err(|e| self.corrupt(format!("page {first} cannot be read: {e}")))
    }

    /// An error if another program changed the file since it was opened, so that what was read may be of different
    /// moments. New transactions in the log do not count: this reader does not look at them.
    pub fn check_unchanged(&self) -> Result<()> {
        if self.is_unchanged() {
            Ok(())
        } else {
            Err(changed(&self.path))
        }
    }

    pub fn is_unchanged(&self) -> bool {
        if is_remote(&self.path) {
            // the file system checks the version of a remote file with each read
            return true;
        }
        // a log that starts over writes a new header
        let same_log = self.wal.as_ref().is_none_or(|wal| {
            let mut header = [0u8; WAL_HEADER_SIZE];
            wal.reader.read_exact_at(&mut header, 0).is_ok() && header == wal.header
        });
        let mut header = [0u8; HEADER_SIZE];
        same_log
            && self.reader.read_exact_at(&mut header, 0).is_ok()
            && header == self.header
            && stamp(&self.path) == self.stamp
    }

    /// Whether this is still the newest state of the database: unchanged, and no newer transactions in the log.
    pub fn is_newest(&self) -> bool {
        !is_remote(&self.path)
            && self.is_unchanged()
            && size_beside(&format!("{}-wal", self.real_path)).is_ok_and(|size| size == self.log_size)
            && check_journal(&self.path, &self.real_path).is_ok()
    }
}

fn stamp(path: &str) -> Stamp {
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.len(), metadata.modified().ok()))
}

fn real_path(path: &str) -> String {
    if is_remote(path) {
        return path.to_string();
    }
    std::fs::canonicalize(path).map_or_else(|_| path.to_string(), |real| real.to_string_lossy().into_owned())
}

/// The size of a log or journal beside a database that may be read, 0 if there is none. One that may not be read is
/// not taken for none: that would leave out what it holds.
fn size_beside(path: &str) -> Result<u64> {
    if is_remote(path) {
        return Ok(file_system().stats(path, &*opener())?.map_or(0, |stats| stats.size));
    }
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(metadata.len()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(io_error(format!("Cannot read \"{path}\": {error}"))),
    }
}

/// The failure to open a log or journal that was there: it may be gone again, unless reading it is not allowed.
fn beside_failure(error: Error) -> Failure {
    if error.kind == ErrorKind::Permission {
        Failure::Error(error)
    } else {
        Failure::Busy(error)
    }
}

fn corrupt_file(path: &str, what: impl std::fmt::Display) -> Error {
    io_error(format!("The SQLite database \"{path}\" is damaged: {what}"))
}

fn changed(path: &str) -> Error {
    io_error(format!(
        "The SQLite database \"{path}\" was changed by another program while it was read. Run the query again"
    ))
}

/// A journal that has something to roll back: a transaction is being written, or was cut off. Either way the database
/// file may hold a part of it.
fn check_journal(path: &str, real_path: &str) -> std::result::Result<(), Failure> {
    let journal = format!("{real_path}-journal");
    if size_beside(&journal)? < JOURNAL_MAGIC.len() as u64 {
        return Ok(());
    }
    let busy = || {
        Failure::Busy(io_error(format!(
            "The SQLite database \"{path}\" has an unfinished transaction in \"{journal}\": another program is writing \
             to it, or was stopped while it did. In the second case, open the database once with SQLite, which \
             repairs it"
        )))
    };
    let mut magic = [0u8; 8];
    let reader = with_database_files(|| FileReader::open(&journal)).map_err(beside_failure)?;
    match reader.read_exact_at(&mut magic, 0) {
        Ok(()) if magic != JOURNAL_MAGIC => Ok(()),
        _ => Err(busy()),
    }
}

/// The checksum of the log over `bytes`, continued from `sum`.
fn checksum(mut sum: (u32, u32), bytes: &[u8], big_endian: bool) -> (u32, u32) {
    let word = |bytes: &[u8]| {
        let bytes: [u8; 4] = bytes.try_into().expect("four bytes");
        if big_endian {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        }
    };
    for pair in bytes.chunks_exact(8) {
        sum.0 = sum.0.wrapping_add(word(&pair[..4])).wrapping_add(sum.1);
        sum.1 = sum.1.wrapping_add(word(&pair[4..])).wrapping_add(sum.0);
    }
    sum
}

impl Wal {
    /// The log of the database at `path`; `None` if there is none or no transaction of it counts.
    fn open(path: &str, page_size: usize) -> std::result::Result<Option<Wal>, Failure> {
        let log = format!("{path}-wal");
        if size_beside(&log)? < WAL_HEADER_SIZE as u64 {
            return Ok(None);
        }
        let reader = with_database_files(|| FileReader::open(&log)).map_err(beside_failure)?;
        let failed = |e: std::io::Error| Failure::Busy(io_error(format!("Cannot read \"{log}\": {e}")));
        let mut header = [0u8; WAL_HEADER_SIZE];
        reader.read_exact_at(&mut header, 0).map_err(failed)?;
        let word = |at: usize| be_u32(&header, at).expect("within the header");
        let big_endian = match word(0) {
            0x377f_0682 => false,
            0x377f_0683 => true,
            _ => return Ok(None),
        };
        let mut sum = checksum((0, 0), &header[..24], big_endian);
        if sum != (word(24), word(28)) {
            return Ok(None);
        }
        if word(4) != 3_007_000 || word(8) as usize != page_size {
            return Err(io_error(format!("The log \"{log}\" does not fit its SQLite database")).into());
        }
        let frame_size = FRAME_HEADER_SIZE + page_size;
        let frames = (reader.size() - WAL_HEADER_SIZE as u64) / frame_size as u64;
        let mut pages = HashMap::new();
        // the pages of a transaction whose commit has not come yet
        let mut open = Vec::new();
        let mut page_count = 0;
        // frames are read about a megabyte at a time
        let at_once = ((1 << 20) / frame_size).max(1) as u64;
        let mut buffer = Vec::new();
        let mut next = 0;
        'log: while next < frames {
            let count = at_once.min(frames - next);
            buffer.resize(frame_size * count as usize, 0);
            let start = WAL_HEADER_SIZE as u64 + next * frame_size as u64;
            reader.read_exact_at(&mut buffer, start).map_err(failed)?;
            for (index, frame) in buffer.chunks_exact(frame_size).enumerate() {
                let word = |at: usize| be_u32(frame, at).expect("within the frame");
                // a frame of the log before it started over ends what counts
                if frame[8..16] != header[16..24] {
                    break 'log;
                }
                sum = checksum(sum, &frame[..8], big_endian);
                sum = checksum(sum, &frame[FRAME_HEADER_SIZE..], big_endian);
                if sum != (word(16), word(20)) {
                    break 'log;
                }
                let offset = start + (index * frame_size + FRAME_HEADER_SIZE) as u64;
                open.push((word(0), offset));
                if word(4) != 0 {
                    page_count = word(4);
                    pages.extend(open.drain(..));
                }
            }
            next += count;
        }
        Ok((page_count != 0).then_some(Wal {
            reader,
            header,
            pages,
            page_count,
        }))
    }
}
