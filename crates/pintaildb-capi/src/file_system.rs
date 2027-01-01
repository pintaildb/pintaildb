// Ported from cpp-baseline/src/main/capi/v1/file_system-c.cpp @ rust-port-baseline

//! The file system of a client context (`pintaildb_file_system`), its open options and its file handles.
//!
//! The file system is the database's `VirtualFileSystem`, with the opener of the context's connection (its settings
//! and secrets), so a path opens as the connection's statements open it: a local file, or with httpfs an
//! `http(s)://` or `s3://` one. A handle reads and writes at its position, which pintail's handles, read at an
//! offset, do not keep themselves.

use crate::database::context_of;
use crate::error::ErrorData;
use crate::ffi::{self, Handle};
use crate::function_info::ClientContextWrapper;
use crate::types::*;
use pintaildb::{ErrorKind, StatementFiles};
use pintaildb_common::file_system::{FileHandle, FileSystem, OpenFlags};
use std::ffi::{c_char, c_void};

/// `CFileSystem`: the file system and the error of its last open.
pub struct CFileSystem {
    files: StatementFiles,
    error: ErrorData,
}

/// `CFileOpenOptions`: the `FileOpenFlags` set so far.
#[derive(Debug, Default, Clone, Copy)]
pub struct CFileOpenOptions {
    read: bool,
    write: bool,
    append: bool,
    create: bool,
    create_new: bool,
}

/// `CFileHandle`: an open file, where it reads and writes next, and the error of its last operation.
pub struct CFileHandle {
    file: Option<Box<dyn FileHandle>>,
    /// opened for writing: closing a remote file completes it
    write: bool,
    position: u64,
    path: String,
    error: ErrorData,
}

impl Handle for _pintaildb_file_system {
    type Target = CFileSystem;
}

impl Handle for _pintaildb_file_open_options {
    type Target = CFileOpenOptions;
}

impl Handle for _pintaildb_file_handle {
    type Target = CFileHandle;
}

/// The message of an error of the file system, without Rust's " (os error N)" after `strerror`'s text.
fn describe(error: &pintaildb::Error) -> String {
    match error.message.find(" (os error") {
        Some(start) => {
            let end = error.message[start..]
                .find(')')
                .map_or(error.message.len(), |end| start + end + 1);
            format!("{}{}", &error.message[..start], &error.message[end..])
        }
        None => error.message.clone(),
    }
}

/// `FileSystem::OpenFile` of the flags set, with `FileOpenFlags::Verify`'s errors.
fn open(files: &StatementFiles, path: &str, flags: CFileOpenOptions) -> Result<CFileHandle, String> {
    if !flags.read && !flags.write {
        return Err("READ, WRITE or both should be specified when opening a file".to_string());
    }
    if (flags.create || flags.create_new || flags.append) && !flags.write {
        return Err("Cannot open a file for creating or appending without opening it for writing".to_string());
    }
    let open_flags = OpenFlags {
        read: flags.read,
        write: flags.write,
        create: flags.create,
        create_new: flags.create_new,
        append: flags.append,
    };
    files.check_access(path).map_err(|error| describe(&error))?;
    let file = files
        .file_system
        .open(path, open_flags, &*files.opener)
        .map_err(|error| describe(&error))?;
    // appending writes start at the end
    let position = if flags.append {
        file.size().map_err(|error| describe(&error))?
    } else {
        0
    };
    Ok(CFileHandle {
        file: Some(file),
        write: flags.write,
        position,
        path: path.to_string(),
        error: ErrorData::default(),
    })
}

impl CFileHandle {
    /// Runs `body` on the open file and its position; an error of it is the handle's error.
    fn run<R>(&mut self, fallback: R, body: impl FnOnce(&dyn FileHandle, &mut u64) -> pintaildb::Result<R>) -> R {
        let Some(file) = self.file.as_deref() else {
            self.error = ErrorData::new(ErrorKind::Io, format!("File \"{}\" is closed", self.path));
            return fallback;
        };
        match ffi::guard(
            Err(pintaildb::Error::new(ErrorKind::Io, "Unknown error occurred")),
            || body(file, &mut self.position),
        ) {
            Ok(result) => result,
            Err(error) => {
                self.error = ErrorData::new(error.kind, describe(&error));
                fallback
            }
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pintaildb_client_context_get_file_system(
    context: pintaildb_client_context,
) -> pintaildb_file_system {
    // SAFETY: C passes a live client context.
    let Some(ClientContextWrapper { connection_id }) = (unsafe { ffi::get::<_pintaildb_client_context>(context) })
    else {
        return std::ptr::null_mut();
    };
    // the connection's opener, unless a query runs on it (whose callback asks): then that of its statement
    let files = context_of(*connection_id).and_then(|(database, connection)| {
        ffi::guard(None, || {
            if connection.is_busy() {
                Some(database.upgrade()?.statement_files())
            } else {
                Some(connection.lock().statement_files())
            }
        })
    });
    match files {
        Some(files) => ffi::into_handle(CFileSystem {
            files,
            error: ErrorData::default(),
        }),
        None => std::ptr::null_mut(),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pintaildb_destroy_file_system(file_system: *mut pintaildb_file_system) {
    // SAFETY: C passes a file system `pintaildb_client_context_get_file_system` made.
    drop(unsafe { ffi::take(file_system) });
}

#[unsafe(no_mangle)]
pub extern "C" fn pintaildb_create_file_open_options() -> pintaildb_file_open_options {
    ffi::into_handle(CFileOpenOptions::default())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pintaildb_file_open_options_set_flag(
    options: pintaildb_file_open_options,
    flag: pintaildb_file_flag,
    value: bool,
) -> pintaildb_state {
    // SAFETY: C passes live open options.
    let Some(options) = (unsafe { ffi::get_mut(options) }) else {
        return PintailDBError;
    };
    // as C++'s `flags |= ...`, a flag is only ever added: `value` is not looked at
    let _ = value;
    match flag {
        PINTAILDB_FILE_FLAG_READ => options.read = true,
        PINTAILDB_FILE_FLAG_WRITE => options.write = true,
        PINTAILDB_FILE_FLAG_APPEND => options.append = true,
        PINTAILDB_FILE_FLAG_CREATE => options.create = true,
        PINTAILDB_FILE_FLAG_CREATE_NEW => options.create_new = true,
        _ => return PintailDBError,
    }
    PintailDBSuccess
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pintaildb_destroy_file_open_options(options: *mut pintaildb_file_open_options) {
    // SAFETY: C passes options `pintaildb_create_file_open_options` made.
    drop(unsafe { ffi::take(options) });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pintaildb_file_system_open(
    fs: pintaildb_file_system,
    path: *const c_char,
    options: pintaildb_file_open_options,
    out_file: *mut pintaildb_file_handle,
) -> pintaildb_state {
    // SAFETY: C passes a live file system, or none.
    let Some(fs) = (unsafe { ffi::get_mut(fs) }) else {
        // SAFETY: C passes where to write the handle, or no place.
        unsafe { ffi::write(out_file, std::ptr::null_mut()) };
        return PintailDBError;
    };
    if out_file.is_null() {
        fs.error = ErrorData::new(ErrorKind::Io, "Invalid out file to pintaildb_file_system_open");
        return PintailDBError;
    }
    // SAFETY: C passes a NUL-terminated path and live options, or none.
    let (path, options) = (unsafe { ffi::c_str(path) }, unsafe { ffi::get(options) });
    let (Some(path), Some(options)) = (path, options) else {
        fs.error = ErrorData::new(ErrorKind::Io, "Invalid input to pintaildb_file_system_open");
        // SAFETY: `out_file` is not null, and C passes it to write the handle to.
        unsafe { ffi::write(out_file, std::ptr::null_mut()) };
        return PintailDBError;
    };
    let path = String::from_utf8_lossy(path).into_owned();
    let opened = ffi::guard(Err("Unknown error occurred during file open".to_string()), || {
        open(&fs.files, &path, *options)
    });
    match opened {
        Ok(file) => {
            let handle = ffi::into_handle(file);
            // SAFETY: `out_file` is not null, and C passes it to write the handle to.
            unsafe { ffi::write(out_file, handle) };
            PintailDBSuccess
        }
        Err(message) => {
            fs.error = ErrorData::new(ErrorKind::Io, message);
            // SAFETY: `out_file` is not null, and C passes it to write the handle to.
            unsafe { ffi::write(out_file, std::ptr::null_mut()) };
            PintailDBError
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pintaildb_file_system_error_data(fs: pintaildb_file_system) -> pintaildb_error_data {
    // SAFETY: C passes a live file system, or none.
    let error = unsafe { ffi::get(fs) }.map(|fs| fs.error.clone()).unwrap_or_default();
    ffi::into_handle(error)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pintaildb_destroy_file_handle(file: *mut pintaildb_file_handle) {
    // SAFETY: C passes a handle `pintaildb_file_system_open` made; dropping it closes the file.
    drop(unsafe { ffi::take(file) });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pintaildb_file_handle_error_data(file: pintaildb_file_handle) -> pintaildb_error_data {
    // SAFETY: C passes a live file handle, or none.
    let error = unsafe { ffi::get(file) }
        .map(|file| file.error.clone())
        .unwrap_or_default();
    ffi::into_handle(error)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pintaildb_file_handle_read(
    file: pintaildb_file_handle,
    buffer: *mut c_void,
    size: i64,
) -> i64 {
    if buffer.is_null() || size < 0 {
        return -1;
    }
    // SAFETY: C passes a live file handle, or none.
    let Some(file) = (unsafe { ffi::get_mut(file) }) else {
        return -1;
    };
    // SAFETY: C passes a buffer with room for `size` bytes, which nothing else uses during the call.
    let buffer = unsafe { std::slice::from_raw_parts_mut(buffer.cast::<u8>(), size as usize) };
    file.run(-1, |file, position| {
        // `FileHandle::Read`: as many bytes as there are, up to `size`
        let read = file.read_at(buffer, *position)?;
        *position += read as u64;
        Ok(read as i64)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pintaildb_file_handle_write(
    file: pintaildb_file_handle,
    buffer: *const c_void,
    size: i64,
) -> i64 {
    if buffer.is_null() || size < 0 {
        return -1;
    }
    // SAFETY: C passes a live file handle, or none.
    let Some(file) = (unsafe { ffi::get_mut(file) }) else {
        return -1;
    };
    // SAFETY: C passes `size` bytes at `buffer`.
    let Some(bytes) = (unsafe { ffi::bytes(buffer, size as idx_t) }) else {
        return -1;
    };
    file.run(-1, |file, position| {
        file.write_at(bytes, *position)?;
        *position += bytes.len() as u64;
        Ok(size)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pintaildb_file_handle_tell(file: pintaildb_file_handle) -> i64 {
    // SAFETY: C passes a live file handle, or none.
    let Some(file) = (unsafe { ffi::get_mut(file) }) else {
        return -1;
    };
    file.run(-1, |_, position| Ok(*position as i64))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pintaildb_file_handle_size(file: pintaildb_file_handle) -> i64 {
    // SAFETY: C passes a live file handle, or none.
    let Some(file) = (unsafe { ffi::get_mut(file) }) else {
        return -1;
    };
    file.run(-1, |file, _| Ok(file.size()? as i64))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pintaildb_file_handle_seek(file: pintaildb_file_handle, position: i64) -> pintaildb_state {
    if position < 0 {
        return PintailDBError;
    }
    // SAFETY: C passes a live file handle, or none.
    let Some(file) = (unsafe { ffi::get_mut(file) }) else {
        return PintailDBError;
    };
    file.run(PintailDBError, |_, at| {
        *at = position as u64;
        Ok(PintailDBSuccess)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pintaildb_file_handle_sync(file: pintaildb_file_handle) -> pintaildb_state {
    // SAFETY: C passes a live file handle, or none.
    let Some(file) = (unsafe { ffi::get_mut(file) }) else {
        return PintailDBError;
    };
    file.run(PintailDBError, |file, _| file.sync().map(|()| PintailDBSuccess))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pintaildb_file_handle_close(file: pintaildb_file_handle) -> pintaildb_state {
    // SAFETY: C passes a live file handle, or none.
    let Some(file) = (unsafe { ffi::get_mut(file) }) else {
        return PintailDBError;
    };
    // `FileHandle::Close`: a remote file written completes (S3's upload), as its `FileSync` does; a local one is
    // closed. Closing a closed file does nothing.
    if file.write && file.file.as_deref().is_some_and(|handle| !handle.on_disk()) {
        let state = file.run(PintailDBError, |handle, _| handle.sync().map(|()| PintailDBSuccess));
        drop(file.file.take());
        return state;
    }
    drop(file.file.take());
    PintailDBSuccess
}
