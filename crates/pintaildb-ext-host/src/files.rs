//! Files for the extension, through the file system of the statement that runs (local files, and http, s3, ...
//! where PintailDB has them).

use crate::{guarded, text, vector};
use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::Vector;
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::execution::file_system::{FileReader, OutputFile, file_stats, try_glob};
use pintaildb_extension::host::report;
use pintaildb_extension_abi::{PtError, PtFile, PtStr, PtVector};
use std::io::{Read, Seek, SeekFrom, Write};

/// What a `pintaildb_ext_file *` points to.
enum HostFile {
    Read(FileReader),
    Write(OutputFile),
}

/// Runs `f`, reporting its error through `error`.
///
/// # Safety
///
/// `error` is null or the extension's sink for this call.
unsafe fn reported(error: *const PtError, f: impl FnOnce() -> Result<()>) -> bool {
    match guarded(Err(Error::new(ErrorKind::Internal, "a file function panicked")), f) {
        Ok(()) => true,
        Err(e) => {
            // SAFETY: the caller's promise.
            unsafe { report(error, &e) };
            false
        }
    }
}

/// The file behind a pointer the extension passes.
///
/// # Safety
///
/// `file` is null or a file the host opened for the extension, not closed yet, used by one thread at a time.
unsafe fn file_of<'a>(file: *mut PtFile) -> Result<&'a mut HostFile> {
    // SAFETY: the caller's promise.
    unsafe { file.cast::<HostFile>().as_mut() }
        .ok_or_else(|| Error::new(ErrorKind::Internal, "the extension passed no file"))
}

/// A file to read from, shared: the reads at offsets of several threads may reach it at once.
///
/// # Safety
///
/// `file` is null or a file the host opened for the extension, not closed yet, which no call writes to meanwhile.
unsafe fn shared_file<'a>(file: *mut PtFile) -> Result<&'a HostFile> {
    const _: () = {
        const fn shared<T: Sync>() {}
        shared::<HostFile>();
    };
    // SAFETY: the caller's promise.
    unsafe { file.cast::<HostFile>().as_ref() }
        .ok_or_else(|| Error::new(ErrorKind::Internal, "the extension passed no file"))
}

fn give(file: HostFile, out: *mut *mut PtFile) -> Result<()> {
    // SAFETY: the extension's out pointer for the call.
    let Some(out) = (unsafe { out.as_mut() }) else {
        return Err(Error::new(
            ErrorKind::Internal,
            "the extension passed nowhere for the file",
        ));
    };
    *out = Box::into_raw(Box::new(file)).cast();
    Ok(())
}

pub(crate) unsafe extern "C" fn file_open(path: PtStr, file: *mut *mut PtFile, error: *const PtError) -> bool {
    // SAFETY: the extension's sink for this call.
    unsafe {
        reported(error, || {
            // SAFETY: a path that lives for the call.
            let reader = FileReader::open(&text(path))?;
            give(HostFile::Read(reader), file)
        })
    }
}

pub(crate) unsafe extern "C" fn file_size(file: *mut PtFile) -> u64 {
    guarded(0, || {
        // SAFETY: a file the host opened for the extension.
        match unsafe { shared_file(file) } {
            Ok(HostFile::Read(reader)) => reader.size(),
            Ok(HostFile::Write(writer)) => writer.position(),
            Err(_) => 0,
        }
    })
}

pub(crate) unsafe extern "C" fn file_read_at(
    file: *mut PtFile,
    offset: u64,
    buffer: *mut u8,
    length: u64,
    read: *mut u64,
    error: *const PtError,
) -> bool {
    // SAFETY: the extension's sink for this call.
    unsafe {
        reported(error, || {
            // SAFETY: a file the host opened, and a buffer of `length` writable bytes for the call.
            let (file, buffer) = (
                shared_file(file)?,
                std::slice::from_raw_parts_mut(buffer, length as usize),
            );
            let HostFile::Read(reader) = file else {
                return Err(Error::new(ErrorKind::Io, "the file was opened to write, not to read"));
            };
            let mut reader = reader.clone();
            reader
                .seek(SeekFrom::Start(offset))
                .map_err(|e| Error::new(ErrorKind::Io, e.to_string()))?;
            let mut done = 0;
            while done < buffer.len() {
                match reader.read(&mut buffer[done..]) {
                    Ok(0) => break,
                    Ok(n) => done += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(Error::new(ErrorKind::Io, e.to_string())),
                }
            }
            // SAFETY: the extension's out pointer for the call.
            if let Some(read) = read.as_mut() {
                *read = done as u64;
            }
            Ok(())
        })
    }
}

pub(crate) unsafe extern "C" fn file_create(path: PtStr, file: *mut *mut PtFile, error: *const PtError) -> bool {
    // SAFETY: the extension's sink for this call.
    unsafe {
        reported(error, || {
            // SAFETY: a path that lives for the call.
            let writer = OutputFile::create(&text(path))?;
            give(HostFile::Write(writer), file)
        })
    }
}

pub(crate) unsafe extern "C" fn file_write(
    file: *mut PtFile,
    bytes: *const u8,
    length: u64,
    error: *const PtError,
) -> bool {
    // SAFETY: the extension's sink for this call.
    unsafe {
        reported(error, || {
            let file = file_of(file)?;
            let HostFile::Write(writer) = file else {
                return Err(Error::new(ErrorKind::Io, "the file was opened to read, not to write"));
            };
            if length == 0 {
                return Ok(());
            }
            // SAFETY: `length` bytes that live for the call.
            let bytes = std::slice::from_raw_parts(bytes, length as usize);
            writer
                .write_all(bytes)
                .map_err(|e| Error::new(ErrorKind::Io, e.to_string()))
        })
    }
}

pub(crate) unsafe extern "C" fn file_finish(file: *mut PtFile, error: *const PtError) -> bool {
    // SAFETY: the extension's sink for this call.
    unsafe {
        reported(error, || match file_of(file)? {
            HostFile::Write(writer) => {
                writer.flush().map_err(|e| Error::new(ErrorKind::Io, e.to_string()))?;
                writer.finish()
            }
            HostFile::Read(_) => Ok(()),
        })
    }
}

pub(crate) unsafe extern "C" fn file_close(file: *mut PtFile) {
    if !file.is_null() {
        // SAFETY: a file the host opened for the extension, closed once.
        guarded((), || drop(unsafe { Box::from_raw(file.cast::<HostFile>()) }));
    }
}

pub(crate) unsafe extern "C" fn file_glob(pattern: PtStr, files: *mut *mut PtVector, error: *const PtError) -> bool {
    // SAFETY: the extension's sink for this call.
    unsafe {
        reported(error, || {
            // SAFETY: a pattern that lives for the call.
            let found = try_glob(&text(pattern))?;
            let mut column = Vector::new(LogicalType::VARCHAR, found.len().max(1));
            column.set_strs(found.iter().map(|f| f.as_bytes()));
            let handle = vector::HostVector::owned(column, found.len())?;
            // SAFETY: the extension's out pointer for the call.
            let Some(out) = files.as_mut() else {
                return Err(Error::new(
                    ErrorKind::Internal,
                    "the extension passed nowhere for the files",
                ));
            };
            *out = Box::into_raw(handle).cast();
            Ok(())
        })
    }
}

pub(crate) unsafe extern "C" fn file_exists(path: PtStr, size: *mut u64) -> bool {
    guarded(false, || {
        // SAFETY: a path that lives for the call.
        match file_stats(&unsafe { text(path) }) {
            Some(stats) => {
                // SAFETY: the extension's out pointer for the call.
                if let Some(size) = unsafe { size.as_mut() } {
                    *size = stats.size;
                }
                true
            }
            None => false,
        }
    })
}
