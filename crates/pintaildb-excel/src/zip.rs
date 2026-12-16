// Ported from pintaildb-excel src/excel/xlsx/zip_file.cpp (ZipFileReader) @ 253b166, which reads the archive with
// minizip-ng; this reads the zip format itself: the central directory, then an entry's data, inflated as it is read.

use std::io::{Read, Seek, SeekFrom};

use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_extension::InputFile as FileReader;

fn io_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Io, message)
}

const EOCD_SIGNATURE: u32 = 0x0605_4b50;
const ZIP64_LOCATOR_SIGNATURE: u32 = 0x0706_4b50;
const ZIP64_EOCD_SIGNATURE: u32 = 0x0606_4b50;
const CENTRAL_SIGNATURE: u32 = 0x0201_4b50;
const LOCAL_SIGNATURE: u32 = 0x0403_4b50;
/// the end of central directory record without its comment
const EOCD_SIZE: usize = 22;
/// a comment is at most 64 KiB
const EOCD_SEARCH: u64 = EOCD_SIZE as u64 + 0xFFFF;

const METHOD_STORED: u16 = 0;
const METHOD_DEFLATE: u16 = 8;

fn u16_at(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([data[at], data[at + 1]])
}

fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().expect("four bytes"))
}

fn u64_at(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().expect("eight bytes"))
}

/// An entry of the central directory.
#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub method: u16,
    pub flags: u16,
    pub crc: u32,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    local_header_offset: u64,
}

/// `ZipFileReader`: an archive, whose entries are read one at a time as streams.
pub struct ZipArchive {
    file: FileReader,
    entries: Vec<Entry>,
}

/// An entry opened for reading (`TryOpenEntry`): its bytes, uncompressed.
pub struct EntryReader {
    inner: Box<dyn Read + Send>,
    /// `GetEntryLen`: the uncompressed size the directory gives
    len: u64,
    /// `GetEntryPos`
    pos: u64,
}

impl ZipArchive {
    /// Opens the archive at `path` through the statement's file system.
    pub fn open(path: &str) -> Result<Self> {
        let mut file = FileReader::open(path)?;
        let entries =
            read_directory(&mut file).map_err(|e| io_error(format!("Failed to open zip for reading: {e}")))?;
        Ok(Self { file, entries })
    }

    /// `ListEntries`: the entries, in the order of the central directory.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The data of `entry` as it is stored (compressed), for a copy of it into another archive.
    pub fn raw_entry(&self, entry: &Entry) -> Result<impl Read + use<>> {
        Ok(self.data_start(entry)?.take(entry.compressed_size))
    }

    /// The file, at the start of the data of `entry`.
    fn data_start(&self, entry: &Entry) -> Result<FileReader> {
        let name = &entry.name;
        let mut file = self.file.clone();
        let mut header = [0u8; 30];
        file.seek(SeekFrom::Start(entry.local_header_offset))
            .and_then(|_| file.read_exact(&mut header))
            .map_err(|e| io_error(format!("Failed to read entry \"{name}\": {e}")))?;
        if u32_at(&header, 0) != LOCAL_SIGNATURE {
            return Err(io_error(format!("Failed to read entry \"{name}\": bad local header")));
        }
        let data_start =
            entry.local_header_offset + 30 + u64::from(u16_at(&header, 26)) + u64::from(u16_at(&header, 28));
        file.seek(SeekFrom::Start(data_start))
            .map_err(|e| io_error(format!("Failed to read entry \"{name}\": {e}")))?;
        Ok(file)
    }

    /// `TryOpenEntry`: the entry named `name`, the last one if there are several (per OOXML), or `None`.
    pub fn open_entry(&self, name: &str) -> Result<Option<EntryReader>> {
        let Some(entry) = self.entries.iter().rev().find(|entry| entry.name == name) else {
            return Ok(None);
        };
        if entry.flags & 1 != 0 {
            return Err(io_error(format!("Failed to open entry \"{name}\": it is encrypted")));
        }
        let file = self.data_start(entry)?;
        let compressed = std::io::BufReader::with_capacity(1 << 16, file.take(entry.compressed_size));
        let inner: Box<dyn Read + Send> = match entry.method {
            METHOD_STORED => Box::new(compressed),
            METHOD_DEFLATE => Box::new(flate2::bufread::DeflateDecoder::new(compressed)),
            method => {
                return Err(io_error(format!(
                    "Failed to open entry \"{name}\": compression method {method} is not supported"
                )));
            }
        };
        Ok(Some(EntryReader {
            inner,
            len: entry.uncompressed_size,
            pos: 0,
        }))
    }
}

impl EntryReader {
    /// An entry of `bytes`, which gives at most `step` of them at a time.
    #[cfg(test)]
    pub fn of_bytes(bytes: &[u8], step: usize) -> Self {
        struct Steps(std::io::Cursor<Vec<u8>>, usize);
        impl Read for Steps {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let len = buf.len().min(self.1);
                self.0.read(&mut buf[..len])
            }
        }
        Self {
            len: bytes.len() as u64,
            inner: Box::new(Steps(std::io::Cursor::new(bytes.to_vec()), step)),
            pos: 0,
        }
    }

    /// `GetEntryLen`.
    #[allow(dead_code)]
    pub fn len(&self) -> u64 {
        self.len
    }

    /// `GetEntryPos`.
    #[allow(dead_code)]
    pub fn pos(&self) -> u64 {
        self.pos
    }
}

impl Read for EntryReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.pos += read as u64;
        Ok(read)
    }
}

/// The entries of the central directory of the zip file `file`.
fn read_directory(file: &mut FileReader) -> std::io::Result<Vec<Entry>> {
    let invalid = |message: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, message.to_string());
    let size = file.size();
    if size < EOCD_SIZE as u64 {
        return Err(invalid("the file is too small to be a zip file"));
    }
    // the end of central directory record, searched from the end
    let tail_start = size.saturating_sub(EOCD_SEARCH);
    let mut tail = vec![0u8; usize::try_from(size - tail_start).unwrap_or(usize::MAX)];
    file.read_exact_at(&mut tail, tail_start)?;
    let eocd = (0..=tail.len() - EOCD_SIZE)
        .rev()
        .find(|&at| u32_at(&tail, at) == EOCD_SIGNATURE)
        .ok_or_else(|| invalid("no end of central directory"))?;
    let record = &tail[eocd..eocd + EOCD_SIZE];
    let mut count = u64::from(u16_at(record, 10));
    let mut directory_size = u64::from(u32_at(record, 12));
    let mut directory_offset = u64::from(u32_at(record, 16));
    // ZIP64: the locator just before the record points to the ZIP64 end of central directory record
    if eocd >= 20 && u32_at(&tail, eocd - 20) == ZIP64_LOCATOR_SIGNATURE {
        let zip64_offset = u64_at(&tail, eocd - 20 + 8);
        let mut zip64 = [0u8; 56];
        file.read_exact_at(&mut zip64, zip64_offset)?;
        if u32_at(&zip64, 0) != ZIP64_EOCD_SIGNATURE {
            return Err(invalid("bad ZIP64 end of central directory"));
        }
        count = u64_at(&zip64, 32);
        directory_size = u64_at(&zip64, 40);
        directory_offset = u64_at(&zip64, 48);
    }
    if directory_offset
        .checked_add(directory_size)
        .is_none_or(|end| end > size)
    {
        return Err(invalid("the central directory is past the end of the file"));
    }
    let mut directory = vec![0u8; usize::try_from(directory_size).unwrap_or(usize::MAX)];
    file.read_exact_at(&mut directory, directory_offset)?;

    let mut entries = Vec::with_capacity(usize::try_from(count).unwrap_or(0).min(1 << 16));
    let mut at = 0;
    while at + 46 <= directory.len() && u32_at(&directory, at) == CENTRAL_SIGNATURE {
        let header = &directory[at..at + 46];
        let flags = u16_at(header, 8);
        let method = u16_at(header, 10);
        let crc = u32_at(header, 16);
        let mut compressed_size = u64::from(u32_at(header, 20));
        let mut uncompressed_size = u64::from(u32_at(header, 24));
        let name_len = usize::from(u16_at(header, 28));
        let extra_len = usize::from(u16_at(header, 30));
        let comment_len = usize::from(u16_at(header, 32));
        let mut local_header_offset = u64::from(u32_at(header, 42));
        let name_start = at + 46;
        let extra_start = name_start + name_len;
        let end = extra_start + extra_len + comment_len;
        if end > directory.len() {
            return Err(invalid("a central directory entry is cut short"));
        }
        let name = String::from_utf8_lossy(&directory[name_start..extra_start]).into_owned();
        // the ZIP64 extra field holds, in order, the sizes and offset whose 32-bit fields are all ones
        let mut extra = &directory[extra_start..extra_start + extra_len];
        while extra.len() >= 4 {
            let id = u16_at(extra, 0);
            let len = usize::from(u16_at(extra, 2)).min(extra.len() - 4);
            let mut field = &extra[4..4 + len];
            if id == 0x0001 {
                for value in [&mut uncompressed_size, &mut compressed_size, &mut local_header_offset] {
                    if *value == u64::from(u32::MAX) && field.len() >= 8 {
                        *value = u64_at(field, 0);
                        field = &field[8..];
                    }
                }
            }
            extra = &extra[4 + len..];
        }
        entries.push(Entry {
            name,
            method,
            flags,
            crc,
            compressed_size,
            uncompressed_size,
            local_header_offset,
        });
        at = end;
    }
    Ok(entries)
}
