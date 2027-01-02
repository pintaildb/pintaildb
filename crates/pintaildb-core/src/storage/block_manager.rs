//! Ported from cpp-baseline/src/storage/single_file_block_manager.cpp and
//! cpp-baseline/src/include/pintaildb/storage/storage_info.hpp @ rust-port-baseline.
//!
//! A database file is three 4 KiB headers (one main header, then two database headers, of which
//! the one with the higher iteration is the current one) followed by blocks. Each header and block
//! starts with the checksum of the rest of it. Nothing here interprets what is in a block.

use super::ahead::TakenAhead;
use super::checksum::checksum;
use super::encryption::{Cipher, ENCRYPTED_BLOCK_HEADER_SIZE, EncryptionRequest, FileEncryption, Version};
use super::unverified::{MANUAL_PAGE, OPTION, UnverifiedBlock};
use parking_lot::Mutex;
use pintaildb_common::serializer::StorageVersion;
use pintaildb_common::{Error, ErrorKind, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub const FILE_HEADER_SIZE: usize = 4096;
/// `sizeof(idx_t)`: the checksum in front of a block.
pub const BLOCK_HEADER_SIZE: usize = 8;
pub const DEFAULT_BLOCK_ALLOC_SIZE: u64 = 262144;
const MIN_BLOCK_ALLOC_SIZE: u64 = 16384;
const MAX_BLOCK_ALLOC_SIZE: u64 = DEFAULT_BLOCK_ALLOC_SIZE;
/// `BLOCK_START`: where block 0 is in the file.
const BLOCK_START: u64 = FILE_HEADER_SIZE as u64 * 3;
const MAGIC_BYTES: &[u8; 4] = b"DUCK";
const MAX_VERSION_SIZE: usize = 32;
const FLAG_COUNT: usize = 4;
const ENCRYPTED_DATABASE_FLAG: u64 = 1;
/// `VERSION_NUMBER_LOWER` and `VERSION_NUMBER_UPPER`.
const VERSION_NUMBER_LOWER: u64 = 64;
const VERSION_NUMBER_UPPER: u64 = 70;
/// `StorageVersion::DEPRECATED`: from v2.0.0 on the main header no longer says the version.
const DEPRECATED_VERSION_NUMBER: u64 = 999;
const STANDARD_VECTOR_SIZE: u64 = 2048;
/// `INVALID_BLOCK`.
pub const INVALID_BLOCK: u64 = u64::MAX;

/// What tells the copy of a block ([`SingleFileBlockManager::write_over`]) from other blocks. It ends in a trailer: this,
/// the id of the block it is of, the iteration of the header it was made under, and the identifier of the database. The
/// 64 sub-blocks of a metadata block leave more than 450 bytes at its end free, which are zeros in the block itself.
const COPY_MAGIC: [u8; 16] = *b"PintailBlockCopy";
const COPY_TRAILER_SIZE: usize = COPY_MAGIC.len() + 8 + 8 + DB_IDENTIFIER_LEN;

/// What was done to a database file, as tests record it ([`SingleFileBlockManager::record_changes`]).
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileChange {
    Write { location: u64, bytes: Vec<u8> },
    Sync,
    SetLength(u64),
}

/// What the main header of a file in `version` says (`MainHeader::Write`): from v2.0.0 on it gives up the
/// version for the one in the database headers.
fn main_header_version_number(version: StorageVersion) -> u64 {
    if version >= StorageVersion::V2_0_0 {
        DEPRECATED_VERSION_NUMBER
    } else {
        version.main_header_number()
    }
}
/// `MainHeader::DB_IDENTIFIER_LEN`.
pub const DB_IDENTIFIER_LEN: usize = 16;
/// `MainHeader::ENCRYPTION_METADATA_LEN`.
const ENCRYPTION_METADATA_LEN: usize = 8;

pub(super) fn corrupt(message: impl std::fmt::Display) -> Error {
    Error::new(ErrorKind::DataCorruption, format!("Corrupt database file: {message}"))
}

/// Damage that C++ words in full itself.
pub(super) fn corrupted(message: &str) -> Error {
    Error::new(ErrorKind::DataCorruption, message)
}

fn io_error(path: &Path, error: std::io::Error) -> Error {
    Error::new(ErrorKind::Io, format!("{}: {error}", path.display()))
}

fn invalid_file(path: &Path) -> Error {
    Error::new(
        ErrorKind::Io,
        format!(
            "The file \"{}\" exists, but it is not a valid PintailDB database file!",
            path.display()
        ),
    )
}

fn u64_at(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().expect("8 bytes"))
}

/// `MainHeader`.
#[derive(Debug, Clone)]
pub struct MainHeader {
    pub version_number: u64,
    pub flags: [u64; FLAG_COUNT],
    pub library_git_desc: String,
    pub library_git_hash: String,
    /// Tells a write-ahead log of this file from those of others, and salts the key of an encrypted one.
    pub db_identifier: [u8; DB_IDENTIFIER_LEN],
    /// of an encrypted file: how it is encrypted ([`FileEncryption::metadata`]), and the canary with its nonce and tag
    encryption_metadata: [u8; ENCRYPTION_METADATA_LEN],
    canary: [u8; 8],
    canary_nonce: [u8; 12],
    canary_tag: [u8; 16],
}

/// Where the parts of the main header are, past its checksum.
const DESC_AT: usize = 12 + FLAG_COUNT * 8;
const METADATA_AT: usize = DESC_AT + 2 * MAX_VERSION_SIZE;
const IDENTIFIER_AT: usize = METADATA_AT + ENCRYPTION_METADATA_LEN;
const CANARY_AT: usize = IDENTIFIER_AT + DB_IDENTIFIER_LEN;
const CANARY_NONCE_AT: usize = CANARY_AT + 8;
const CANARY_TAG_AT: usize = CANARY_NONCE_AT + 12;

impl MainHeader {
    fn read(data: &[u8]) -> Result<Self> {
        let version_number = u64_at(data, 4);
        if version_number != DEPRECATED_VERSION_NUMBER
            && !(VERSION_NUMBER_LOWER..=VERSION_NUMBER_UPPER).contains(&version_number)
        {
            return Err(Error::new(
                ErrorKind::Io,
                format!(
                    "Trying to read a database file with storage version number {version_number}, but we can only \
                     read storage versions between {VERSION_NUMBER_LOWER} and {VERSION_NUMBER_UPPER}."
                ),
            ));
        }
        let mut flags = [0; FLAG_COUNT];
        for (i, flag) in flags.iter_mut().enumerate() {
            *flag = u64_at(data, 12 + i * 8);
        }
        let text = |offset: usize| {
            let bytes = &data[offset..offset + MAX_VERSION_SIZE];
            let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
            String::from_utf8_lossy(&bytes[..end]).into_owned()
        };
        let array = |at: usize, len: usize| &data[at..at + len];
        Ok(Self {
            version_number,
            flags,
            library_git_desc: text(DESC_AT),
            library_git_hash: text(DESC_AT + MAX_VERSION_SIZE),
            db_identifier: array(IDENTIFIER_AT, DB_IDENTIFIER_LEN).try_into().expect("16 bytes"),
            encryption_metadata: array(METADATA_AT, ENCRYPTION_METADATA_LEN).try_into().expect("8 bytes"),
            canary: array(CANARY_AT, 8).try_into().expect("8 bytes"),
            canary_nonce: array(CANARY_NONCE_AT, 12).try_into().expect("12 bytes"),
            canary_tag: array(CANARY_TAG_AT, 16).try_into().expect("16 bytes"),
        })
    }

    pub fn is_encrypted(&self) -> bool {
        self.flags[0] & ENCRYPTED_DATABASE_FLAG != 0
    }

    /// `SingleFileBlockManager::CheckAndAddEncryptionKey` and the checks of `LoadExistingDatabase`: the encryption of
    /// the file, if it is encrypted and `request` opens it.
    fn encryption(
        &self,
        path: &Path,
        request: Option<&EncryptionRequest>,
        read_only: bool,
    ) -> Result<Option<FileEncryption>> {
        let catalog_error = |message: String| Error::new(ErrorKind::Catalog, message);
        let path = path.display();
        if !self.is_encrypted() {
            if request.is_some() {
                return Err(catalog_error(format!(
                    "A key is explicitly specified, but database \"{path}\" is not encrypted"
                )));
            }
            return Ok(None);
        }
        let Some(request) = request else {
            return Err(catalog_error(format!(
                "Cannot open encrypted database \"{path}\" without a key"
            )));
        };
        if !read_only && !request.writable {
            return Err(super::encryption::read_only_crypto());
        }
        let invalid = || Error::new(ErrorKind::InvalidInput, "No valid encryption version found!");
        let version = Version::from_number(self.encryption_metadata[3]).ok_or_else(invalid)?;
        let stored = Cipher::from_number(self.encryption_metadata[2]).ok_or_else(invalid)?;
        let key = super::encryption::derive_key(&request.key, &self.db_identifier);
        let encryption = FileEncryption::new(key, stored, version);
        if !encryption.check_canary(&self.canary, &self.canary_nonce, &self.canary_tag) {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Wrong encryption key used to open the database file",
            ));
        }
        if let Some(given) = request.cipher
            && given != stored
        {
            return Err(catalog_error(format!(
                "Cannot open encrypted database \"{path}\" with a different cipher ({}) than the one used to create \
                 it ({})",
                given.name(),
                stored.name()
            )));
        }
        // a cipher other than GCM has to be asked for, so that a file can't be downgraded to it unnoticed
        if stored != Cipher::Gcm && request.cipher.is_none() {
            return Err(catalog_error(format!(
                "Cannot open encrypted database \"{path}\" without explicitly specifying the encryption cipher for \
                 security reasons. Please make sure you understand the security implications and re-attach the \
                 database specifying the desired cipher."
            )));
        }
        Ok(Some(encryption))
    }
}

/// `DatabaseHeader`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseHeader {
    pub iteration: u64,
    /// A `MetaBlockPointer`'s `block_pointer`, or `INVALID_BLOCK`.
    pub meta_block: u64,
    pub free_list: u64,
    pub block_count: u64,
    pub block_alloc_size: u64,
    pub vector_size: u64,
    pub storage_compatibility: u64,
}

impl DatabaseHeader {
    fn read(data: &[u8]) -> Result<Self> {
        let mut header = Self {
            iteration: u64_at(data, 0),
            meta_block: u64_at(data, 8),
            free_list: u64_at(data, 16),
            block_count: u64_at(data, 24),
            block_alloc_size: u64_at(data, 32),
            vector_size: u64_at(data, 40),
            storage_compatibility: u64_at(data, 48),
        };
        if header.block_alloc_size == 0 {
            header.block_alloc_size = DEFAULT_BLOCK_ALLOC_SIZE;
        }
        if header.vector_size == 0 {
            header.vector_size = STANDARD_VECTOR_SIZE;
        }
        if header.vector_size != STANDARD_VECTOR_SIZE {
            return Err(Error::new(
                ErrorKind::Io,
                format!(
                    "Cannot read database file: PintailDB's compiled vector size is {STANDARD_VECTOR_SIZE} bytes, but \
                     the file has a vector size of {} bytes.",
                    header.vector_size
                ),
            ));
        }
        Ok(header)
    }

    fn write(&self, target: &mut [u8]) {
        let fields = [
            self.iteration,
            self.meta_block,
            self.free_list,
            self.block_count,
            self.block_alloc_size,
            self.vector_size,
            self.storage_compatibility,
        ];
        for (i, field) in fields.iter().enumerate() {
            target[i * 8..i * 8 + 8].copy_from_slice(&field.to_le_bytes());
        }
    }
}

fn verify_block_alloc_size(size: u64) -> Result<()> {
    if !size.is_power_of_two() || !(MIN_BLOCK_ALLOC_SIZE..=MAX_BLOCK_ALLOC_SIZE).contains(&size) {
        return Err(corrupt(format!("invalid block allocation size {size}")));
    }
    Ok(())
}

/// What blocks are read from: a local file, read at an offset without a lock (`pread`), or a file of a remote file
/// system (`s3://`, `https://`), read with range requests.
enum Source {
    Local(File),
    Remote(Box<dyn pintaildb_common::file_system::FileHandle>),
}

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local(file) => f.debug_tuple("Local").field(file).finish(),
            Self::Remote(handle) => f.debug_tuple("Remote").field(&handle.path()).finish(),
        }
    }
}

impl Source {
    /// Fills `buffer` from `location`; a file that ends first is `UnexpectedEof`.
    fn read_exact_at(&self, buffer: &mut [u8], location: u64) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Local(file) => std::os::unix::fs::FileExt::read_exact_at(file, buffer, location),
            // as in `LocalFileSystem`: a WASM build has one thread
            #[cfg(not(any(unix, windows)))]
            Self::Local(file) => {
                use std::io::{Read, Seek, SeekFrom};
                let mut file: &std::fs::File = file;
                file.seek(SeekFrom::Start(location))?;
                file.read_exact(buffer)
            }
            #[cfg(windows)]
            Self::Local(file) => {
                let mut done = 0;
                while done < buffer.len() {
                    match std::os::windows::fs::FileExt::seek_read(file, &mut buffer[done..], location + done as u64)? {
                        0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                        read => done += read,
                    }
                }
                Ok(())
            }
            Self::Remote(handle) => {
                let mut done = 0;
                while done < buffer.len() {
                    match handle
                        .read_at(&mut buffer[done..], location + done as u64)
                        .map_err(std::io::Error::other)?
                    {
                        0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                        read => done += read,
                    }
                }
                Ok(())
            }
        }
    }

    fn len(&self) -> std::io::Result<u64> {
        match self {
            Self::Local(file) => Ok(file.metadata()?.len()),
            Self::Remote(handle) => handle.size().map_err(std::io::Error::other),
        }
    }
}

/// Reads and writes the blocks of one file (`SingleFileBlockManager`).
#[derive(Debug)]
pub struct SingleFileBlockManager {
    path: PathBuf,
    /// the file written, which a remote database has not: it is read-only
    file: Option<Mutex<File>>,
    /// the file again, which threads read blocks of at once, each at its place
    reader: Source,
    main_header: MainHeader,
    /// what the main header says of the version now, after `rewrite_main_header`
    main_version: std::sync::atomic::AtomicU64,
    state: Mutex<State>,
    /// of an encrypted file: how, with the key
    encryption: Option<FileEncryption>,
    /// keeps other processes from writing the file while it is open here (a local file's)
    _lock: Option<super::file_lock::FileLock>,
    /// the logger of the statement that opened the file, which its writes and its closing log to (`FileHandle::logger`)
    logger: Option<std::sync::Arc<crate::logging::LogTarget>>,
    /// whether closing the file is logged: not of the file `create` makes, which `open` takes over
    log_close: bool,
    /// of a remote file: where its blocks are cached on local disk (`remote_block_cache_directory`)
    disk_cache: std::sync::OnceLock<super::remote_block_cache::RemoteBlockFile>,
    /// whether blocks were written that the disk may not have yet
    unsynced: AtomicBool,
    /// held during a sync, so that who finds nothing to sync does not go on before it is done
    syncing: Mutex<()>,
    /// of a file attached with `IGNORE_METADATA_CHECKSUMS`: the metadata blocks read although theirs is wrong
    unverified: std::sync::OnceLock<Mutex<BTreeMap<u64, UnverifiedBlock>>>,
    /// see [`Self::record_changes`]
    recorded: Mutex<Option<Vec<FileChange>>>,
    /// for tests: what [`Self::at_each_step`] was given
    steps: Steps,
    /// see [`Self::fail_next_sync`]
    failing: AtomicBool,
    /// see [`Self::leave_room`]
    room: AtomicUsize,
    /// see [`Self::keep_needed_blocks`]
    needed_kept: std::sync::Once,
}

thread_local! {
    /// the file `create` made on this thread last, whose opening it logged already
    static CREATED: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

impl Drop for SingleFileBlockManager {
    fn drop(&mut self) {
        if self.log_close && self.file.is_some() {
            self.log("CLOSE", None);
        }
    }
}

/// The blocks that a checkpoint writes to (`GetFreeBlockIdForCheckpoint`), from the same free list as all others. If it
/// fails before its header is written, they are free again; after that nobody can tell which header the file has.
#[derive(Debug)]
pub(super) struct CheckpointBlocks<'a> {
    blocks: &'a SingleFileBlockManager,
    /// whether it may take free blocks, or only new ones
    reuse: bool,
    taken: Vec<u64>,
    writes_header: bool,
}

impl CheckpointBlocks<'_> {
    pub fn allocate(&mut self) -> u64 {
        let mut state = self.blocks.state.lock();
        let block = if self.reuse { state.take() } else { state.take_at_end() };
        debug_assert!(!state.ahead.contains_key(&block));
        drop(state);
        self.taken.push(block);
        block
    }

    /// `PeekFreeBlockId`: what [`Self::allocate`] would give now.
    pub fn peek(&self) -> u64 {
        let state = self.blocks.state.lock();
        let free = state.free_list.first().filter(|_| self.reuse);
        free.copied().unwrap_or(state.header.block_count)
    }

    /// How many blocks there are now.
    pub fn count(&self) -> u64 {
        self.blocks.state.lock().header.block_count
    }

    /// The header is about to be written.
    pub fn writes_header(&mut self) {
        self.writes_header = true;
    }
}

impl Drop for CheckpointBlocks<'_> {
    fn drop(&mut self) {
        if !self.writes_header {
            let mut state = self.blocks.state.lock();
            state.free_list.extend(self.taken.drain(..));
        }
    }
}

/// What a test does between the steps of a checkpoint.
type Step = Box<dyn FnMut() + Send>;

#[derive(Default)]
struct Steps {
    set: AtomicBool,
    step: Mutex<Option<Step>>,
}

impl std::fmt::Debug for Steps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Steps")
    }
}

/// Whoever reads tables as they were, past checkpoints and what others write: as long as it is there, the blocks that
/// checkpoints free meanwhile stay as they are.
#[derive(Debug)]
pub struct BlockReader;

/// Blocks that a checkpoint freed, and who was reading then.
#[derive(Debug)]
struct HeldBlocks {
    blocks: BTreeSet<u64>,
    readers: Vec<Weak<BlockReader>>,
}

impl State {
    /// The lowest free block, or one past the others.
    fn take(&mut self) -> u64 {
        self.free_list.pop_first().unwrap_or_else(|| self.take_at_end())
    }

    fn take_at_end(&mut self) -> u64 {
        self.header.block_count += 1;
        self.header.block_count - 1
    }

    /// Blocks that nobody reads any more can be written to.
    fn release(&mut self) {
        let free_list = &mut self.free_list;
        self.held.retain_mut(|held| {
            let read = held.readers.iter().any(|reader| reader.strong_count() > 0);
            if !read {
                free_list.append(&mut held.blocks);
            }
            read
        });
    }
}

#[derive(Debug)]
struct State {
    /// The headers are written in turn: this one is current, the next goes to the other slot.
    active_header: usize,
    header: DatabaseHeader,
    /// `free_list`, without the blocks in `held`.
    free_list: BTreeSet<u64>,
    /// `free_blocks_in_use`: blocks that are free but may still be read.
    held: Vec<HeldBlocks>,
    /// `multi_use_blocks`: blocks that several segments or tables share.
    multi_use_blocks: HashMap<u64, u32>,
    /// `MetadataManager::blocks`: the metadata blocks, with which of their sub-blocks are free.
    metadata_blocks: BTreeMap<u64, u64>,
    /// Of blocks that a checkpoint may have stopped in the middle of writing over: where in the file, past its other
    /// blocks, there are copies of them ([`SingleFileBlockManager::write_over`]).
    copies: BTreeMap<u64, Vec<u64>>,
    /// The blocks that this checkpoint took for copies, which are free once its header is written.
    taken_for_copies: Vec<u64>,
    /// `newly_used_blocks`: blocks taken ahead of a commit since a checkpoint began, by id; see [`super::ahead`].
    ahead: BTreeMap<u64, Ahead>,
    /// The serial of the next block taken ahead.
    next_serial: u64,
    /// How many blocks the header in the file counts. `header` counts those that came since too, so never fewer.
    blocks_in_header: u64,
}

#[derive(Debug, Clone, Copy)]
struct Ahead {
    serial: u64,
    /// whether a log names it, or is about to
    logged: bool,
}

impl SingleFileBlockManager {
    /// `LoadExistingDatabase`, up to the free list, which takes the metadata layer to read. `encryption` is what
    /// `ATTACH` gave to open an encrypted file with.
    pub fn open(path: &Path, read_only: bool, encryption: Option<&EncryptionRequest>) -> Result<Self> {
        // the file `create` just made is opened again here, as C++ keeps it open (`CreateNewDatabase`)
        let created = CREATED.with(|created| created.borrow_mut().take_if(|created| created == path).is_some());
        Self::open_logged(path, read_only, encryption, !created, true)
    }

    fn open_logged(
        path: &Path,
        read_only: bool,
        encryption: Option<&EncryptionRequest>,
        log_open: bool,
        log_close: bool,
    ) -> Result<Self> {
        let text = path.to_string_lossy();
        let (file, reader, lock) = if pintaildb_common::file_system::is_remote(&text) {
            // a remote file through the statement's file system, which a write to would have refused
            let files = crate::execution::file_system::file_system();
            let flags = if read_only {
                pintaildb_common::file_system::OpenFlags::READ
            } else {
                pintaildb_common::file_system::OpenFlags {
                    write: true,
                    ..pintaildb_common::file_system::OpenFlags::READ
                }
            };
            let handle = pintaildb_common::file_system::FileSystem::open(
                &*files,
                &text,
                flags,
                &*crate::execution::file_system::opener(),
            )?;
            (None, Source::Remote(handle), None)
        } else {
            let lock = super::file_lock::lock(path, read_only)?;
            let file = OpenOptions::new()
                .read(true)
                .write(!read_only)
                .open(path)
                .map_err(|e| io_error(path, e))?;
            // WASI cannot give out a file twice, so there it is opened again
            let copy = if cfg!(target_family = "wasm") {
                std::fs::File::open(path)
            } else {
                file.try_clone()
            };
            let reader = Source::Local(copy.map_err(|e| io_error(path, e))?);
            (Some(Mutex::new(file)), reader, Some(lock))
        };
        let size = reader.len().map_err(|e| io_error(path, e))?;
        if size < 12 {
            return Err(invalid_file(path));
        }
        let mut magic = [0; 12];
        reader.read_exact_at(&mut magic, 0).map_err(|e| io_error(path, e))?;
        if &magic[8..12] != MAGIC_BYTES {
            return Err(invalid_file(path));
        }
        let mut buffer = vec![0; FILE_HEADER_SIZE];
        // the main header is never encrypted
        read_checked(&reader, path, 0, &mut buffer, None)?;
        let main_header = MainHeader::read(&buffer[BLOCK_HEADER_SIZE..])?;
        let encryption = main_header.encryption(path, encryption, read_only)?;
        let header_size = header_size(encryption.as_ref());
        read_checked(&reader, path, FILE_HEADER_SIZE as u64, &mut buffer, encryption.as_ref())?;
        let h1 = DatabaseHeader::read(&buffer[header_size..])?;
        read_checked(
            &reader,
            path,
            FILE_HEADER_SIZE as u64 * 2,
            &mut buffer,
            encryption.as_ref(),
        )?;
        let h2 = DatabaseHeader::read(&buffer[header_size..])?;
        let (active_header, header) = if h1.iteration > h2.iteration { (0, h1) } else { (1, h2) };
        let blocks_in_header = header.block_count;
        verify_block_alloc_size(header.block_alloc_size)?;
        let logger = crate::logging::current_file_logger();
        if log_open && file.is_some() {
            crate::logging::log_file_system_to(logger.as_ref(), &text, "OPEN", None);
        }
        let blocks = Self {
            path: path.to_path_buf(),
            file,
            reader,
            main_version: std::sync::atomic::AtomicU64::new(main_header.version_number),
            main_header,
            state: Mutex::new(State {
                active_header,
                header,
                free_list: BTreeSet::new(),
                held: Vec::new(),
                multi_use_blocks: HashMap::new(),
                metadata_blocks: BTreeMap::new(),
                copies: BTreeMap::new(),
                taken_for_copies: Vec::new(),
                ahead: BTreeMap::new(),
                next_serial: 0,
                blocks_in_header,
            }),
            encryption,
            _lock: lock,
            logger,
            log_close,
            disk_cache: std::sync::OnceLock::new(),
            unsynced: AtomicBool::new(false),
            syncing: Mutex::new(()),
            unverified: std::sync::OnceLock::new(),
            recorded: Mutex::new(None),
            steps: Steps::default(),
            failing: AtomicBool::new(false),
            room: AtomicUsize::new(usize::MAX),
            needed_kept: std::sync::Once::new(),
        };
        blocks.find_copies(size);
        if !read_only {
            blocks.finish_writing_over()?;
        }
        Ok(blocks)
    }

    /// `PINTAILDB_LOG_FILE_SYSTEM` of `op` on the file, with the logger of the statement that opened it.
    fn log(&self, op: &str, bytes: Option<(i64, u64)>) {
        crate::logging::log_file_system_to(self.logger.as_ref(), &self.path.to_string_lossy(), op, bytes);
    }

    /// `CreateNewDatabase`: a file with no blocks in `version`, which the C++ baseline can open too, encrypted as `encryption`
    /// asks (with GCM unless it names a cipher).
    pub fn create(
        path: &Path,
        block_alloc_size: u64,
        version: StorageVersion,
        encryption: Option<&EncryptionRequest>,
    ) -> Result<Self> {
        verify_block_alloc_size(block_alloc_size)?;
        if encryption.is_some_and(|request| !request.writable) {
            return Err(super::encryption::read_only_crypto());
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|e| io_error(path, e))?;
        let logger = crate::logging::current_file_logger();
        let log = |op: &str, bytes: Option<(i64, u64)>| {
            crate::logging::log_file_system_to(logger.as_ref(), &path.to_string_lossy(), op, bytes);
        };
        log("OPEN", None);

        let mut buffer = vec![0; FILE_HEADER_SIZE];
        let data = &mut buffer[BLOCK_HEADER_SIZE..];
        data[..4].copy_from_slice(MAGIC_BYTES);
        data[4..12].copy_from_slice(&main_header_version_number(version).to_le_bytes());
        let description = concat!("pintaildb ", env!("CARGO_PKG_VERSION")).as_bytes();
        data[DESC_AT..DESC_AT + description.len()].copy_from_slice(description);
        // the identifier is there from v1.4.0 on, and salts the key of an encrypted file
        let mut identifier = [0; DB_IDENTIFIER_LEN];
        if let Some(request) = encryption {
            super::encryption::random_bytes(&mut identifier)?;
            let key = super::encryption::derive_key(&request.key, &identifier);
            let file_encryption = FileEncryption::new(key, request.cipher.unwrap_or(Cipher::Gcm), request.version);
            data[12..20].copy_from_slice(&ENCRYPTED_DATABASE_FLAG.to_le_bytes());
            data[METADATA_AT..METADATA_AT + ENCRYPTION_METADATA_LEN].copy_from_slice(&file_encryption.metadata());
            let (canary, nonce, tag) = file_encryption.canary()?;
            data[CANARY_AT..CANARY_AT + 8].copy_from_slice(&canary);
            data[CANARY_NONCE_AT..CANARY_NONCE_AT + 12].copy_from_slice(&nonce);
            data[CANARY_TAG_AT..CANARY_TAG_AT + 16].copy_from_slice(&tag);
        } else if version >= StorageVersion::V1_4_0 {
            identifier = new_db_identifier(path);
        }
        data[IDENTIFIER_AT..IDENTIFIER_AT + DB_IDENTIFIER_LEN].copy_from_slice(&identifier);
        write_checked(&mut file, path, 0, &mut buffer, None)?;
        log("WRITE", Some((buffer.len() as i64, 0)));
        let main_header = MainHeader::read(&buffer[BLOCK_HEADER_SIZE..])?;
        let file_encryption = main_header.encryption(path, encryption, false)?;

        let header = DatabaseHeader {
            iteration: 0,
            meta_block: INVALID_BLOCK,
            free_list: INVALID_BLOCK,
            block_count: 0,
            block_alloc_size,
            vector_size: STANDARD_VECTOR_SIZE,
            storage_compatibility: version.database_header_number(),
        };
        for slot in 1..=2 {
            buffer.fill(0);
            header.write(&mut buffer[header_size(file_encryption.as_ref())..]);
            write_checked(
                &mut file,
                path,
                FILE_HEADER_SIZE as u64 * slot,
                &mut buffer,
                file_encryption.as_ref(),
            )?;
            log("WRITE", Some((buffer.len() as i64, FILE_HEADER_SIZE as u64 * slot)));
        }
        file.sync_all().map_err(|e| io_error(path, e))?;
        drop(file);
        let blocks = Self::open_logged(path, false, encryption, false, false)?;
        CREATED.with(|created| *created.borrow_mut() = Some(path.to_path_buf()));
        Ok(blocks)
    }

    /// How the file is encrypted, if it is.
    pub fn encryption(&self) -> Option<&FileEncryption> {
        self.encryption.as_ref()
    }

    /// `GetBlockHeaderSize`: what is in front of what a block holds.
    fn header_size(&self) -> usize {
        header_size(self.encryption.as_ref())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn main_header(&self) -> &MainHeader {
        &self.main_header
    }

    pub fn header(&self) -> DatabaseHeader {
        self.state.lock().header.clone()
    }

    pub fn block_alloc_size(&self) -> usize {
        self.state.lock().header.block_alloc_size as usize
    }

    /// `GetBlockSize`: what a block holds.
    pub fn block_size(&self) -> usize {
        self.block_alloc_size() - self.header_size()
    }

    /// The blocks that can be written to, without those a transaction still reads.
    pub fn free_list(&self) -> Vec<u64> {
        let mut state = self.state.lock();
        state.release();
        state.free_list.iter().copied().collect()
    }

    pub fn multi_use_blocks(&self) -> HashMap<u64, u32> {
        self.state.lock().multi_use_blocks.clone()
    }

    pub fn set_free_list(&self, free_list: BTreeSet<u64>, multi_use_blocks: HashMap<u64, u32>) {
        let mut state = self.state.lock();
        state.free_list = free_list;
        state.multi_use_blocks = multi_use_blocks;
    }

    /// The free list that a checkpoint wrote. The blocks among them that weren't free before may be read by `readers`,
    /// as those that an earlier checkpoint freed may be by others: they stay as they are until the last of these is gone
    /// (`free_blocks_in_use`, `ReleaseFreeBlockInUse`). In the file they are free, as nobody reads them after a crash.
    ///
    /// The checkpoint knows of the blocks before `end`. Of these, the ones in `free` that were taken ahead of a commit
    /// stay taken, whether it is still to come or came since the checkpoint began; the others that were are in the file.
    pub(super) fn checkpointed(
        &self,
        end: u64,
        mut free: BTreeSet<u64>,
        multi_use_blocks: HashMap<u64, u32>,
        readers: Vec<Weak<BlockReader>>,
    ) {
        let mut state = self.state.lock();
        state.release();
        state.ahead.retain(|block, _| *block >= end || free.contains(block));
        free.retain(|block| !state.ahead.contains_key(block));
        for held in &mut state.held {
            held.blocks.retain(|block| free.remove(block));
        }
        if readers.iter().any(|reader| reader.strong_count() > 0) {
            let blocks: BTreeSet<u64> = free.difference(&state.free_list).copied().collect();
            free.retain(|block| !blocks.contains(block));
            state.held.push(HeldBlocks { blocks, readers });
        }
        // what others took and gave back since it counted the blocks
        free.extend(state.free_list.range(end..));
        state.free_list = free;
        state.multi_use_blocks = multi_use_blocks;
        drop(state);
        self.step();
    }

    /// `SingleFileBlockManager::Truncate`, after a checkpoint: the free blocks at the end of the file leave the free
    /// list and the file, which is cut to the blocks before them (or to them, where it is longer).
    pub fn truncate(&self) -> Result<()> {
        // nobody writes a block between the count and the cut, so that a block taken since then isn't cut off
        let file = self.writer()?;
        let new_size = {
            let mut state = self.state.lock();
            state.release();
            while state.header.block_count > 0 && state.free_list.contains(&(state.header.block_count - 1)) {
                state.header.block_count -= 1;
                let last = state.header.block_count;
                state.free_list.remove(&last);
            }
            BLOCK_START + state.header.block_count * state.header.block_alloc_size
        };
        let size = file.metadata().map_err(|error| io_error(&self.path, error))?.len();
        if size > new_size {
            file.set_len(new_size).map_err(|error| io_error(&self.path, error))?;
            self.record(|| FileChange::SetLength(new_size));
        }
        drop(file);
        self.step();
        Ok(())
    }

    /// `MarkBlockAsUsed`: a block a log says holds rows is no longer free. The file has it, as the blocks of a
    /// log are synced before it names them.
    pub fn mark_used(&self, block: i64) -> Result<()> {
        let mut state = self.state.lock();
        match u64::try_from(block) {
            Ok(block) if block < state.header.block_count => {
                state.free_list.remove(&block);
                Ok(())
            }
            _ => Err(corrupted(&format!(
                "Corrupt WAL file: block id {block} of a row group is outside of the {} blocks of the database file",
                state.header.block_count
            ))),
        }
    }

    /// `GetFreeBlockId`: the lowest free block, or one past the others, taken ahead of a commit.
    pub(super) fn allocate_ahead(&self) -> TakenAhead {
        self.keep_needed_blocks();
        let mut state = self.state.lock();
        state.release();
        let block = state.take();
        let serial = state.next_serial;
        state.next_serial += 1;
        let ahead = state.ahead.insert(block, Ahead { serial, logged: false });
        debug_assert!(ahead.is_none(), "block {block} was taken already");
        debug_assert!(!state.held.iter().any(|held| held.blocks.contains(&block)));
        TakenAhead { block, serial }
    }

    /// Whether it is taken ahead of a commit whose log is still to come.
    pub(super) fn is_ahead(&self, taken: TakenAhead) -> bool {
        let ahead = self.state.lock().ahead.get(&taken.block).copied();
        ahead.is_some_and(|ahead| ahead.serial == taken.serial && !ahead.logged)
    }

    /// A log is about to name the block.
    pub(super) fn logged(&self, taken: TakenAhead) {
        if let Some(ahead) = self.state.lock().ahead.get_mut(&taken.block)
            && ahead.serial == taken.serial
        {
            ahead.logged = true;
        }
    }

    /// `MarkBlockAsModified` of a newly used block: nobody has it any more, and no log names it.
    pub(super) fn give_back_ahead(&self, taken: TakenAhead) {
        let mut state = self.state.lock();
        if (state.ahead.get(&taken.block)).is_some_and(|ahead| ahead.serial == taken.serial && !ahead.logged) {
            state.ahead.remove(&taken.block);
            state.free_list.insert(taken.block);
        }
    }

    /// Blocks for a checkpoint that begins, before it looks at the tables: of those that a log names already, it finds
    /// the ones that are still needed there, while one that a log names from now on stays taken past the checkpoint.
    /// Without `reuse` it takes none that are free now.
    pub(super) fn begin_checkpoint(&self, reuse: bool) -> CheckpointBlocks<'_> {
        self.keep_needed_blocks();
        let mut state = self.state.lock();
        state.release();
        state.ahead.retain(|_, ahead| !ahead.logged);
        CheckpointBlocks {
            blocks: self,
            reuse,
            taken: Vec::new(),
            writes_header: false,
        }
    }

    /// Before the first block is handed out: in a file of up to 0.4.3, metadata that is needed can be in a block that
    /// the file says is free. Nobody gets such a block until the next checkpoint, which writes that metadata again and
    /// finds out anew what is free.
    fn keep_needed_blocks(&self) {
        self.needed_kept.call_once(|| {
            let free = self.free_list().into_iter().collect();
            let needed = super::metadata::free_blocks_gone_on_to(self, &free);
            self.state.lock().free_list.retain(|block| !needed.contains(block));
        });
    }

    /// The metadata blocks and the free sub-blocks of each, as a mask.
    pub fn metadata_blocks(&self) -> BTreeMap<u64, u64> {
        self.state.lock().metadata_blocks.clone()
    }

    /// Whether the last checkpoint says that nothing is in the sub-block at `pointer`. Files from before v0.9 don't say.
    pub fn is_free_sub_block(&self, pointer: super::metadata::MetaBlockPointer) -> bool {
        let blocks = &self.state.lock().metadata_blocks;
        let free = blocks.get(&pointer.block_id());
        !blocks.is_empty()
            && free.is_none_or(|free| free.checked_shr(pointer.block_index() as u32).unwrap_or(1) & 1 == 1)
    }

    pub fn set_metadata_blocks(&self, blocks: BTreeMap<u64, u64>) {
        self.state.lock().metadata_blocks = blocks;
    }

    /// Large inserts write their blocks ahead of the commit, past the blocks that the last checkpoint
    /// knows of, and name them in the log. `MarkBlockAsUsed` of each comes down to this when nothing
    /// is going to be written.
    pub fn include_blocks_past_checkpoint(&self) -> Result<()> {
        let length = self.reader.len().map_err(|error| io_error(&self.path, error))?;
        let mut state = self.state.lock();
        let blocks = length.saturating_sub(BLOCK_START) / state.header.block_alloc_size;
        state.header.block_count = state.header.block_count.max(blocks);
        Ok(())
    }

    fn location(&self, block_id: u64) -> Result<u64> {
        let state = self.state.lock();
        if block_id >= state.header.block_count {
            return Err(corrupt(format!(
                "block {block_id} is past the end of the file, which has {} blocks",
                state.header.block_count
            )));
        }
        Ok(BLOCK_START + block_id * state.header.block_alloc_size)
    }

    /// `Read`: the block without its checksum, which is verified. Of a block that a checkpoint stopped in the middle of
    /// writing over, in a file opened to be read, that is what its copy holds.
    pub fn read_block(&self, block_id: u64) -> Result<Vec<u8>> {
        self.read_in_place(block_id)
            .or_else(|error| self.read_copy(block_id).ok_or(error))
    }

    /// [`Self::read_block`] of a metadata block. Under `IGNORE_METADATA_CHECKSUMS` one whose checksum is wrong is read
    /// too, and noted; otherwise the error says how it may be. Not in an encrypted file: what a checkpoint wrote over a
    /// part of a block, its nonce included, leaves the rest of it without what it takes to decrypt it.
    pub fn read_metadata_block(&self, block_id: u64) -> Result<Vec<u8>> {
        let mut error = match self.read_block(block_id) {
            Ok(block) => return Ok(block),
            Err(error) => error,
        };
        // blocks that can't be read at all are none of this
        let Ok((found, data)) = self.read_unverified(block_id) else {
            return Err(error);
        };
        match (self.unverified.get(), &self.encryption) {
            (Some(unverified), None) => {
                unverified.lock().insert(block_id, found);
                return Ok(data);
            }
            (Some(_), Some(_)) => {
                error.message += &format!(
                    "\n{OPTION} can't help here: the database is encrypted, and a block that was written over in part \
                     can't be decrypted. See {MANUAL_PAGE}"
                );
            }
            (None, None) => {
                error.message += &format!(
                    "\nThis block holds metadata. If the damage is from a crash during a checkpoint, the data may all be \
                     there: ATTACH the file with (READ_ONLY, {OPTION}) to read it. See {MANUAL_PAGE}"
                );
            }
            (None, Some(_)) => error.message += &format!("\nSee {MANUAL_PAGE}"),
        }
        Err(error)
    }

    /// Block `block_id` as it is in the file, with both its checksums.
    fn read_unverified(&self, block_id: u64) -> Result<(UnverifiedBlock, Vec<u8>)> {
        let location = self.location(block_id)?;
        let mut block = vec![0; self.block_alloc_size()];
        self.read_at(location, &mut block)?;
        let data = block.split_off(BLOCK_HEADER_SIZE);
        let found = UnverifiedBlock {
            block: block_id,
            location,
            stored: u64_at(&block, 0),
            computed: checksum(&data),
        };
        Ok((found, data))
    }

    /// `IGNORE_METADATA_CHECKSUMS`, of a file that is only read.
    pub fn ignore_metadata_checksums(&self) {
        self.unverified.get_or_init(Mutex::default);
    }

    pub fn ignores_metadata_checksums(&self) -> bool {
        self.unverified.get().is_some()
    }

    /// The metadata blocks read although their checksum is wrong.
    pub fn unverified_blocks(&self) -> Vec<UnverifiedBlock> {
        let unverified = self.unverified.get();
        unverified.map_or_else(Vec::new, |blocks| blocks.lock().values().copied().collect())
    }

    /// Fails for a block that the file doesn't have.
    pub(super) fn check_in_file(&self, block_id: u64) -> Result<()> {
        self.location(block_id).map(drop)
    }

    fn read_in_place(&self, block_id: u64) -> Result<Vec<u8>> {
        self.read_block_at(block_id, self.location(block_id)?)
    }

    fn read_block_at(&self, block_id: u64, location: u64) -> Result<Vec<u8>> {
        if self.is_remote() {
            // one range request for the block, not two, or the disk cache
            let mut blocks = self.read_remote_blocks(block_id, 1, location)?;
            return Ok(blocks.pop().expect("one block was read"));
        }
        if let Some(encryption) = &self.encryption {
            let mut block = vec![0; self.block_alloc_size()];
            self.read_at(location, &mut block)?;
            encryption.decrypt_block(&mut block)?;
            verify_checksum(&block, ENCRYPTED_BLOCK_HEADER_SIZE, location)?;
            return Ok(block.split_off(ENCRYPTED_BLOCK_HEADER_SIZE));
        }
        let mut sum = [0; BLOCK_HEADER_SIZE];
        let mut buffer = vec![0; self.block_alloc_size() - BLOCK_HEADER_SIZE];
        self.read_at(location, &mut sum)?;
        self.read_at(location + BLOCK_HEADER_SIZE as u64, &mut buffer)?;
        let (stored, computed) = (u64::from_le_bytes(sum), checksum(&buffer));
        if stored != computed {
            return Err(corrupt(format!(
                "computed checksum {computed} does not match stored checksum {stored} in block at location {location}"
            )));
        }
        Ok(buffer)
    }

    /// `ReadBlocks`: blocks `first` to `first + count - 1`, read with one read (one range request of a remote
    /// file), each without its checksum, which is verified.
    pub fn read_blocks(&self, first: u64, count: usize) -> Result<Vec<Vec<u8>>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let location = self.location(first)?;
        // the last block has to be in the file too
        self.location(first + count as u64 - 1)?;
        if self.is_remote() {
            return self.read_remote_blocks(first, count, location);
        }
        let mut run = vec![0; self.block_alloc_size() * count];
        self.read_at(location, &mut run)?;
        self.decode_run(&run, location)
    }

    /// The blocks of `run`, read from `location`, each without its checksum, which is verified (and decrypted first
    /// in an encrypted file).
    fn decode_run(&self, run: &[u8], location: u64) -> Result<Vec<Vec<u8>>> {
        let size = self.block_alloc_size();
        run.chunks_exact(size)
            .enumerate()
            .map(|(index, block)| {
                let at = location + (index * size) as u64;
                if let Some(encryption) = &self.encryption {
                    let mut block = block.to_vec();
                    encryption.decrypt_block(&mut block)?;
                    verify_checksum(&block, ENCRYPTED_BLOCK_HEADER_SIZE, at)?;
                    return Ok(block.split_off(ENCRYPTED_BLOCK_HEADER_SIZE));
                }
                let (sum, buffer) = block.split_at(BLOCK_HEADER_SIZE);
                let stored = u64::from_le_bytes(sum.try_into().expect("a block has its checksum"));
                let computed = checksum(buffer);
                if stored != computed {
                    return Err(corrupt(format!(
                        "computed checksum {computed} does not match stored checksum {stored} in block at location {at}"
                    )));
                }
                Ok(buffer.to_vec())
            })
            .collect()
    }

    /// Blocks `first..first + count` of a remote file, at `location`: from the disk cache where it has all of them,
    /// otherwise with one read of the file, whose blocks the cache then keeps. Cached blocks that do not verify are
    /// dropped and read from the file.
    fn read_remote_blocks(&self, first: u64, count: usize, location: u64) -> Result<Vec<Vec<u8>>> {
        let size = self.block_alloc_size();
        let cache = self.disk_cache.get();
        if let Some(run) = cache.and_then(|cache| cache.get(first, count, size)) {
            match self.decode_run(&run, location) {
                Ok(blocks) => return Ok(blocks),
                Err(_) => cache.expect("the blocks came from it").forget(first, count),
            }
        }
        let mut run = vec![0; size * count];
        self.read_at(location, &mut run)?;
        let blocks = self.decode_run(&run, location)?;
        if let Some(cache) = cache {
            cache.put(first, &run, size);
        }
        Ok(blocks)
    }

    /// Caches the blocks this remote file reads in `cache`, while `remote_block_cache_directory` names a folder. Not
    /// a local file, nor a remote one whose file system gives neither an ETag nor a modification time: a change to it
    /// could not be seen. The cache keeps one version of the file apart from the next by those, its size and its
    /// block size.
    pub fn use_disk_cache(&self, cache: &std::sync::Arc<super::remote_block_cache::RemoteBlockCache>) {
        let Source::Remote(handle) = &self.reader else {
            return;
        };
        if let Some(file) = cache.open(&self.path.to_string_lossy(), &**handle, self.block_alloc_size()) {
            let _ = self.disk_cache.set(file);
        }
    }

    /// Where the blocks of this remote file are cached on disk, and its logs with them, if they are.
    pub(super) fn disk_cache(&self) -> Option<&super::remote_block_cache::RemoteBlockFile> {
        self.disk_cache.get()
    }

    /// The bytes of the file at `location`, read with no lock held.
    fn read_at(&self, location: u64, buffer: &mut [u8]) -> Result<()> {
        crate::execution::profiler::track_read(buffer.len());
        self.reader
            .read_exact_at(buffer, location)
            .map_err(|e| read_error(&self.path, e, location))
    }

    /// Whether the file is a remote one (`IsRemote`), which is read-only.
    pub fn is_remote(&self) -> bool {
        matches!(self.reader, Source::Remote(_))
    }

    /// The file written; a remote one is not.
    fn writer(&self) -> Result<parking_lot::MutexGuard<'_, File>> {
        self.file.as_ref().map(Mutex::lock).ok_or_else(|| {
            Error::new(
                ErrorKind::Internal,
                format!("the remote database file \"{}\" is read-only", self.path.display()),
            )
        })
    }

    /// `Write`: `data` is what a block holds. The block must be in the current header's count or
    /// be a new one, which grows it.
    pub fn write_block(&self, block_id: u64, data: &[u8]) -> Result<()> {
        let alloc_size = self.block_alloc_size();
        let header_size = self.header_size();
        if data.len() != alloc_size - header_size {
            return Err(Error::new(
                ErrorKind::Internal,
                format!("a block holds {} bytes, not {}", alloc_size - header_size, data.len()),
            ));
        }
        let mut buffer = vec![0; alloc_size];
        buffer[header_size..].copy_from_slice(data);
        let location = BLOCK_START + block_id * alloc_size as u64;
        self.take_room()?;
        write_checked(
            &mut *self.writer()?,
            &self.path,
            location,
            &mut buffer,
            self.encryption.as_ref(),
        )?;
        self.unsynced.store(true, Ordering::SeqCst);
        self.log("WRITE", Some((buffer.len() as i64, location)));
        self.record(|| FileChange::Write {
            location,
            bytes: buffer.clone(),
        });
        {
            let mut state = self.state.lock();
            state.header.block_count = state.header.block_count.max(block_id + 1);
        }
        self.step();
        Ok(())
    }

    /// Writes over metadata blocks that the last header needs, each as (its id, what it holds now): that has all of what
    /// the last header needs of the block, and more. A crash in the middle of that would leave a block that is neither,
    /// so first a copy of each goes to the end of the file, to blocks that no header and no log knows of, and to the
    /// disk. The next open puts right what the crash left from it ([`Self::finish_writing_over`]). After the
    /// checkpoint the copies are past the blocks its header counts, so that [`Self::truncate`] takes them off the file.
    pub fn write_over(&self, blocks: &[(u64, &[u8])]) -> Result<()> {
        if blocks.is_empty() {
            return Ok(());
        }
        // of a checkpoint that failed: once the disk has what it wrote over, its copies are of no use
        let failed = !self.state.lock().taken_for_copies.is_empty();
        if failed {
            self.sync()?;
        }
        let (iteration, places) = {
            let mut state = self.state.lock();
            // past the blocks of the last header, where copies are looked for, whatever others write beside them
            debug_assert!(state.header.block_count >= state.blocks_in_header);
            while state.taken_for_copies.len() < blocks.len() {
                let block = state.take_at_end();
                state.taken_for_copies.push(block);
            }
            (state.header.iteration, state.taken_for_copies.clone())
        };
        let mut copies = BTreeMap::new();
        for (at, (block, data)) in places.into_iter().zip(blocks) {
            let mut copy = data.to_vec();
            let trailer_at = copy.len() - COPY_TRAILER_SIZE;
            copy[trailer_at..].copy_from_slice(&self.copy_trailer(*block, iteration));
            self.write_block(at, &copy)?;
            copies.insert(*block, vec![at]);
        }
        // the disk may take what follows before what came first, unless it is told to have that by now
        self.sync()?;
        self.state.lock().copies = copies;
        for (block, data) in blocks {
            self.write_block(*block, data)?;
        }
        Ok(())
    }

    fn copy_trailer(&self, block: u64, iteration: u64) -> [u8; COPY_TRAILER_SIZE] {
        let mut trailer = [0; COPY_TRAILER_SIZE];
        trailer[..16].copy_from_slice(&COPY_MAGIC);
        trailer[16..24].copy_from_slice(&block.to_le_bytes());
        trailer[24..32].copy_from_slice(&iteration.to_le_bytes());
        trailer[32..].copy_from_slice(&self.main_header.db_identifier);
        trailer
    }

    /// The copies a checkpoint that stopped left in a file of `size` bytes: past the blocks that the header counts, where
    /// a file that was closed has nothing, or at the end of a file that has fewer, as versions up to 0.2.2 cut it after a
    /// header that counted what was cut off. Only those made under this header count, as others can lack what it needs.
    /// Just their ends are read here, and nothing of a remote file.
    fn find_copies(&self, size: u64) {
        if self.is_remote() {
            return;
        }
        let header = self.header();
        // which block the one at `at` is a copy of
        let copied = |at: u64| {
            // one that can't be read is none
            let trailer = self.read_trailer(at).ok()?;
            let block = u64_at(&trailer, 16);
            (block < header.block_count && trailer == self.copy_trailer(block, header.iteration)).then_some(block)
        };
        let blocks = size.saturating_sub(BLOCK_START) / header.block_alloc_size;
        let counted = header.block_count.min(blocks);
        // those versions wrote nothing after them until the next header, so they are the last ones
        let mut start = counted;
        while start > 0 && copied(start - 1).is_some() {
            start -= 1;
        }
        let mut copies: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
        for at in start..blocks {
            if let Some(block) = copied(at) {
                copies.entry(block).or_default().push(at);
            }
        }
        self.state.lock().copies = copies;
    }

    /// The end of the block at `at`, where a copy has its trailer. Nothing is verified.
    fn read_trailer(&self, at: u64) -> Result<[u8; COPY_TRAILER_SIZE]> {
        let size = self.block_alloc_size();
        let location = BLOCK_START + at * size as u64;
        let mut trailer = [0; COPY_TRAILER_SIZE];
        self.read_at(location + (size - COPY_TRAILER_SIZE) as u64, &mut trailer)?;
        if let Some(encryption) = &self.encryption {
            let mut header = [0; ENCRYPTED_BLOCK_HEADER_SIZE];
            self.read_at(location, &mut header)?;
            encryption.decrypt_block_end(&header, size, &mut trailer);
        }
        Ok(trailer)
    }

    /// What block `block_id` holds by a copy of it that is whole, if there is one.
    fn read_copy(&self, block_id: u64) -> Option<Vec<u8>> {
        let (copies, iteration, size) = {
            let state = self.state.lock();
            let copies = state.copies.get(&block_id)?.clone();
            (copies, state.header.iteration, state.header.block_alloc_size)
        };
        copies.into_iter().rev().find_map(|at| {
            let mut data = self.read_block_at(at, BLOCK_START + at * size).ok()?;
            let trailer_at = data.len() - COPY_TRAILER_SIZE;
            if data[trailer_at..] != self.copy_trailer(block_id, iteration) {
                return None;
            }
            data[trailer_at..].fill(0);
            Some(data)
        })
    }

    /// Before anything else is written to a file that a checkpoint stopped in the middle of: blocks that it didn't write
    /// over whole are written again from their copies. This can't wait until one is read, as the next blocks written may
    /// go to where the copies are; for the same reason the disk has to have the blocks first, also those that are whole.
    fn finish_writing_over(&self) -> Result<()> {
        let blocks: Vec<u64> = self.state.lock().copies.keys().copied().collect();
        if blocks.is_empty() {
            return Ok(());
        }
        for block in blocks {
            // without a copy that is whole, the block is as it was: reading it says if it is damaged
            if self.read_in_place(block).is_err()
                && let Some(data) = self.read_copy(block)
            {
                self.write_block(block, &data)?;
            }
        }
        self.sync()?;
        self.state.lock().copies.clear();
        Ok(())
    }

    /// `FileSync`, during which others can go on writing blocks. After one that failed, the blocks may never get to the
    /// disk, even if the next one succeeds.
    pub(super) fn sync(&self) -> Result<()> {
        self.sync_held(&self.syncing.lock())?;
        self.step();
        Ok(())
    }

    fn sync_held(&self, _syncing: &parking_lot::MutexGuard<'_, ()>) -> Result<()> {
        let Source::Local(file) = &self.reader else {
            return self.writer().map(drop);
        };
        // first, so that a block written meanwhile waits for the next one
        self.unsynced.store(false, Ordering::SeqCst);
        let result = if self.failing.swap(false, Ordering::SeqCst) {
            Err(std::io::Error::other("a test has this sync fail"))
        } else {
            file.sync_all()
        };
        result.map_err(|e| {
            self.unsynced.store(true, Ordering::SeqCst);
            io_error(&self.path, e)
        })?;
        self.record(|| FileChange::Sync);
        Ok(())
    }

    /// `FlushBulkAppendBlocksAndSync`: has the blocks written until now on the disk, before a log names them.
    pub fn sync_blocks(&self) -> Result<()> {
        let syncing = self.syncing.lock();
        if self.unsynced.load(Ordering::SeqCst) {
            self.sync_held(&syncing)?;
        }
        Ok(())
    }

    /// For tests: the next sync of the file fails.
    #[doc(hidden)]
    pub fn fail_next_sync(&self) {
        self.failing.store(true, Ordering::SeqCst);
    }

    /// For tests: the disk takes `blocks` more blocks, and then it is full, until it has room again.
    #[doc(hidden)]
    pub fn leave_room(&self, blocks: usize) {
        self.room.store(blocks, Ordering::SeqCst);
    }

    fn take_room(&self) -> Result<()> {
        if self.room.load(Ordering::Relaxed) == usize::MAX {
            return Ok(());
        }
        let left = (self.room).fetch_update(Ordering::SeqCst, Ordering::SeqCst, |room| room.checked_sub(1));
        (left.map(|_| ())).map_err(|_| io_error(&self.path, std::io::ErrorKind::StorageFull.into()))
    }

    /// For tests: records what is done to the file from now on, and gives what was since the last call.
    #[doc(hidden)]
    pub fn record_changes(&self) -> Vec<FileChange> {
        self.recorded.lock().replace(Vec::new()).unwrap_or_default()
    }

    /// For tests: `step` runs after each change to the file and to what is free, with no lock held, until another is set.
    #[doc(hidden)]
    pub fn at_each_step(&self, step: Option<Step>) {
        self.steps.set.store(step.is_some(), Ordering::SeqCst);
        *self.steps.step.lock() = step;
    }

    fn step(&self) {
        if self.steps.set.load(Ordering::Relaxed) {
            // what it does itself is no step
            let step = self.steps.step.lock().take();
            if let Some(mut step) = step {
                step();
                *self.steps.step.lock() = Some(step);
            }
        }
    }

    fn record(&self, change: impl FnOnce() -> FileChange) {
        if let Some(changes) = &mut *self.recorded.lock() {
            changes.push(change());
        }
    }

    /// `WriteHeader`: makes `header` the current one. The blocks it needs must be on disk, and they
    /// are synced before it goes out, so that a crash leaves either this header or the last.
    /// `DatabaseHeader::SetStorageVersionInDatabaseHeader`: the version the file is in.
    pub fn storage_version(&self) -> Result<StorageVersion> {
        let read = self.header().storage_compatibility;
        let main = self.main_version.load(Ordering::SeqCst);
        if main == DEPRECATED_VERSION_NUMBER || read >= StorageVersion::V2_0_0.0 {
            return match read {
                69 | 70 => Ok(StorageVersion(read)),
                _ => Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!("Unsupported Storage Version '{read}' in the database header!"),
                )),
            };
        }
        StorageVersion::from_serialization_number(read).ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidInput,
                format!("Deprecated Serialization Version '{read}' is not found!"),
            )
        })
    }

    /// `RewriteMainHeader`: the main header of a file whose version changes, to say the new one.
    pub fn rewrite_main_header(&self, version: StorageVersion) -> Result<()> {
        let number = main_header_version_number(version);
        if self.main_version.load(Ordering::SeqCst) == number {
            return Ok(());
        }
        let mut file = self.writer()?;
        let mut buffer = vec![0; FILE_HEADER_SIZE];
        read_checked(&self.reader, &self.path, 0, &mut buffer, None)?;
        buffer[BLOCK_HEADER_SIZE + 4..BLOCK_HEADER_SIZE + 12].copy_from_slice(&number.to_le_bytes());
        write_checked(&mut file, &self.path, 0, &mut buffer, None)?;
        self.log("WRITE", Some((buffer.len() as i64, 0)));
        self.record(|| FileChange::Write {
            location: 0,
            bytes: buffer.clone(),
        });
        drop(file);
        self.main_version.store(number, Ordering::SeqCst);
        Ok(())
    }

    pub fn write_header(&self, header: DatabaseHeader) -> Result<()> {
        self.sync()?;
        self.write_synced_header(header)
    }

    /// [`Self::write_header`] once the disk has all blocks. The blocks after those it counts stay as they are.
    pub(super) fn write_synced_header(&self, mut header: DatabaseHeader) -> Result<()> {
        let mut file = self.writer()?;
        // only a checkpoint changes these
        let slot = {
            let state = self.state.lock();
            header.iteration = state.header.iteration + 1;
            1 - state.active_header
        };
        let mut buffer = vec![0; FILE_HEADER_SIZE];
        header.write(&mut buffer[self.header_size()..]);
        let location = FILE_HEADER_SIZE as u64 * (slot as u64 + 1);
        write_checked(&mut file, &self.path, location, &mut buffer, self.encryption.as_ref())?;
        self.log("WRITE", Some((buffer.len() as i64, location)));
        self.record(|| FileChange::Write {
            location,
            bytes: buffer.clone(),
        });
        file.sync_all().map_err(|e| io_error(&self.path, e))?;
        self.record(|| FileChange::Sync);
        let mut state = self.state.lock();
        state.active_header = slot;
        state.blocks_in_header = header.block_count;
        header.block_count = header.block_count.max(state.header.block_count);
        state.header = header;
        // they were of the last header's blocks
        state.copies.clear();
        let copies = std::mem::take(&mut state.taken_for_copies);
        state.free_list.extend(copies);
        drop((state, file));
        self.step();
        Ok(())
    }
}

/// `GenerateDBIdentifier`: only has to tell files apart, for logs that end up with the wrong one.
fn new_db_identifier(path: &Path) -> [u8; DB_IDENTIFIER_LEN] {
    use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
    use std::time::{SystemTime, UNIX_EPOCH};
    let time = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |t| t.as_nanos());
    let mut result = [0; DB_IDENTIFIER_LEN];
    for (part, bytes) in result.chunks_exact_mut(8).enumerate() {
        let hash = BuildHasherDefault::<DefaultHasher>::default().hash_one((
            part,
            time,
            pintaildb_common::platform::process_id(),
            path,
        ));
        bytes.copy_from_slice(&hash.to_le_bytes());
    }
    result
}

/// `GetBlockHeaderSize`: the checksum, and in front of it the nonce and tag of an encrypted file.
fn header_size(encryption: Option<&FileEncryption>) -> usize {
    if encryption.is_some() {
        ENCRYPTED_BLOCK_HEADER_SIZE
    } else {
        BLOCK_HEADER_SIZE
    }
}

/// `CheckChecksum`: the checksum in the 8 bytes before `header_size` is that of what follows.
fn verify_checksum(block: &[u8], header_size: usize, location: u64) -> Result<()> {
    let stored = u64_at(block, header_size - BLOCK_HEADER_SIZE);
    let computed = checksum(&block[header_size..]);
    if stored != computed {
        return Err(corrupt(format!(
            "computed checksum {computed} does not match stored checksum {stored} in block at location {location}"
        )));
    }
    Ok(())
}

fn read_error(path: &Path, error: std::io::Error, location: u64) -> Error {
    if error.kind() == std::io::ErrorKind::UnexpectedEof {
        return corrupt(format!("the file ends before the block at location {location}"));
    }
    // a remote file system's own error (an HTTP status), as it is
    if let Some(inner) = error.get_ref().and_then(|inner| inner.downcast_ref::<Error>()) {
        return inner.clone();
    }
    io_error(path, error)
}

/// `ReadAndChecksum`, decrypting an encrypted file's header or block.
fn read_checked(
    source: &Source,
    path: &Path,
    location: u64,
    buffer: &mut [u8],
    encryption: Option<&FileEncryption>,
) -> Result<()> {
    crate::execution::profiler::track_read(buffer.len());
    source
        .read_exact_at(buffer, location)
        .map_err(|e| read_error(path, e, location))?;
    if let Some(encryption) = encryption {
        encryption.decrypt_block(buffer)?;
    }
    verify_checksum(buffer, header_size(encryption), location)
}

/// `ChecksumAndWrite`, encrypting the header or block of an encrypted file (`buffer` holding it at its header size).
fn write_checked(
    file: &mut File,
    path: &Path,
    location: u64,
    buffer: &mut [u8],
    encryption: Option<&FileEncryption>,
) -> Result<()> {
    let header_size = header_size(encryption);
    let sum = checksum(&buffer[header_size..]);
    buffer[header_size - BLOCK_HEADER_SIZE..header_size].copy_from_slice(&sum.to_le_bytes());
    if let Some(encryption) = encryption {
        encryption.encrypt_block(buffer)?;
    }
    file.seek(SeekFrom::Start(location)).map_err(|e| io_error(path, e))?;
    crate::execution::profiler::track_write(buffer.len());
    file.write_all(buffer).map_err(|e| io_error(path, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn a_storage_block_read_in_is_of_the_size_the_allocator_maps() {
        assert_eq!(
            DEFAULT_BLOCK_ALLOC_SIZE as usize - BLOCK_HEADER_SIZE,
            pintaildb_common::alloc::STORAGE_BLOCK_BYTES
        );
    }

    fn directory(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("pintail-blocks-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn a_new_file_has_no_blocks() {
        let directory = directory("new");
        let path = directory.join("new.db");
        drop(SingleFileBlockManager::create(&path, 16384, StorageVersion::DEFAULT, None).unwrap());
        let blocks = SingleFileBlockManager::open(&path, true, None).unwrap();
        let header = blocks.header();
        assert_eq!(header.iteration, 0);
        assert_eq!(header.meta_block, INVALID_BLOCK);
        assert_eq!(header.block_count, 0);
        assert_eq!(blocks.block_size(), 16384 - BLOCK_HEADER_SIZE);
        assert!(blocks.main_header().library_git_desc.starts_with("pintaildb"));
        assert!(blocks.read_block(0).is_err());
        assert!(
            SingleFileBlockManager::create(&path, 16384, StorageVersion::DEFAULT, None).is_err(),
            "it is there"
        );
        std::fs::remove_dir_all(&directory).unwrap();
    }

    /// Neither what writes ahead nor the cut at the end of the file gets blocks that were freed while somebody read them.
    #[test]
    fn freed_blocks_wait_for_those_who_read_them() {
        let directory = directory("held");
        let blocks =
            SingleFileBlockManager::create(&directory.join("held.db"), 16384, StorageVersion::DEFAULT, None).unwrap();
        for block in 0..8 {
            blocks
                .write_block(block, &vec![block as u8; blocks.block_size()])
                .unwrap();
        }
        let free = |ids: &[u64]| -> BTreeSet<u64> { ids.iter().copied().collect() };
        let (first, second) = (Arc::new(BlockReader), Arc::new(BlockReader));
        blocks.checkpointed(8, free(&[1]), HashMap::new(), Vec::new());
        assert_eq!(blocks.free_list(), [1]);
        // 1 was free before, and nobody reads it
        blocks.checkpointed(8, free(&[1, 2, 7]), HashMap::new(), vec![Arc::downgrade(&first)]);
        assert_eq!(blocks.free_list(), [1]);
        let readers = vec![Arc::downgrade(&first), Arc::downgrade(&second)];
        blocks.checkpointed(8, free(&[1, 2, 3, 7]), HashMap::new(), readers);
        assert_eq!(blocks.free_list(), [1]);
        blocks.truncate().unwrap();
        assert_eq!(blocks.header().block_count, 8);
        assert_eq!((blocks.allocate_ahead().block, blocks.allocate_ahead().block), (1, 8));
        // those of the first checkpoint, which the second reader came after
        drop(first);
        assert_eq!(blocks.free_list(), [2, 7]);
        assert_eq!(blocks.allocate_ahead().block, 2);
        drop(second);
        assert_eq!(blocks.free_list(), [3, 7]);
        // a checkpoint that takes a block makes it nobody's
        blocks.checkpointed(9, free(&[7]), HashMap::new(), Vec::new());
        assert_eq!(blocks.free_list(), [7]);
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn blocks_and_headers_survive_reopening_and_headers_take_turns() {
        let directory = directory("blocks");
        let path = directory.join("blocks.db");
        let blocks = SingleFileBlockManager::create(&path, 16384, StorageVersion::DEFAULT, None).unwrap();
        let data = vec![7; blocks.block_size()];
        blocks.write_block(0, &data).unwrap();
        blocks.write_block(1, &vec![9; blocks.block_size()]).unwrap();
        assert!(blocks.write_block(2, &[1, 2, 3]).is_err());

        let mut header = blocks.header();
        header.meta_block = 1;
        blocks.write_header(header.clone()).unwrap();
        header.meta_block = 0;
        blocks.write_header(header).unwrap();
        drop(blocks);

        let blocks = SingleFileBlockManager::open(&path, true, None).unwrap();
        assert_eq!(blocks.header().iteration, 2);
        assert_eq!(blocks.header().meta_block, 0);
        assert_eq!(blocks.header().block_count, 2);
        assert_eq!(blocks.read_block(0).unwrap(), data);

        // the last header that made it to disk wins, so a torn one takes us back a step
        let mut bytes = std::fs::read(&path).unwrap();
        let newest = FILE_HEADER_SIZE * if blocks.state.lock().active_header == 0 { 1 } else { 2 };
        drop(blocks);
        bytes[newest + BLOCK_HEADER_SIZE] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        assert!(
            SingleFileBlockManager::open(&path, true, None).is_err(),
            "C++ gives up here too"
        );
        std::fs::remove_dir_all(&directory).unwrap();
    }

    /// Versions up to 0.2.2 cut a file after a header that counts what was cut off, and the copies of the next
    /// checkpoint are then before that count.
    #[test]
    fn copies_at_the_end_of_a_file_that_was_cut_are_found() {
        let directory = directory("cut");
        let path = directory.join("cut.db");
        let blocks = SingleFileBlockManager::create(&path, 16384, StorageVersion::DEFAULT, None).unwrap();
        let mut data = vec![7; blocks.block_size()];
        let trailer_at = data.len() - COPY_TRAILER_SIZE;
        data[trailer_at..].fill(0);
        for block in 0..3 {
            blocks.write_block(block, &data).unwrap();
        }
        let header = DatabaseHeader {
            block_count: 9,
            ..blocks.header()
        };
        blocks.write_header(header).unwrap();
        for (at, block) in [(3, 1), (4, 2)] {
            let mut copy = data.clone();
            copy[trailer_at..].copy_from_slice(&blocks.copy_trailer(block, 1));
            blocks.write_block(at, &copy).unwrap();
        }
        drop(blocks);
        let mut bytes = std::fs::read(&path).unwrap();
        for block in [1, 2] {
            bytes[BLOCK_START as usize + block * 16384 + 5000] ^= 1;
        }
        std::fs::write(&path, &bytes).unwrap();
        for read_only in [true, false, true] {
            let blocks = SingleFileBlockManager::open(&path, read_only, None).unwrap();
            assert_eq!(blocks.header().block_count, 9);
            for block in 0..3 {
                assert_eq!(blocks.read_block(block).unwrap(), data, "block {block}");
            }
        }
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn invalid_block_sizes_are_refused() {
        let directory = directory("size");
        for size in [0, 1000, 16385, 524288] {
            assert!(
                SingleFileBlockManager::create(&directory.join("x.db"), size, StorageVersion::DEFAULT, None).is_err()
            );
        }
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
