//! The rows that a checkpoint of PintailDB 0.1.0 to 0.1.3 lost.
//!
//! Such a checkpoint could run between a commit's changes and its entry in the log. The block an append had left open
//! then had no place in the file yet, and the checkpoint wrote the id it had in memory ([`PROVISIONAL_BLOCK`] and up)
//! as where its segments are. What was in the block was mostly never written, and where it was, nothing in the file
//! says in which block. So the rows can't be had back, but the file says exactly which they are: those of the row
//! groups with a segment in a block of such an id. Other damage, such as a wrong checksum, is not looked for here.

use super::buffer_manager::{BufferManager, PROVISIONAL_BLOCK};
use super::checkpoint::{StoredEntry, StoredTable};
use super::metadata::MetadataChains;
use super::table_data::{DiskTable, column_blocks, read_persistent_column};
use pintaildb_common::Result;
use pintaildb_common::serializer::BinaryDeserializer;
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;
use std::ops::Range;
use std::sync::Arc;

/// A row group of which a column can't be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DamagedRows {
    pub schema: String,
    pub table: String,
    /// its number in the table, from 0, as in `pragma_storage_info`
    pub row_group: usize,
    /// the row id of its first row
    pub first_row_id: u64,
    /// the row id after that of its last row
    pub end_row_id: u64,
    /// how many rows it has, without those that were deleted when the file was last checkpointed
    pub rows: usize,
    /// the names of the columns that can't be read; the others can
    pub columns: Vec<String>,
    /// how many of its rows the log deletes or updates, which goes unapplied where the rows are left out
    pub log_changes: usize,
}

/// Rows that were left out of a table, as its log may still name them.
#[derive(Debug, Clone)]
pub struct SkippedRows {
    pub ids: Range<u64>,
    /// which of the database's [`DamagedRows`] they are
    pub entry: usize,
}

/// The columns in which `pintaildb_damaged_rows` and an `ATTACH` with `SKIP_DAMAGED_ROWS` give damaged rows.
pub fn listing_columns() -> (Vec<String>, Vec<LogicalType>) {
    let (bigint, varchar) = (LogicalType::BIGINT, LogicalType::VARCHAR);
    let columns = [
        ("database_name", varchar.clone()),
        ("schema_name", varchar.clone()),
        ("table_name", varchar.clone()),
        ("row_group_id", bigint.clone()),
        ("first_row_id", bigint.clone()),
        ("last_row_id", bigint.clone()),
        ("row_count", bigint),
        ("damaged_columns", LogicalType::list(varchar)),
        ("skipped", LogicalType::BOOLEAN),
        ("log_changes_left_out", LogicalType::BIGINT),
    ];
    columns.into_iter().map(|(name, ty)| (name.to_string(), ty)).unzip()
}

impl DamagedRows {
    /// Its row in those columns, for the database attached as `database`.
    pub fn listing_row(self, database: &str, skipped: bool) -> Result<Vec<Value>> {
        let columns = self.columns.into_iter().map(Value::varchar).collect();
        Ok(vec![
            Value::varchar(database),
            Value::varchar(self.schema),
            Value::varchar(self.table),
            Value::bigint(self.row_group as i64),
            Value::bigint(self.first_row_id as i64),
            Value::bigint(self.end_row_id as i64 - 1),
            Value::bigint(self.rows as i64),
            Value::list(LogicalType::VARCHAR, columns)?,
            Value::boolean(skipped),
            // without the option the log was applied
            match skipped {
                true => Value::bigint(self.log_changes as i64),
                false => Value::null(LogicalType::BIGINT),
            },
        ])
    }
}

/// The damaged row groups of `table`, whose rows `disk` has.
pub(super) fn damaged_rows(buffer: &BufferManager, table: &StoredTable, disk: &DiskTable) -> Result<Vec<DamagedRows>> {
    let mut damaged = Vec::new();
    let mut chains = MetadataChains::default();
    for (group, stored) in table.row_groups.iter().enumerate() {
        let mut columns = Vec::new();
        for (column, &pointer) in table.columns.iter().zip(&stored.data_pointers) {
            let mut d = BinaryDeserializer::new(chains.at(buffer, pointer)?);
            let mut blocks = Vec::new();
            column_blocks(&read_persistent_column(&mut d, Some(&column.ty))?, &mut blocks);
            if blocks.iter().any(|&block| block >= PROVISIONAL_BLOCK) {
                columns.push(column.name.clone());
            }
        }
        if !columns.is_empty() {
            damaged.push(DamagedRows {
                schema: table.schema.clone(),
                table: table.name.clone(),
                row_group: group,
                first_row_id: stored.row_start,
                end_row_id: stored.row_start + stored.tuple_count,
                rows: crate::catalog::TableSource::group_rows(disk, group),
                columns,
                log_changes: 0,
            });
        }
    }
    Ok(damaged)
}

/// Takes the damaged row groups out of the tables of `entries` and returns them. The other rows keep their ids, as
/// those after a row group whose rows were all deleted do.
pub(super) fn skip_damaged_rows(buffer: &Arc<BufferManager>, entries: &mut [StoredEntry]) -> Result<Vec<DamagedRows>> {
    let mut skipped = Vec::new();
    for entry in entries {
        let StoredEntry::Table(table) = entry else { continue };
        let disk = DiskTable::new(buffer.clone(), (**table).clone())?;
        let damaged = damaged_rows(buffer, table, &disk)?;
        if damaged.is_empty() {
            continue;
        }
        let mut group = 0;
        table.row_groups.retain(|_| {
            group += 1;
            damaged.iter().all(|damaged| damaged.row_group != group - 1)
        });
        // they count the rows that go, so that a least or greatest value of them could be one of those
        table.column_statistics.clear();
        table.skipped_rows = (skipped.len()..)
            .zip(&damaged)
            .map(|(entry, damaged)| SkippedRows {
                ids: damaged.first_row_id..damaged.end_row_id,
                entry,
            })
            .collect();
        skipped.extend(damaged);
    }
    Ok(skipped)
}
