// Ported from pintaildb-excel src/excel/xlsx/zip_file.cpp (ZipFileWriter) @ 253b166, which writes with minizip-ng;
// this writes the zip format itself: each entry deflated as it is written, with a data descriptor after it, then
// the central directory (ZIP64 where sizes or offsets need it).

use std::io::Write;

use flate2::Compression;
use flate2::write::DeflateEncoder;
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_extension::OutputFile;

fn io_error(error: impl std::fmt::Display) -> Error {
    Error::new(ErrorKind::Io, format!("XLSX: failed to write the zip archive: {error}"))
}

/// The output, counting the bytes written to it.
struct Counting {
    out: std::io::BufWriter<OutputFile>,
    written: u64,
}

impl Write for Counting {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.out.write(bytes)?;
        self.written += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}

/// An entry written, as the central directory lists it.
struct Written {
    name: String,
    method: u16,
    flags: u16,
    crc: u32,
    compressed_size: u64,
    uncompressed_size: u64,
    local_header_offset: u64,
    directory: bool,
}

/// The entry being written.
struct Open {
    name: String,
    offset: u64,
    encoder: DeflateEncoder<Counting>,
    crc: flate2::Crc,
    /// the bytes written, uncompressed (`Crc::amount` counts only 32 bits of them)
    size: u64,
}

/// `ZipFileWriter`
pub struct ZipWriter {
    out: Option<Counting>,
    open: Option<Open>,
    entries: Vec<Written>,
}

/// 1980-01-01 00:00, the earliest DOS date
const DOS_TIME: u16 = 0;
const DOS_DATE: u16 = (1 << 5) | 1;
/// general purpose flags: sizes in a data descriptor after the data, names in UTF-8
const FLAG_DESCRIPTOR: u16 = 1 << 3;
const FLAG_UTF8: u16 = 1 << 11;
const VERSION: u16 = 20;
const VERSION_ZIP64: u16 = 45;

impl ZipWriter {
    /// Creates the archive at `path`.
    pub fn create(path: &str) -> Result<Self> {
        let out = OutputFile::create(path)?;
        Ok(Self {
            out: Some(Counting {
                out: std::io::BufWriter::with_capacity(1 << 16, out),
                written: 0,
            }),
            open: None,
            entries: Vec::new(),
        })
    }

    fn out(&mut self) -> &mut Counting {
        self.out.as_mut().expect("no entry is open")
    }

    fn local_header(&mut self, name: &str, method: u16, flags: u16) -> Result<u64> {
        let offset = self.out().written;
        let mut header = Vec::with_capacity(30 + name.len());
        header.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        header.extend_from_slice(&VERSION.to_le_bytes());
        header.extend_from_slice(&flags.to_le_bytes());
        header.extend_from_slice(&method.to_le_bytes());
        header.extend_from_slice(&DOS_TIME.to_le_bytes());
        header.extend_from_slice(&DOS_DATE.to_le_bytes());
        // crc and sizes: in the data descriptor (or none, for a directory)
        header.extend_from_slice(&[0; 12]);
        header.extend_from_slice(&(name.len() as u16).to_le_bytes());
        header.extend_from_slice(&0u16.to_le_bytes());
        header.extend_from_slice(name.as_bytes());
        self.out().write_all(&header).map_err(io_error)?;
        Ok(offset)
    }

    /// `AddDirectory`: an entry of no data whose name ends in '/'.
    pub fn add_directory(&mut self, name: &str) -> Result<()> {
        let offset = self.local_header(name, 0, FLAG_UTF8)?;
        self.entries.push(Written {
            name: name.to_string(),
            method: 0,
            flags: FLAG_UTF8,
            crc: 0,
            compressed_size: 0,
            uncompressed_size: 0,
            local_header_offset: offset,
            directory: true,
        });
        Ok(())
    }

    /// `BeginFile`: a deflated entry, written by [`Self::write`] until [`Self::end_file`].
    pub fn begin_file(&mut self, name: &str) -> Result<()> {
        assert!(self.open.is_none(), "an entry is open already");
        let offset = self.local_header(name, 8, FLAG_DESCRIPTOR | FLAG_UTF8)?;
        let out = self.out.take().expect("no entry is open");
        self.open = Some(Open {
            name: name.to_string(),
            offset,
            encoder: DeflateEncoder::new(out, Compression::default()),
            crc: flate2::Crc::new(),
            size: 0,
        });
        Ok(())
    }

    /// `Write`: bytes of the open entry.
    pub fn write(&mut self, bytes: &[u8]) -> Result<()> {
        let open = self.open.as_mut().expect("an entry is open");
        open.crc.update(bytes);
        open.size += bytes.len() as u64;
        open.encoder.write_all(bytes).map_err(io_error)
    }

    /// `EndFile`: the entry's data ends, and its data descriptor follows.
    pub fn end_file(&mut self) -> Result<()> {
        let open = self.open.take().expect("an entry is open");
        let start = open.offset;
        let crc = open.crc.sum();
        let uncompressed_size = open.size;
        let header_len = 30 + open.name.len() as u64;
        let mut out = open.encoder.finish().map_err(io_error)?;
        let compressed_size = out.written - start - header_len;
        let mut descriptor = Vec::with_capacity(24);
        descriptor.extend_from_slice(&0x0807_4b50u32.to_le_bytes());
        descriptor.extend_from_slice(&crc.to_le_bytes());
        if compressed_size > u64::from(u32::MAX) || uncompressed_size > u64::from(u32::MAX) {
            descriptor.extend_from_slice(&compressed_size.to_le_bytes());
            descriptor.extend_from_slice(&uncompressed_size.to_le_bytes());
        } else {
            descriptor.extend_from_slice(&(compressed_size as u32).to_le_bytes());
            descriptor.extend_from_slice(&(uncompressed_size as u32).to_le_bytes());
        }
        out.write_all(&descriptor).map_err(io_error)?;
        self.out = Some(out);
        self.entries.push(Written {
            name: open.name,
            method: 8,
            flags: FLAG_DESCRIPTOR | FLAG_UTF8,
            crc,
            compressed_size,
            uncompressed_size,
            local_header_offset: start,
            directory: false,
        });
        Ok(())
    }

    /// `CopyCurrentEntryFrom`: `entry` of another archive, its stored data `raw` copied as it is (no decompress and
    /// recompress), with its sizes and CRC in its local header.
    pub fn copy_raw(&mut self, entry: &crate::zip::Entry, mut raw: impl std::io::Read) -> Result<()> {
        assert!(self.open.is_none(), "an entry is open");
        let zip64 = entry.compressed_size >= u64::from(u32::MAX) || entry.uncompressed_size >= u64::from(u32::MAX);
        let flags = entry.flags & !FLAG_DESCRIPTOR;
        let out = self.out();
        let offset = out.written;
        let mut header = Vec::with_capacity(30 + entry.name.len() + 20);
        header.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        header.extend_from_slice(&(if zip64 { VERSION_ZIP64 } else { VERSION }).to_le_bytes());
        header.extend_from_slice(&flags.to_le_bytes());
        header.extend_from_slice(&entry.method.to_le_bytes());
        header.extend_from_slice(&DOS_TIME.to_le_bytes());
        header.extend_from_slice(&DOS_DATE.to_le_bytes());
        header.extend_from_slice(&entry.crc.to_le_bytes());
        if zip64 {
            header.extend_from_slice(&u32::MAX.to_le_bytes());
            header.extend_from_slice(&u32::MAX.to_le_bytes());
        } else {
            header.extend_from_slice(&(entry.compressed_size as u32).to_le_bytes());
            header.extend_from_slice(&(entry.uncompressed_size as u32).to_le_bytes());
        }
        header.extend_from_slice(&(entry.name.len() as u16).to_le_bytes());
        header.extend_from_slice(&(if zip64 { 20u16 } else { 0 }).to_le_bytes());
        header.extend_from_slice(entry.name.as_bytes());
        if zip64 {
            header.extend_from_slice(&1u16.to_le_bytes());
            header.extend_from_slice(&16u16.to_le_bytes());
            header.extend_from_slice(&entry.uncompressed_size.to_le_bytes());
            header.extend_from_slice(&entry.compressed_size.to_le_bytes());
        }
        out.write_all(&header).map_err(io_error)?;
        let copied = std::io::copy(&mut raw, out).map_err(io_error)?;
        if copied != entry.compressed_size {
            return Err(io_error(format!("entry \"{}\" is cut short", entry.name)));
        }
        self.entries.push(Written {
            name: entry.name.clone(),
            method: entry.method,
            flags,
            crc: entry.crc,
            compressed_size: entry.compressed_size,
            uncompressed_size: entry.uncompressed_size,
            local_header_offset: offset,
            directory: entry.name.ends_with('/'),
        });
        Ok(())
    }

    /// `Finalize`: the central directory, and the file completed.
    pub fn finalize(mut self) -> Result<()> {
        assert!(self.open.is_none(), "an entry is still open");
        let entries = std::mem::take(&mut self.entries);
        let out = self.out();
        let directory_offset = out.written;
        let mut directory = Vec::new();
        for entry in &entries {
            let mut zip64 = Vec::new();
            let mut field32 = |value: u64| -> u32 {
                if value >= u64::from(u32::MAX) {
                    zip64.extend_from_slice(&value.to_le_bytes());
                    u32::MAX
                } else {
                    value as u32
                }
            };
            let uncompressed = field32(entry.uncompressed_size);
            let compressed = field32(entry.compressed_size);
            let offset = field32(entry.local_header_offset);
            let extra = if zip64.is_empty() {
                Vec::new()
            } else {
                let mut extra = Vec::with_capacity(4 + zip64.len());
                extra.extend_from_slice(&1u16.to_le_bytes());
                extra.extend_from_slice(&(zip64.len() as u16).to_le_bytes());
                extra.extend_from_slice(&zip64);
                extra
            };
            let version = if extra.is_empty() { VERSION } else { VERSION_ZIP64 };
            directory.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            directory.extend_from_slice(&version.to_le_bytes());
            directory.extend_from_slice(&version.to_le_bytes());
            directory.extend_from_slice(&entry.flags.to_le_bytes());
            directory.extend_from_slice(&entry.method.to_le_bytes());
            directory.extend_from_slice(&DOS_TIME.to_le_bytes());
            directory.extend_from_slice(&DOS_DATE.to_le_bytes());
            directory.extend_from_slice(&entry.crc.to_le_bytes());
            directory.extend_from_slice(&compressed.to_le_bytes());
            directory.extend_from_slice(&uncompressed.to_le_bytes());
            directory.extend_from_slice(&(entry.name.len() as u16).to_le_bytes());
            directory.extend_from_slice(&(extra.len() as u16).to_le_bytes());
            // comment length, disk, internal attributes
            directory.extend_from_slice(&[0; 6]);
            // external attributes: MS-DOS directory bit for a directory
            let external: u32 = if entry.directory { 0x10 } else { 0 };
            directory.extend_from_slice(&external.to_le_bytes());
            directory.extend_from_slice(&offset.to_le_bytes());
            directory.extend_from_slice(entry.name.as_bytes());
            directory.extend_from_slice(&extra);
        }
        out.write_all(&directory).map_err(io_error)?;
        let directory_size = directory.len() as u64;
        let count = entries.len() as u64;
        let needs_zip64 =
            count >= 0xFFFF || directory_size >= u64::from(u32::MAX) || directory_offset >= u64::from(u32::MAX);
        let mut end = Vec::new();
        if needs_zip64 {
            let zip64_offset = out.written;
            end.extend_from_slice(&0x0606_4b50u32.to_le_bytes());
            end.extend_from_slice(&44u64.to_le_bytes());
            end.extend_from_slice(&VERSION_ZIP64.to_le_bytes());
            end.extend_from_slice(&VERSION_ZIP64.to_le_bytes());
            end.extend_from_slice(&[0; 8]);
            end.extend_from_slice(&count.to_le_bytes());
            end.extend_from_slice(&count.to_le_bytes());
            end.extend_from_slice(&directory_size.to_le_bytes());
            end.extend_from_slice(&directory_offset.to_le_bytes());
            // the locator
            end.extend_from_slice(&0x0706_4b50u32.to_le_bytes());
            end.extend_from_slice(&0u32.to_le_bytes());
            end.extend_from_slice(&zip64_offset.to_le_bytes());
            end.extend_from_slice(&1u32.to_le_bytes());
        }
        let count16 = count.min(0xFFFF) as u16;
        end.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        end.extend_from_slice(&[0; 4]);
        end.extend_from_slice(&count16.to_le_bytes());
        end.extend_from_slice(&count16.to_le_bytes());
        end.extend_from_slice(&(directory_size.min(u64::from(u32::MAX)) as u32).to_le_bytes());
        end.extend_from_slice(&(directory_offset.min(u64::from(u32::MAX)) as u32).to_le_bytes());
        end.extend_from_slice(&0u16.to_le_bytes());
        out.write_all(&end).map_err(io_error)?;
        let out = self.out.take().expect("no entry is open");
        let mut file = out.out.into_inner().map_err(|e| io_error(e.error()))?;
        file.flush().map_err(io_error)?;
        file.finish()
    }
}
