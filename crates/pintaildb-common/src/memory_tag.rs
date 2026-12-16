// Ported from cpp-baseline/src/include/pintaildb/common/enums/memory_tag.hpp and `GetMemoryTagValues` of
// cpp-baseline/src/common/enum_util.cpp @ rust-port-baseline
//
//! What the memory the buffer pool accounts for is used for, as `pintaildb_memory()` lists it.

/// `MemoryTag`, in its order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MemoryTag {
    BaseTable = 0,
    HashTable = 1,
    ParquetReader = 2,
    CsvReader = 3,
    OrderBy = 4,
    ArtIndex = 5,
    ColumnData = 6,
    Metadata = 7,
    OverflowStrings = 8,
    InMemoryTable = 9,
    Allocator = 10,
    Extension = 11,
    Transaction = 12,
    ExternalFileCache = 13,
    Window = 14,
    ObjectCache = 15,
}

/// `MEMORY_TAG_COUNT`
pub const MEMORY_TAG_COUNT: usize = 16;

impl MemoryTag {
    pub const ALL: [MemoryTag; MEMORY_TAG_COUNT] = [
        Self::BaseTable,
        Self::HashTable,
        Self::ParquetReader,
        Self::CsvReader,
        Self::OrderBy,
        Self::ArtIndex,
        Self::ColumnData,
        Self::Metadata,
        Self::OverflowStrings,
        Self::InMemoryTable,
        Self::Allocator,
        Self::Extension,
        Self::Transaction,
        Self::ExternalFileCache,
        Self::Window,
        Self::ObjectCache,
    ];

    pub fn index(self) -> usize {
        self as usize
    }

    /// `EnumUtil::ToString`
    pub fn name(self) -> &'static str {
        match self {
            Self::BaseTable => "BASE_TABLE",
            Self::HashTable => "HASH_TABLE",
            Self::ParquetReader => "PARQUET_READER",
            Self::CsvReader => "CSV_READER",
            Self::OrderBy => "ORDER_BY",
            Self::ArtIndex => "ART_INDEX",
            Self::ColumnData => "COLUMN_DATA",
            Self::Metadata => "METADATA",
            Self::OverflowStrings => "OVERFLOW_STRINGS",
            Self::InMemoryTable => "IN_MEMORY_TABLE",
            Self::Allocator => "ALLOCATOR",
            Self::Extension => "EXTENSION",
            Self::Transaction => "TRANSACTION",
            Self::ExternalFileCache => "EXTERNAL_FILE_CACHE",
            Self::Window => "WINDOW",
            Self::ObjectCache => "OBJECT_CACHE",
        }
    }
}

/// `MemoryInformation`: a row of `pintaildb_memory()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryInformation {
    pub tag: MemoryTag,
    /// what the tag holds in memory now
    pub size: u64,
    /// what of it went to temporary files
    pub evicted_data: u64,
}

/// What `pragma_database_size()` and `pintaildb_memory()` read of the instance's buffer pool. The pool
/// belongs to the storage, above the binder, so the client passes it in as this.
pub trait MemoryUsage: Send + Sync {
    /// `BufferManager::GetUsedMemory`
    fn used_memory(&self) -> u64;
    /// `BufferManager::GetMaxMemory`
    fn max_memory(&self) -> u64;
    /// `BufferManager::GetMemoryUsageInfo`: a row per tag, in the order of [`MemoryTag::ALL`]
    fn memory_usage_info(&self) -> Vec<MemoryInformation>;
}
