//! Files, through the host's file system: local files, and http, s3, ... where the host has them, with the
//! settings and permissions of the query that runs.

use crate::column::OwnedColumn;
use crate::host::{call_host, host};
use pintaildb_common::Result;
use pintaildb_extension_abi::{PtFile, PtStr, PtVector};
use std::io;

/// A file the host opened to read, closed when the last [`InputFile`] of it goes.
struct OpenFile(*mut PtFile);

// SAFETY: the host reads its files at offsets from any thread, several at a time (each read is on its own).
unsafe impl Send for OpenFile {}
// SAFETY: as above.
unsafe impl Sync for OpenFile {}

impl Drop for OpenFile {
    fn drop(&mut self) {
        // SAFETY: the host's file, closed once.
        unsafe { (host().file_close)(self.0) };
    }
}

/// A file opened to read, read as a stream (`Read` and `Seek`) or at offsets. A clone reads the same file from a
/// position of its own.
#[derive(Clone)]
pub struct InputFile {
    file: std::sync::Arc<OpenFile>,
    size: u64,
    position: u64,
}

impl InputFile {
    /// Opens `path` (the error is the host's "Cannot open file ...").
    pub fn open(path: &str) -> Result<InputFile> {
        let mut file: *mut PtFile = std::ptr::null_mut();
        call_host("open a file", |error| {
            // SAFETY: the path lives for the call; the host sets `file`.
            unsafe { (host().file_open)(PtStr::new(path), &mut file, error) }
        })?;
        let file = std::sync::Arc::new(OpenFile(file));
        // SAFETY: a file the host just opened.
        let size = unsafe { (host().file_size)(file.0) };
        Ok(InputFile {
            file,
            size,
            position: 0,
        })
    }

    /// The size of the file when it was opened.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Reads up to `buffer.len()` bytes from `offset`; fewer only at the end of the file.
    pub fn read_at(&self, buffer: &mut [u8], offset: u64) -> Result<usize> {
        let mut read = 0u64;
        call_host("read a file", |error| {
            // SAFETY: an open file, and a buffer of `len` writable bytes for the call.
            unsafe {
                (host().file_read_at)(
                    self.file.0,
                    offset,
                    buffer.as_mut_ptr(),
                    buffer.len() as u64,
                    &mut read,
                    error,
                )
            }
        })?;
        Ok(read as usize)
    }

    /// Fills `buffer` from `offset`; a file that ends first is the error of `read_exact`.
    pub fn read_exact_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        let mut done = 0;
        while done < buffer.len() {
            let read = self
                .read_at(&mut buffer[done..], offset + done as u64)
                .map_err(io::Error::other)?;
            if read == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            done += read;
        }
        Ok(())
    }
}

impl io::Read for InputFile {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.read_at(buffer, self.position).map_err(io::Error::other)?;
        self.position += read as u64;
        Ok(read)
    }
}

impl io::Seek for InputFile {
    fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
        let position = match to {
            io::SeekFrom::Start(offset) => Some(offset),
            io::SeekFrom::End(delta) => self.size.checked_add_signed(delta),
            io::SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
        };
        let Some(position) = position else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid seek to a negative or overflowing position",
            ));
        };
        self.position = position;
        Ok(position)
    }
}

/// A file created to write from its start. [`OutputFile::finish`] completes it (a remote file's upload); one
/// dropped unfinished is abandoned.
pub struct OutputFile {
    file: *mut PtFile,
    position: u64,
}

// SAFETY: as for `InputFile`.
unsafe impl Send for OutputFile {}

impl OutputFile {
    /// Creates `path` (replacing what is there).
    pub fn create(path: &str) -> Result<OutputFile> {
        let mut file: *mut PtFile = std::ptr::null_mut();
        call_host("create a file", |error| {
            // SAFETY: the path lives for the call; the host sets `file`.
            unsafe { (host().file_create)(PtStr::new(path), &mut file, error) }
        })?;
        Ok(OutputFile { file, position: 0 })
    }

    /// The bytes written so far.
    pub fn position(&self) -> u64 {
        self.position
    }

    /// Completes the file.
    pub fn finish(&mut self) -> Result<()> {
        call_host("finish a file", |error| {
            // SAFETY: a file the host created.
            unsafe { (host().file_finish)(self.file, error) }
        })
    }
}

impl io::Write for OutputFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        call_host("write a file", |error| {
            // SAFETY: a file the host created, and bytes that live for the call.
            unsafe { (host().file_write)(self.file, bytes.as_ptr(), bytes.len() as u64, error) }
        })
        .map_err(io::Error::other)?;
        self.position += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for OutputFile {
    fn drop(&mut self) {
        // SAFETY: the host's file, closed once.
        unsafe { (host().file_close)(self.file) };
    }
}

/// The files a glob pattern names (a path without a glob names itself if it is there).
pub fn glob(pattern: &str) -> Result<Vec<String>> {
    let mut vector: *mut PtVector = std::ptr::null_mut();
    call_host("glob", |error| {
        // SAFETY: the pattern lives for the call; the host sets `vector`.
        unsafe { (host().file_glob)(PtStr::new(pattern), &mut vector, error) }
    })?;
    // SAFETY: a vector the host gave the extension to free.
    let owned = unsafe { OwnedColumn::adopt(vector) };
    let column = owned.column()?;
    Ok((0..column.len())
        .filter_map(|row| column.text_at(row).map(str::to_string))
        .collect())
}

/// The size of what is at `path`, if anything is.
pub fn file_size(path: &str) -> Option<u64> {
    let mut size = 0u64;
    // SAFETY: the path lives for the call.
    unsafe { (host().file_exists)(PtStr::new(path), &mut size) }.then_some(size)
}

/// The [`pintaildb_extension_abi::keyword`] bits of `word`.
pub fn keyword_categories(word: &str) -> u32 {
    // SAFETY: the word lives for the call.
    unsafe { (host().keyword_categories)(PtStr::new(word)) }
}
