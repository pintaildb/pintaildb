//! The storage engine: the C++ baseline's `src/storage`, in step with its file format (see Phase 9 in
//! `docs/ARCHITECTURE.md`). For now it reads database files, into memory.

pub mod ahead;
pub mod appended;
pub mod bitpacking;
pub mod block_manager;
pub mod buffer_manager;
pub mod buffer_pool;
mod checked_values;
pub mod checkpoint;
pub mod checksum;
mod column_scan;
pub mod compression;
pub mod damaged;
mod dict_fsst_analyze;
mod dict_fsst_compress;
pub mod encode;
pub mod encryption;
pub mod external_file_cache;
pub mod file_limits;
pub mod file_lock;
mod float_codecs;
mod fsst;
pub(crate) mod index_data;
pub mod layered;
pub mod log_writer;
pub mod metadata;
mod old_string_analyze;
mod packed_column;
pub mod remote_block_cache;
pub mod roaring;
pub mod serialization;
pub mod snappy;
pub mod sqlite_files;
pub mod statistics;
mod string_table;
pub mod table_data;
pub mod temporary_memory_manager;
pub mod unverified;
pub mod wal;
pub mod writer;

use crate::catalog::Catalog;
use block_manager::SingleFileBlockManager;
use buffer_manager::BufferManager;
use pintaildb_common::{Error, ErrorKind, Result};
use std::path::Path;
use std::sync::Arc;

/// Whether there is a database in the file: a new database starts as a missing or empty file.
/// `DBPathAndType::CheckMagicBytes`: a file that is not a C++ baseline (or SQLite) database but that one of
/// the replacement scans reads (`parquet`, `csv`, `tsv`, `json`, `jsonl`, `ndjson`, maybe compressed).
pub fn is_open_file(path: &Path) -> bool {
    let Some(first) = sqlite_files::first_bytes(path) else {
        return false;
    };
    let (header, read) = first;
    if read >= 12 && &header[8..12] == b"DUCK" || sqlite_files::is_sqlite(&first) {
        return false;
    }
    if read >= 4 && &header[..4] == b"PAR1" {
        return true;
    }
    let lower = path.to_string_lossy().to_lowercase();
    let lower = [".gz", ".zst"]
        .iter()
        .find_map(|c| lower.strip_suffix(c))
        .unwrap_or(&lower);
    ["parquet", "csv", "tsv", "json", "jsonl", "ndjson"]
        .iter()
        .any(|suffix| lower.ends_with(&format!(".{suffix}")))
}

/// Whether the local file at `path` is a SQLite database, by its first bytes.
pub fn is_sqlite_file(path: &Path) -> bool {
    // (a pipe gives its bytes only once)
    path.is_file() && sqlite_files::first_bytes(path).is_some_and(|first| sqlite_files::is_sqlite(&first))
}

pub fn is_database_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.len() > 0)
}

/// Puts what the last checkpoint of the file at `path` left into `catalog`, with what its write-ahead
/// log committed since. The tables stay in the file, which is what the result reads them through.
/// `encryption` is what `ATTACH` gave to open an encrypted file with, and `abort_on_wal_failure` refuses a log
/// that ends torn (`debug_abort_on_wal_failure`). The blocks it reads take from `pool`, the instance's.
pub fn load_database(
    path: &Path,
    catalog: &Catalog,
    read_only: bool,
    encryption: Option<&encryption::EncryptionRequest>,
    abort_on_wal_failure: bool,
    pool: &Arc<buffer_pool::BufferPool>,
) -> Result<Arc<BufferManager>> {
    let blocks = Arc::new(SingleFileBlockManager::open(path, read_only, encryption)?);
    let ignore_checksums = catalog.unverified.lock().is_some();
    if ignore_checksums {
        blocks.ignore_metadata_checksums();
    }
    blocks.use_disk_cache(&pool.remote_block_cache());
    let buffer = BufferManager::new(blocks, pool.clone());
    use crate::execution::profiler::time_metric;
    metadata::load_free_list(&buffer)?;
    buffer.prefetch_metadata();
    let mut log = None;
    let records = time_metric("storage.attach_replay_wal_latency", || {
        wal::read_records(
            path,
            &buffer,
            abort_on_wal_failure,
            &mut log,
            &mut catalog.damaged_logs.lock(),
        )
    })?;
    let mut stored = time_metric("storage.attach_load_storage_latency", || {
        checkpoint::read_catalog(&buffer)
    })?;
    if let Some(skipped) = &mut *catalog.skipped_rows.lock() {
        *skipped = damaged::skip_damaged_rows(&buffer, &mut stored.entries)?;
    }
    if ignore_checksums {
        unverified::check(&buffer, &stored.entries)?;
    }
    let mut replay = wal::Replay::new(buffer.clone(), catalog);
    // up to 0.2.3 a file has its schemas one after the other, so that a table can come before what it is made of
    stored.entries.sort_by_key(checkpoint::StoredEntry::load_order);
    for entry in stored.entries {
        replay.add_entry(entry)?;
    }
    time_metric("storage.attach_replay_wal_latency", || replay.replay(records))?;
    if ignore_checksums {
        *catalog.unverified.lock() = Some(unverified::found(buffer.block_manager(), log));
    }
    Ok(buffer)
}

/// [`wal::replayed_end`]: where the replayed log of the file at `path` goes on, and its entries' version.
pub fn replayed_log_end(path: &Path, buffer: &BufferManager) -> Result<wal::ReplayedLog> {
    wal::replayed_end(path, buffer)
}

/// `TryRemoveFile`.
fn remove_if_there(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(pintaildb_common::Error::new(
            pintaildb_common::ErrorKind::Io,
            format!("{}: {error}", path.display()),
        )),
        _ => Ok(()),
    }
}

/// Whether a write-ahead log is next to the file at `path`.
pub fn has_log(path: &Path) -> bool {
    let mut log = path.as_os_str().to_owned();
    log.push(".wal");
    std::fs::metadata(log).is_ok()
}

/// A new database file in `version`, encrypted as `encryption` asks, for `load_database`.
pub fn create_database(
    path: &Path,
    block_size: Option<u64>,
    version: pintaildb_common::serializer::StorageVersion,
    encryption: Option<&encryption::EncryptionRequest>,
) -> Result<()> {
    if std::fs::metadata(path).is_ok() {
        std::fs::remove_file(path).map_err(|e| Error::new(ErrorKind::Io, format!("{}: {e}", path.display())))?;
    }
    let block_size = block_size.unwrap_or(block_manager::DEFAULT_BLOCK_ALLOC_SIZE);
    SingleFileBlockManager::create(path, block_size, version, encryption).map(drop)
}

/// Whether checkpoints can go into this file: in the version of the file, from v0.10.2 on.
pub fn takes_checkpoints(buffer: &BufferManager) -> bool {
    buffer.block_manager().storage_version().is_ok()
}

/// `TableCatalogEntry::GetInfo()->ToString()`: the CREATE TABLE of `table`, as EXPORT DATABASE writes it.
pub fn table_create_sql(
    schema: &crate::catalog::SchemaCatalogEntry,
    table: &crate::catalog::TableCatalogEntry,
) -> Result<String> {
    let info = writer::table_info("", schema, table, None)?;
    let serialization::generated::CreateInfoKind::CreateTableInfo(stored) = info.kind else {
        unreachable!("a table's info is a CreateTableInfo");
    };
    let (mut definition, _) = checkpoint::table_definition(&schema.key(), stored)?;
    definition.name.qualification = if schema.name.eq_ignore_ascii_case(crate::catalog::DEFAULT_SCHEMA) {
        Vec::new()
    } else {
        schema.path.clone()
    };
    Ok(definition.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{ColumnDefinition, OnCreateConflict, TableCatalogEntry, TableConstraint, UsedType};
    use crate::execution::constraints::current_keys;

    const FILES: [&str; 3] = ["parsed_v100.db", "parsed_v150.db", "parsed_v200.db"];

    fn test_pool() -> Arc<buffer_pool::BufferPool> {
        buffer_pool::BufferPool::new(crate::execution::temporary::default_memory_limit())
    }

    fn load(file: &str) -> Catalog {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../pintaildb/tests/fixtures")
            .join(file);
        let catalog = Catalog::new("test");
        load_database(&path, &catalog, true, None, false, &test_pool()).unwrap();
        catalog
    }

    /// The bitmasks that C++ wrote have to mean what the allocator takes them to mean, at the
    /// sizes C++ gave the segments, or nothing it writes could be read by the C++ baseline.
    #[test]
    fn stored_arts_are_laid_out_as_the_allocator_lays_them_out() {
        use crate::execution::art::allocator::{FixedSizeAllocator, PREFIX_METADATA_SIZE, segment_sizes};
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../pintaildb/tests/fixtures/parsed_v200.db");
        let catalog = Catalog::new("test");
        let buffer = load_database(&path, &catalog, true, None, false, &test_pool()).unwrap();
        let block_size = buffer.block_manager().block_size();
        assert_eq!(block_size, 16_376);
        let mut buffers = 0;
        for entry in checkpoint::read_catalog(&buffer).unwrap().entries {
            let checkpoint::StoredEntry::Table(table) = entry else {
                continue;
            };
            for index in &table.indexes {
                let allocators = &index.allocator_infos;
                assert_eq!(allocators.len(), 9, "{}", index.name);
                let prefix_count = allocators[0].segment_size as usize - PREFIX_METADATA_SIZE;
                assert!((prefix_count + 1).is_multiple_of(8), "{}", index.name);
                for (info, size) in allocators.iter().zip(segment_sizes(prefix_count)) {
                    assert_eq!(info.segment_size as usize, size, "{}", index.name);
                    let allocator = FixedSizeAllocator::new(size, block_size);
                    for (pointer, count) in info.block_pointers.iter().zip(&info.segment_counts) {
                        let block = buffer.block_manager().read_block(pointer.block_id as u64).unwrap();
                        let stored = &block[pointer.offset as usize..];
                        assert_eq!(allocator.taken_segments(stored), *count as usize, "{}", index.name);
                        buffers += 1;
                    }
                }
            }
        }
        assert!(buffers > 0, "the fixture has to have an ART to compare with");
    }

    /// The C++ baseline opens no file with a table that depends on a type which is not where the file says.
    #[test]
    fn the_types_of_a_table_are_where_the_file_says() {
        use pintaildb_common::column_data::ColumnDataCollection;
        use pintaildb_common::types::LogicalType;
        let path = |names: &[&str]| names.iter().map(|name| name.to_string()).collect::<Vec<_>>();
        let catalog = Catalog::new("test");
        for schema in [&["a"][..], &["b"], &["b", "c"]] {
            catalog
                .create_schema_path(&path(schema), OnCreateConflict::Error)
                .unwrap();
        }
        let schema = |names: &[&str]| catalog.get_schema(&crate::catalog::schema_key(names)).unwrap();
        for (holder, name) in [(&["main"][..], "twice"), (&["b", "c"], "twice"), (&["a"], "in_a")] {
            let ty = LogicalType::INTEGER.with_alias(name);
            schema(holder)
                .create_type(name, ty, None, OnCreateConflict::Error)
                .unwrap();
        }
        let ty = LogicalType::INTEGER.with_alias("in_a");
        let table = TableCatalogEntry::new(
            "c".to_string(),
            "t".to_string(),
            vec![ColumnDefinition::new("i".to_string(), ty.clone())],
            ColumnDataCollection::new(vec![ty]),
            Vec::new(),
        );
        let stored = || -> Vec<_> {
            let info = writer::table_info("test", &schema(&["b", "c"]), &table, Some(&catalog)).unwrap();
            let set = info.dependencies.map(|d| d.set).unwrap_or_default();
            set.into_iter()
                .map(|d| (d.entry.name, d.entry.schema, d.entry.schema_path))
                .collect()
        };
        let uses = [
            ("main", "twice"),
            ("main", "twice"),
            ("a", "in_a"),
            ("a", "nowhere"),
            ("temp", "in_a"),
        ];
        *table.type_dependencies.lock() = uses
            .map(|(schema, name)| ("i".to_string(), UsedType::named(schema, name)))
            .to_vec();
        assert_eq!(
            stored(),
            [
                ("twice".to_string(), "main".to_string(), path(&["main"])),
                ("in_a".to_string(), "a".to_string(), path(&["a"])),
            ]
        );
        // what a file did not say is not said by the next one
        catalog.attach_used_types(&table, &[("in_a".to_string(), Vec::new())], &[]);
        assert_eq!(table.type_dependencies.lock().len(), 1);
        assert_eq!(stored(), []);
        let info = writer::table_info("test", &schema(&["b", "c"]), &table, Some(&catalog)).unwrap();
        assert_eq!(info.tags, [("pintaildb_unclear_type:in_a".to_string(), String::new())]);
    }

    /// An ART that the C++ baseline wrote, read by the tree as it is. `tools/check_art.py` makes the files.
    #[test]
    #[ignore = "needs the files of tools/check_art.py"]
    fn an_art_that_pintaildb_wrote_can_be_read() {
        use crate::execution::art::allocator::FixedSizeAllocator;
        use crate::execution::art::key::ArtKey;
        use crate::execution::art::pointer::{IndexPointer, NodePtr};
        use crate::execution::art::tree::{AppendMode, Art, Conflict};
        const ROWS: i64 = 20_000;
        let text = |row: i64| format!("https://example.com/items/{row}");
        let files = std::env::var("PINTAILDB_ART_FILES").expect("the files to read");
        for file in files.split(':') {
            let catalog = Catalog::new("test");
            let buffer = load_database(Path::new(file), &catalog, true, None, false, &test_pool()).unwrap();
            let block_size = buffer.block_manager().block_size();
            let tables = checkpoint::read_catalog(&buffer).unwrap().entries.into_iter();
            let table = tables
                .filter_map(|entry| match entry {
                    checkpoint::StoredEntry::Table(table) => Some(table),
                    _ => None,
                })
                .find(|table| table.name == "t")
                .expect("the table of the script");
            assert_eq!(table.indexes.len(), 4, "{file}");
            for index in &table.indexes {
                let mut allocators = Vec::new();
                for info in &index.allocator_infos {
                    let mut allocator = FixedSizeAllocator::new(info.segment_size as usize, block_size);
                    for ((id, pointer), count) in info
                        .buffer_ids
                        .iter()
                        .zip(&info.block_pointers)
                        .zip(&info.segment_counts)
                    {
                        let block = buffer.block_manager().read_block(pointer.block_id as u64).unwrap();
                        allocator.load_buffer(*id, &block[pointer.offset as usize..], *count as usize);
                    }
                    allocators.push(allocator);
                }
                let root = NodePtr(IndexPointer::from_bits(index.root));
                let unique = !index.name.starts_with("idx_groups") && !index.name.starts_with("idx_pairs");
                let mut art = Art::from_parts(allocators, root, unique);
                let scanned = art.scan().unwrap();
                let rows: usize = scanned.iter().map(|(_, rows)| rows.len()).sum();
                assert_eq!(rows, ROWS as usize, "{file} {}", index.name);
                assert!(scanned.windows(2).all(|pair| pair[0].0 < pair[1].0), "{}", index.name);
                let key_of = |row: i64| -> ArtKey {
                    match index.name.as_str() {
                        name if name.starts_with("idx_groups") => ArtKey::of((row % 7) as i32),
                        name if name.starts_with("idx_pairs") => {
                            let mut key = ArtKey::of_string(format!("group-{}", row % 300).as_bytes());
                            key.concat(&ArtKey::of(row % 11));
                            key
                        }
                        name if name.starts_with("PRIMARY") => ArtKey::of(row as i32),
                        _ => ArtKey::of_string(text(row).as_bytes()),
                    }
                };
                for row in (0..ROWS).step_by(97) {
                    assert!(
                        art.lookup(&key_of(row)).unwrap().contains(&row),
                        "{file} {} {row}",
                        index.name
                    );
                }
                // what it read has to be good for changing, too
                for row in (0..ROWS).step_by(3) {
                    assert!(art.erase(&key_of(row), row).unwrap(), "{file} {} {row}", index.name);
                }
                for row in (0..ROWS).step_by(3) {
                    assert_eq!(
                        art.insert(&key_of(row), row, AppendMode::Default).unwrap(),
                        Conflict::None
                    );
                }
                let again: usize = art.scan().unwrap().iter().map(|(_, rows)| rows.len()).sum();
                assert_eq!(again, ROWS as usize, "{file} {}", index.name);
            }
        }
    }

    fn keys(table: &TableCatalogEntry) -> Vec<(Vec<String>, bool)> {
        table
            .keys()
            .into_iter()
            .map(|key| (key.names, key.primary_key))
            .collect()
    }

    fn names(names: &[&str], primary_key: bool) -> (Vec<String>, bool) {
        (names.iter().map(ToString::to_string).collect(), primary_key)
    }

    #[test]
    fn primary_keys_and_unique_constraints_come_along() {
        for file in FILES {
            let catalog = load(file);
            let parent = catalog.get_table(None, "parent").unwrap();
            assert_eq!(
                keys(&parent),
                [names(&["id"], true), names(&["code"], false), names(&["a", "b"], false)],
                "{file}"
            );
            let compound = catalog.get_table(None, "compound").unwrap();
            assert_eq!(keys(&compound), [names(&["x", "y"], true)], "{file}");
            assert!(parent.columns[0].not_null, "{file}");
            // the keys come from the rows, as the file doesn't give them
            let rows = parent.rows().unwrap();
            let keys = current_keys(&parent, &rows).unwrap();
            let sizes: Vec<usize> = keys.as_ref().unwrap().iter().map(|k| k.len().unwrap()).collect();
            assert_eq!(sizes, [2, 2, 2], "{file}");
        }
    }

    #[test]
    fn foreign_keys_come_along() {
        for file in FILES {
            let catalog = load(file);
            let child = catalog.get_table(None, "child").unwrap();
            let foreign: Vec<_> = child
                .constraints
                .iter()
                .filter_map(|constraint| match constraint {
                    TableConstraint::ForeignKey(key) => Some(key),
                    _ => None,
                })
                .collect();
            assert_eq!(foreign.len(), 2, "{file}");
            let parent = foreign[0].referenced.as_ref().expect("another table");
            assert_eq!(parent.name, "parent", "{file}");
            assert!(
                foreign[1].referenced.is_none(),
                "{file}: a table that references itself"
            );
            let referenced = catalog.get_table(None, "parent").unwrap();
            assert_eq!(referenced.referenced_by.lock().len(), 1, "{file}");
        }
    }

    /// Only the columns that a scan reads are decoded.
    #[test]
    fn a_group_is_read_a_column_at_a_time() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../pintaildb/tests/fixtures/scan_v122880.db");
        let catalog = Catalog::new("test");
        load_database(&path, &catalog, true, None, false, &test_pool()).unwrap();
        let table = catalog.get_table(None, "big").unwrap();
        let source = table.source().unwrap();
        let chunk = source.read_group(1, &[0]).unwrap();
        assert_eq!(chunk.column_count(), 1);
        assert_eq!(chunk.len(), 130_000 - 122_880);
        assert_eq!(table.row_count(), 130_000);
        assert!(table.source().is_some());
    }

    #[test]
    fn indexes_come_along() {
        for file in FILES {
            let catalog = load(file);
            let table = catalog.get_table(None, "indexed").unwrap();
            let indexes = table.indexes.read();
            let found: Vec<(&str, bool)> = indexes.iter().map(|i| (i.name.as_str(), i.unique)).collect();
            assert_eq!(
                found,
                [
                    ("expression_index", false),
                    ("plain_index", false),
                    ("unique_index", true)
                ],
                "{file}"
            );
            let schema = catalog.schema_for(Some("other_schema")).unwrap();
            assert!(schema.get_index("other_index").is_some(), "{file}");
        }
    }
}
