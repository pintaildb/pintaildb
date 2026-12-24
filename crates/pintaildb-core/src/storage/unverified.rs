//! Reading a file whose metadata blocks don't have the checksum they say (`ATTACH ... (READ_ONLY,
//! IGNORE_METADATA_CHECKSUMS)`).
//!
//! A checkpoint adds what it writes of the metadata to blocks that have room, in the places the last checkpoint left
//! free, and leaves the rest of such a block as it is. Up to 0.2.0, and in the C++ baseline, one that was stopped in the
//! middle of that left a block that is partly new: all that the last checkpoint wrote is there, but the checksum is of
//! the whole block, and so the file doesn't open. The file says which places the last checkpoint uses, and those are all
//! that is read here. A block can also be damaged in those, by a failing disk for example, which nothing tells apart
//! for sure: so everything the metadata says is read when the file is attached, and has to make sense.

use super::block_manager::{SingleFileBlockManager, corrupt};
use super::buffer_manager::BufferManager;
use super::checkpoint::{StoredEntry, StoredTable};
use super::table_data::DiskTable;
use pintaildb_common::Result;
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

/// The option of `ATTACH`.
pub const OPTION: &str = "IGNORE_METADATA_CHECKSUMS";
/// The page of the manual on files that don't open.
pub const MANUAL_PAGE: &str = "https://pintaildb.github.io/pintaildb/storage/damaged/";

/// A metadata block that was read although its checksum is wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnverifiedBlock {
    pub block: u64,
    /// where in the file it is
    pub location: u64,
    pub stored: u64,
    pub computed: u64,
}

/// What was read of the logs beside a file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LogRead {
    pub bytes: u64,
    /// how many of them come after the last commit that is whole: a commit that was never confirmed, or damage
    pub left_out: u64,
}

/// What attaching a file with the option passed over.
#[derive(Debug, Clone, Default)]
pub struct Unverified {
    pub blocks: Vec<UnverifiedBlock>,
    /// how many of the 64 parts of each of `blocks` are in use
    pub parts: Vec<u32>,
    /// `None` without a log
    pub log: Option<LogRead>,
}

/// The columns of the result of an `ATTACH` with the option.
pub fn listing_columns() -> (Vec<String>, Vec<LogicalType>) {
    let columns = [
        ("database_name", LogicalType::VARCHAR),
        ("block_id", LogicalType::BIGINT),
        ("file_offset", LogicalType::BIGINT),
        ("parts_in_use", LogicalType::BIGINT),
        ("stored_checksum", LogicalType::UBIGINT),
        ("computed_checksum", LogicalType::UBIGINT),
        ("log_bytes", LogicalType::BIGINT),
        ("log_bytes_left_out", LogicalType::BIGINT),
    ];
    columns.into_iter().map(|(name, ty)| (name.to_string(), ty)).unzip()
}

impl Unverified {
    /// A row in those columns for each block, for the database attached as `database`.
    pub fn listing(&self, database: &str) -> Vec<Vec<Value>> {
        let log = |part: fn(LogRead) -> u64| match self.log {
            Some(log) => Value::bigint(part(log) as i64),
            None => Value::null(LogicalType::BIGINT),
        };
        let rows = self.blocks.iter().zip(&self.parts).map(|(block, &parts)| {
            vec![
                Value::varchar(database),
                Value::bigint(block.block as i64),
                Value::bigint(block.location as i64),
                Value::bigint(i64::from(parts)),
                Value::ubigint(block.stored),
                Value::ubigint(block.computed),
                log(|log| log.bytes),
                log(|log| log.left_out),
            ]
        });
        rows.collect()
    }
}

/// The blocks read so far whose checksum was passed over, with how many of their parts are in use.
pub(super) fn found(blocks: &SingleFileBlockManager, log: Option<LogRead>) -> Unverified {
    let metadata: BTreeMap<u64, u64> = blocks.metadata_blocks();
    let found = blocks.unverified_blocks();
    Unverified {
        parts: found
            .iter()
            .map(|found| metadata.get(&found.block).map_or(0, |free| free.count_zeros()))
            .collect(),
        blocks: found,
        log,
    }
}

/// Reads all that the metadata of `entries` says, so that what can't be so is found now and not taken for rows later:
/// the row groups make up the table, each column has the rows of its row group, and all of them are in blocks of rows.
pub(super) fn check(buffer: &Arc<BufferManager>, entries: &[StoredEntry]) -> Result<()> {
    let blocks = buffer.block_manager();
    let (metadata, free) = (blocks.metadata_blocks(), blocks.free_list());
    for entry in entries {
        let StoredEntry::Table(table) = entry else { continue };
        let wrong = |what: &str| corrupt(format!("table \"{}\": {what}", table.name));
        check_row_groups(table).map_err(wrong)?;
        let disk = DiskTable::new(buffer.clone(), (**table).clone())?;
        for block in disk.all_column_blocks()? {
            blocks.check_in_file(block)?;
            if metadata.contains_key(&block) || free.binary_search(&block).is_ok() {
                return Err(wrong(&format!("block {block} is not one of rows")));
            }
        }
    }
    Ok(())
}

fn check_row_groups(table: &StoredTable) -> std::result::Result<(), &'static str> {
    let (mut rows, mut next) = (0u64, 0u64);
    for group in &table.row_groups {
        if group.row_start < next {
            return Err("its row groups are not one after the other");
        }
        let end = group.row_start.checked_add(group.tuple_count);
        next = end.ok_or("a row group has no end")?;
        rows += group.tuple_count;
    }
    // where damaged rows are left out, their row groups are gone
    if rows != table.total_rows && table.skipped_rows.is_empty() {
        return Err("its row groups don't have as many rows as it");
    }
    if next > table.next_row_id {
        return Err("it has rows past its last one");
    }
    Ok(())
}
