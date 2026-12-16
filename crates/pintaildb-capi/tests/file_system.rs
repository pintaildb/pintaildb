//! `pintaildb_file_system` (docs/OBJECT_STORAGE_DESIGN.md, 4f): the database's file system with the connection's
//! settings and secrets, so local files, and `s3://` ones of the test's own S3 server, open as SQL opens them.

use pintaildb_capi::database::*;
use pintaildb_capi::error::*;
use pintaildb_capi::file_system::*;
use pintaildb_capi::function_info::*;
use pintaildb_capi::result::*;
use pintaildb_capi::*;
use pintaildb_httpfs::test_server::{S3Credentials, TestServer};
use std::ffi::{CStr, CString, c_void};
use std::ptr::{null, null_mut};

/// A database, a connection, and the file system of its client context.
struct Files {
    db: pintaildb_database,
    con: pintaildb_connection,
    fs: pintaildb_file_system,
}

impl Files {
    fn open() -> Self {
        let (mut db, mut con, mut context) = (null_mut(), null_mut(), null_mut());
        // SAFETY: valid out-pointers, and the handles they get.
        unsafe {
            assert_eq!(pintaildb_open(null(), &mut db), PintailDBSuccess);
            assert_eq!(pintaildb_connect(db, &mut con), PintailDBSuccess);
            pintaildb_connection_get_client_context(con, &mut context);
            let fs = pintaildb_client_context_get_file_system(context);
            pintaildb_destroy_client_context(&mut context);
            assert!(!fs.is_null());
            Self { db, con, fs }
        }
    }

    fn ok(&self, sql: &str) {
        let sql = CString::new(sql).unwrap();
        let mut result = pintaildb_result::zeroed();
        // SAFETY: a live connection, a C string and an out-pointer, then the result it wrote.
        unsafe {
            let state = pintaildb_query(self.con, sql.as_ptr(), &mut result);
            if state != PintailDBSuccess {
                panic!("{:?}", CStr::from_ptr(pintaildb_result_error(&mut result)));
            }
            pintaildb_destroy_result(&mut result);
        }
    }

    /// The file `path` opened with `flags`, or the file system's error.
    fn open_file(&self, path: &str, flags: &[pintaildb_file_flag]) -> Result<pintaildb_file_handle, String> {
        let path = CString::new(path).unwrap();
        let mut file = null_mut();
        // SAFETY: live handles, a C string and an out-pointer.
        unsafe {
            let options = pintaildb_create_file_open_options();
            for &flag in flags {
                assert_eq!(
                    pintaildb_file_open_options_set_flag(options, flag, true),
                    PintailDBSuccess
                );
            }
            let state = pintaildb_file_system_open(self.fs, path.as_ptr(), options, &mut file);
            let mut options = options;
            pintaildb_destroy_file_open_options(&mut options);
            if state == PintailDBSuccess {
                return Ok(file);
            }
            let mut error = pintaildb_file_system_error_data(self.fs);
            let message = CStr::from_ptr(pintaildb_error_data_message(error))
                .to_string_lossy()
                .into_owned();
            pintaildb_destroy_error_data(&mut error);
            Err(message)
        }
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        // SAFETY: the handles `open` made.
        unsafe {
            pintaildb_destroy_file_system(&mut self.fs);
            pintaildb_disconnect(&mut self.con);
            pintaildb_close(&mut self.db);
        }
    }
}

fn write(file: pintaildb_file_handle, bytes: &[u8]) {
    // SAFETY: a live handle and `bytes`.
    let written = unsafe { pintaildb_file_handle_write(file, bytes.as_ptr().cast::<c_void>(), bytes.len() as i64) };
    assert_eq!(written, bytes.len() as i64);
}

fn read(file: pintaildb_file_handle, size: usize) -> Vec<u8> {
    let mut buffer = vec![0u8; size];
    // SAFETY: a live handle and a buffer of `size` bytes.
    let read = unsafe { pintaildb_file_handle_read(file, buffer.as_mut_ptr().cast::<c_void>(), size as i64) };
    assert!(read >= 0);
    buffer.truncate(read as usize);
    buffer
}

fn close(mut file: pintaildb_file_handle) -> pintaildb_state {
    // SAFETY: a live handle, closed then destroyed.
    unsafe {
        let state = pintaildb_file_handle_close(file);
        pintaildb_destroy_file_handle(&mut file);
        state
    }
}

#[test]
fn local_files_read_and_write_at_their_position() {
    let dir = std::env::temp_dir().join(format!("pintail-capi-fs-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("f.txt").to_str().unwrap().to_string();
    let files = Files::open();

    let file = files
        .open_file(
            &path,
            &[
                PINTAILDB_FILE_FLAG_WRITE,
                PINTAILDB_FILE_FLAG_READ,
                PINTAILDB_FILE_FLAG_CREATE_NEW,
            ],
        )
        .unwrap();
    write(file, b"hello world");
    // SAFETY: a live handle.
    unsafe {
        assert_eq!(pintaildb_file_handle_tell(file), 11);
        assert_eq!(pintaildb_file_handle_size(file), 11);
        assert_eq!(pintaildb_file_handle_seek(file, 6), PintailDBSuccess);
    }
    assert_eq!(read(file, 100), b"world");
    // SAFETY: a live handle.
    assert_eq!(unsafe { pintaildb_file_handle_sync(file) }, PintailDBSuccess);
    assert_eq!(close(file), PintailDBSuccess);

    // appending writes at the end
    let file = files
        .open_file(&path, &[PINTAILDB_FILE_FLAG_WRITE, PINTAILDB_FILE_FLAG_APPEND])
        .unwrap();
    write(file, b"!");
    assert_eq!(close(file), PintailDBSuccess);
    assert_eq!(std::fs::read(&path).unwrap(), b"hello world!");

    let missing = dir.join("missing.txt").to_str().unwrap().to_string();
    assert_eq!(
        files.open_file(&missing, &[PINTAILDB_FILE_FLAG_READ]).unwrap_err(),
        format!("Cannot open file \"{missing}\": No such file or directory")
    );
    assert_eq!(
        files.open_file(&path, &[]).unwrap_err(),
        "READ, WRITE or both should be specified when opening a file"
    );

    // the connection's `disabled_filesystems` holds for it, as for its statements
    files.ok("SET disabled_filesystems = 'LocalFileSystem'");
    files.ok("SELECT 1");
    assert_eq!(
        files.open_file(&path, &[PINTAILDB_FILE_FLAG_READ]).unwrap_err(),
        "File system LocalFileSystem has been disabled by configuration"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn s3_files_open_with_the_connections_secret() {
    let server = TestServer::start();
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "eu-west-1".into(),
    });
    let files = Files::open();
    files.ok(&format!(
        "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'eu-west-1', \
         ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path')",
        server.port
    ));

    // a file written is uploaded when it is closed
    let file = files
        .open_file(
            "s3://bucket/c/f.txt",
            &[PINTAILDB_FILE_FLAG_WRITE, PINTAILDB_FILE_FLAG_CREATE_NEW],
        )
        .unwrap();
    write(file, b"from the C API");
    assert!(!server.files.lock().unwrap().contains_key("/bucket/c/f.txt"));
    assert_eq!(close(file), PintailDBSuccess);
    assert_eq!(server.files.lock().unwrap()["/bucket/c/f.txt"], b"from the C API");

    let file = files
        .open_file("s3://bucket/c/f.txt", &[PINTAILDB_FILE_FLAG_READ])
        .unwrap();
    // SAFETY: a live handle.
    unsafe {
        assert_eq!(pintaildb_file_handle_size(file), 14);
        assert_eq!(pintaildb_file_handle_seek(file, 9), PintailDBSuccess);
    }
    assert_eq!(read(file, 100), b"C API");
    assert_eq!(close(file), PintailDBSuccess);

    assert_eq!(
        files
            .open_file(
                "s3://bucket/c/f.txt",
                &[PINTAILDB_FILE_FLAG_READ, PINTAILDB_FILE_FLAG_WRITE]
            )
            .unwrap_err(),
        "Cannot open an HTTP file for both reading and writing"
    );
}
