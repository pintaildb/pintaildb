//! Ported from cpp-baseline/src/storage/wal_replay.cpp and the `Deserialize` of cpp-baseline/src/common/types/
//! {data_chunk,vector}.cpp @ rust-port-baseline.
//!
//! Reads the write-ahead log of a database file and applies what was committed. Files are only
//! opened read-only for now, so of the C++ replay this is the read-only path: logs stay as they are
//! and a checkpoint that didn't finish is not completed, only read around.
//!
//! All records are read before any is applied. What follows the last WAL_FLUSH was never committed,
//! and a log that stops halfway through a record is what a crash leaves, so neither is an error.

use super::block_manager::{DB_IDENTIFIER_LEN, corrupt};
use super::buffer_manager::BufferManager;
use super::checkpoint::{self, Converted, StoredEntry, StoredSequence, StoredTable};
use super::checksum::{checksum, length_of_checksum};
use super::index_data::SavedTree;
use super::metadata::MetaBlockPointer;
use super::serialization::custom::QualifiedName;
use super::serialization::generated::enums::{vector_type, wal_type};
use super::serialization::generated::{self as g};
use super::serialization::not_ported;
use super::table_data::{self, DiskTable, PersistentRowGroup, fill_vector, fixed_width};
use super::unverified::LogRead;
use crate::catalog::{Catalog, OnCreateConflict, RowIds, SequenceData, TableCatalogEntry};
use crate::planner::binder::Binder;
use crate::planner::logical::LogicalOperatorKind;
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::serializer::{BinaryDeserializer, BinarySerializer, Deserialize, SerializationOptions};
use pintaildb_common::storage_version::StorageVersion;
use pintaildb_common::types::{ListEntry, LogicalType, PhysicalType};
use pintaildb_common::value::Value;
use pintaildb_common::vector::{DataChunk, SelectionVector, Vector};
use pintaildb_common::{Error, ErrorKind, Result};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// `WAL_VERSION_NUMBER`: entries have their size and a checksum in front.
const FRAMED_VERSION: u64 = 2;
/// `WAL_ENCRYPTED_VERSION_NUMBER`.
const ENCRYPTED_VERSION: u64 = 3;
const FRAME_HEADER_SIZE: usize = 16;
const STANDARD_VECTOR_SIZE: usize = 2048;

/// Schema and name of an entry, as a record gives them.
type EntryName = (String, String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DropKind {
    Table,
    View,
    Sequence,
    Macro,
    TableMacro,
    Type,
    Index,
    /// a trigger, on the table of this name
    Trigger(String),
}

/// A record that changes the database.
pub(super) enum Record {
    Create(Box<StoredEntry>),
    /// the schemas from the outermost down to it
    CreateSchema(Vec<String>),
    DropSchema(Vec<String>),
    Drop(DropKind, EntryName),
    SequenceValue {
        name: EntryName,
        usage_count: u64,
        counter: i64,
        last_value: Option<i64>,
    },
    UseTable(EntryName),
    Insert(DataChunk),
    RowGroups(Vec<PersistentRowGroup>),
    Delete(DataChunk),
    /// C++ logs an update twice: the values, and with `validity` which of them are NULL.
    Update {
        column: usize,
        validity: bool,
        chunk: DataChunk,
    },
    /// `ReplayAlter`: an ALTER TABLE, run again
    Alter(pintaildb_parser::ast::AlterInfo),
}

/// What reading an entry leaves besides a `Record`.
enum Entry {
    Record(Record),
    Version,
    Checkpoint(MetaBlockPointer),
    Flush,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogKind {
    Main,
    Checkpoint,
}

/// What a file says that a log has to agree with.
struct FileState {
    db_identifier: [u8; DB_IDENTIFIER_LEN],
    iteration: u64,
    before_v2: bool,
    /// of an encrypted file, whose log is encrypted as well
    encryption: Option<super::encryption::FileEncryption>,
    storage_version: Option<StorageVersion>,
}

impl FileState {
    fn of(buffer: &BufferManager) -> Self {
        let blocks = buffer.block_manager();
        let header = blocks.header();
        Self {
            db_identifier: blocks.main_header().db_identifier,
            iteration: header.iteration,
            before_v2: checkpoint::is_before_v2(&header),
            encryption: blocks.encryption().cloned(),
            storage_version: blocks.storage_version().ok(),
        }
    }
}

/// `ThrowVersionError`.
fn version_error(wal_iteration: u64, file_iteration: u64) -> Error {
    let relation = if wal_iteration < file_iteration {
        "an older"
    } else {
        "a newer"
    };
    Error::new(
        ErrorKind::Io,
        format!(
            "WAL file does not match the database file. That means the WAL was created for {relation} version of \
             this database. File checkpoint iteration: {file_iteration}, WAL checkpoint iteration: {wal_iteration}"
        ),
    )
}

/// `QualifiedName` of a record, or the schema and name of logs from before v2.0.0.
fn entry_name(schema: String, name: String, path: Option<QualifiedName>) -> Result<EntryName> {
    let path = path.map(|name| name.path).unwrap_or_default();
    match path.as_slice() {
        [] => Ok((schema, name)),
        [schema, name] => Ok((schema.clone(), name.clone())),
        // [schema path..., name] of an entry in a nested schema
        [schemas @ .., name] if !schemas.is_empty() => Ok((crate::catalog::schema_key(schemas), name.clone())),
        _ => Err(corrupt("a log entry names no schema")),
    }
}

/// `ReplayAlter`: the type a column or field gets must be one that a column can have (`HasPhysicalType`), as altering
/// the table takes it for that.
fn check_altered_type(kind: &g::AlterTableInfoKind) -> Result<()> {
    let (what, ty) = match kind {
        g::AlterTableInfoKind::AddColumnInfo(info) => ("add column", &info.new_column.type_),
        g::AlterTableInfoKind::AddFieldInfo(info) => ("add field", &info.new_field.type_),
        g::AlterTableInfoKind::ChangeColumnTypeInfo(info) => ("alter type", &info.target_type),
        _ => return Ok(()),
    };
    if matches!(ty.physical_type(), PhysicalType::Invalid | PhysicalType::Unknown) {
        return Err(Error::new(
            ErrorKind::DataCorruption,
            format!("Corrupt WAL file: {what} entry with a type that no column can have"),
        ));
    }
    Ok(())
}

fn create(info: Option<Box<g::CreateInfo>>) -> Result<Record> {
    let info = *info.ok_or_else(|| corrupt("a log entry has no create info"))?;
    Ok(Record::Create(Box::new(match checkpoint::convert_entry(info, true)? {
        Converted::Entry(entry) => entry,
        Converted::Table(table) => StoredEntry::Table(table),
    })))
}

/// `ReplayCreateSchema`: the path of the schema, of which old logs only have the name.
fn schema_name(schema: String, path: Option<QualifiedName>) -> Result<Vec<String>> {
    let path = path.map(|name| name.path).unwrap_or_default();
    Ok(if path.is_empty() { vec![schema] } else { path })
}

/// The value of each row of a vector with an unknown number of them: the mask comes first.
fn is_valid(mask: Option<&[u8]>, row: usize) -> bool {
    mask.is_none_or(|mask| mask[row / 8] >> (row % 8) & 1 != 0)
}

/// `Vector::Deserialize`, always to a flat vector.
fn read_vector(d: &mut BinaryDeserializer<'_>, ty: &LogicalType, count: usize) -> Result<Vector> {
    let kind = d
        .read_optional_property::<u64>(90, "vector_type")?
        .unwrap_or(vector_type::FLAT_VECTOR);
    match kind {
        vector_type::FLAT_VECTOR => read_flat_vector(d, ty, count),
        vector_type::CONSTANT_VECTOR => {
            let mut vector = read_flat_vector(d, ty, 1)?;
            vector.slice(&SelectionVector::from_vec(vec![0; count]), count);
            vector.flatten(count);
            Ok(vector)
        }
        vector_type::DICTIONARY_VECTOR => {
            let selection = d.read_blob_property(91)?;
            if selection.len() != count * 4 {
                return Err(corrupt("a dictionary has a selection of the wrong size"));
            }
            let dict_count: u64 = d.read_property(92, "dict_count")?;
            let selection: Vec<u32> = selection
                .chunks_exact(4)
                .map(|index| u32::from_le_bytes(index.try_into().expect("4 bytes")))
                .collect();
            if selection.iter().any(|&index| u64::from(index) >= dict_count) {
                return Err(corrupt("a dictionary selection is out of range"));
            }
            let mut vector = read_vector(d, ty, dict_count as usize)?;
            vector.slice(&SelectionVector::from_vec(selection), count);
            vector.flatten(count);
            Ok(vector)
        }
        vector_type::SEQUENCE_VECTOR => {
            let start: i64 = d.read_property(91, "seq_start")?;
            let increment: i64 = d.read_property(92, "seq_increment")?;
            let width = fixed_width(ty.physical_type()).ok_or_else(|| corrupt("a sequence of another type"))?;
            let mut data = Vec::with_capacity(count * width);
            for row in 0..count as i128 {
                let value = i128::from(start) + i128::from(increment) * row;
                data.extend_from_slice(&value.to_le_bytes()[..width]);
            }
            let mut vector = Vector::new(ty.clone(), count);
            fill_vector(&mut vector, &data)?;
            Ok(vector)
        }
        other => Err(not_ported(&format!("a vector of type {other}"))),
    }
}

/// Lengths and bytes of strings, or a list of them in logs of old versions.
fn read_strings(d: &mut BinaryDeserializer<'_>, ty: &LogicalType, count: usize, mask: Option<&[u8]>) -> Result<Vector> {
    if d.has_property(107)? {
        let byte_length: u64 = d.read_property(107, "byte_data_length")?;
        let lengths = d.read_blob_property(108)?;
        let bytes = d.read_blob_property(109)?;
        if lengths.len() != count * 4 || bytes.len() as u64 != byte_length {
            return Err(corrupt("strings of the wrong size"));
        }
        // the strings are the bytes up to each end in turn, taken into the vector at once (a NULL is empty here, and
        // marked by the caller)
        let mut ends = Vec::with_capacity(count);
        let mut end = 0usize;
        for (row, length) in lengths.chunks_exact(4).enumerate() {
            if is_valid(mask, row) {
                end += u32::from_le_bytes(length.try_into().expect("4 bytes")) as usize;
                if end > bytes.len() {
                    return Err(corrupt("string lengths exceed the string data"));
                }
            }
            ends.push(end);
        }
        let mut vector = Vector::new(ty.clone(), count);
        vector.set_strs_owned(bytes[..end].to_vec(), &ends);
        return Ok(vector);
    }
    // logs of old versions: a list of the strings
    let mut row = 0;
    let strings = d.read_list(102, "data", |d| {
        let string = d.read_blob()?;
        row += 1;
        Ok(is_valid(mask, row - 1).then_some(string))
    })?;
    if strings.len() != count {
        return Err(corrupt("a vector has the wrong number of strings"));
    }
    let mut vector = Vector::new(ty.clone(), count);
    for (row, string) in strings.into_iter().enumerate() {
        if let Some(string) = string {
            vector.set_str(row, string);
        }
    }
    Ok(vector)
}

fn read_list_vector(
    d: &mut BinaryDeserializer<'_>,
    ty: &LogicalType,
    count: usize,
    mask: Option<&[u8]>,
) -> Result<Vector> {
    let list_size: u64 = d.read_property(104, "list_size")?;
    let mut entries = Vec::with_capacity(count.min(STANDARD_VECTOR_SIZE));
    let mut row = 0;
    d.read_list(105, "entries", |d| {
        let (offset, length): (u64, u64) =
            d.read_object_value(|d| Ok((d.read_property(100, "offset")?, d.read_property(101, "length")?)))?;
        let valid = is_valid(mask, row);
        row += 1;
        if valid && (offset > list_size || length > list_size - offset) {
            return Err(corrupt("a list entry is out of range"));
        }
        entries.push(if valid {
            ListEntry { offset, length }
        } else {
            ListEntry { offset: 0, length: 0 }
        });
        Ok(())
    })?;
    if entries.len() != count {
        return Err(corrupt("a vector has the wrong number of list entries"));
    }
    let child_type = ty.child_type().ok_or_else(|| corrupt("a list has no child type"))?;
    let child = d.read_object(106, "child", |d| read_vector(d, child_type, list_size as usize))?;
    let mut vector = Vector::new(ty.clone(), count);
    vector.data_mut::<ListEntry>()[..count].copy_from_slice(&entries);
    vector.set_list_size(list_size as usize);
    *vector.list_child_mut() = child;
    Ok(vector)
}

fn read_flat_vector(d: &mut BinaryDeserializer<'_>, ty: &LogicalType, count: usize) -> Result<Vector> {
    if ty.id() == pintaildb_common::types::LogicalTypeId::Variant {
        let stored = read_flat_vector(d, &pintaildb_common::variant::unshredded_type(), count)?;
        return pintaildb_common::variant::from_unshredded_vector(&stored, ty, count);
    }
    // `Vector::Deserialize` of a GEOMETRY: WKB, or the spatial extension's format before v1.5.0
    if ty.id() == pintaildb_common::types::LogicalTypeId::Geometry {
        const WKB: u8 = 1;
        const SPATIAL: u8 = 0;
        match d
            .read_optional_property::<u8>(99, "geometry_format")?
            .unwrap_or(SPATIAL)
        {
            WKB => {}
            SPATIAL => {
                // `Geometry::FromSpatialGeometry` of each blob
                let blobs = read_flat_vector(d, &LogicalType::BLOB, count)?;
                let mut result = Vector::new(ty.clone(), count.max(1));
                for row in 0..count {
                    let value = blobs.get_value(row);
                    match value.data() {
                        pintaildb_common::value::ValueData::Bytes(blob) if !value.is_null() => {
                            let wkb = pintaildb_common::geometry::from_spatial(blob)?;
                            result.set_value(
                                row,
                                &Value::new(ty.clone(), pintaildb_common::value::ValueData::Bytes(wkb))?,
                            )?;
                        }
                        _ => result.set_null(row, true),
                    }
                }
                return Ok(result);
            }
            _ => return Err(not_ported("a shredded GEOMETRY in a write-ahead log")),
        }
    } else if d.has_property(99)? {
        return Err(not_ported("extra vector data in a write-ahead log"));
    }
    let has_mask: bool = d.read_property(100, "has_validity_mask")?;
    let mask = if has_mask {
        let mask = d.read_blob_property(101)?;
        if mask.len() < count.div_ceil(8) {
            return Err(corrupt("a validity mask is too small"));
        }
        Some(mask)
    } else {
        None
    };
    let physical = ty.physical_type();
    let mut vector = match physical {
        PhysicalType::Varchar => read_strings(d, ty, count, mask)?,
        PhysicalType::List => read_list_vector(d, ty, count, mask)?,
        PhysicalType::Struct => {
            let mut fields = ty.struct_children().iter();
            let children = d.read_list(103, "children", |d| {
                let (_, field) = fields.next().ok_or_else(|| corrupt("a struct has too many children"))?;
                d.read_object_value(|d| read_vector(d, field, count))
            })?;
            if fields.next().is_some() {
                return Err(corrupt("a struct has too few children"));
            }
            let mut vector = Vector::new(ty.clone(), count);
            for (target, child) in vector.struct_children_mut().iter_mut().zip(children) {
                *target = child;
            }
            vector
        }
        PhysicalType::Array => {
            let size: u64 = d.read_property(103, "array_size")?;
            if ty.array_size().map(u64::from) != Some(size) {
                return Err(corrupt("an array of the wrong size"));
            }
            let child_rows = (size as usize)
                .checked_mul(count)
                .ok_or_else(|| corrupt("an array is too large"))?;
            let child_type = ty.child_type().ok_or_else(|| corrupt("an array has no child type"))?;
            let child = d.read_object(104, "child", |d| read_vector(d, child_type, child_rows))?;
            let mut vector = Vector::new(ty.clone(), count);
            *vector.array_child_mut() = child;
            vector
        }
        _ => {
            let width = fixed_width(physical).ok_or_else(|| not_ported(&format!("{ty} in a write-ahead log")))?;
            let data = d.read_blob_property(102)?;
            if Some(data.len()) != count.checked_mul(width) {
                return Err(corrupt("a vector has the wrong size"));
            }
            let mut vector = Vector::new(ty.clone(), count);
            fill_vector(&mut vector, data)?;
            vector
        }
    };
    for row in (0..count).filter(|&row| !is_valid(mask, row)) {
        vector.set_null(row, true);
    }
    Ok(vector)
}

/// A chunk from the bytes of [`super::log_writer::serialize_chunk`].
pub(crate) fn deserialize_chunk(bytes: &[u8]) -> Result<DataChunk> {
    read_chunk(&mut BinaryDeserializer::new(bytes), 100)
}

/// `DataChunk::Deserialize`.
fn read_chunk(d: &mut BinaryDeserializer<'_>, field_id: u16) -> Result<DataChunk> {
    d.read_object(field_id, "chunk", |d| {
        let rows: u32 = d.read_property(100, "rows")?;
        let types = d.read_list(101, "types", LogicalType::read_value)?;
        let mut types_left = types.iter();
        let columns = d.read_list(102, "columns", |d| {
            let ty = types_left
                .next()
                .ok_or_else(|| corrupt("a chunk has too many columns"))?;
            d.read_object_value(|d| read_vector(d, ty, rows as usize))
        })?;
        if columns.len() != types.len() || columns.is_empty() {
            return Err(corrupt("a chunk has the wrong number of columns"));
        }
        Ok(DataChunk::from_columns(columns, rows as usize))
    })
}

/// `ReplayIndexData`: the ART, which is only needed of an index whose key can't be evaluated (see "Indexes" in
/// `docs/ARCHITECTURE.md`): nothing of it is kept unless `keep`.
fn read_index_data(
    d: &mut BinaryDeserializer<'_>,
    info: &g::IndexStorageInfo,
    keep: bool,
) -> Result<Vec<Vec<Vec<u8>>>> {
    let mut allocators = info.allocator_infos.iter();
    d.read_list(103, "index_storage", |d| {
        let allocator = allocators.next().ok_or_else(|| corrupt("too much index data"))?;
        let mut buffers = Vec::new();
        for _ in &allocator.allocation_sizes {
            let buffer = d.read_blob()?;
            if keep {
                buffers.push(buffer.to_vec());
            }
        }
        Ok(buffers)
    })
}

struct Reader<'a> {
    file: &'a FileState,
    kind: LogKind,
    version: u64,
    /// `expected_checkpoint_id`: the log is one checkpoint old, which has to be the crash between
    /// the end of a checkpoint and the truncation of its log.
    expected_iteration: Option<u64>,
}

impl Reader<'_> {
    /// `ReplayVersion`.
    fn read_version(&mut self, d: &mut BinaryDeserializer<'_>) -> Result<()> {
        self.version = d.read_property(101, "version")?;
        if self.version == ENCRYPTED_VERSION && self.file.encryption.is_none() {
            return Err(Error::new(
                ErrorKind::Io,
                "Failed to read WAL: the WAL is marked as encrypted, but the database is not",
            ));
        }
        if self.version > ENCRYPTED_VERSION {
            let version = self.version;
            return Err(Error::new(
                ErrorKind::Io,
                format!("Failed to read WAL of version {version} - can only read version 1, 2 and 3 (encrypted)"),
            ));
        }
        let identifier: Vec<u8> = d.read_property_with_default(102, "db_identifier")?;
        let iteration: Option<u64> = d.read_optional_property(103, "checkpoint_iteration")?;
        let Some(iteration) = iteration.filter(|_| !identifier.is_empty()) else {
            return Ok(());
        };
        if identifier != self.file.db_identifier {
            return Err(Error::new(ErrorKind::Io, "WAL does not match database file."));
        }
        let expected = self.file.iteration;
        if iteration == expected {
            return Ok(());
        }
        if iteration + 1 == expected {
            self.expected_iteration = Some(expected);
            return Ok(());
        }
        if self.kind == LogKind::Checkpoint && iteration == expected + 1 {
            return Ok(());
        }
        Err(version_error(iteration, expected))
    }

    /// `ReplayEntry`.
    fn read_entry(&mut self, d: &mut BinaryDeserializer<'_>) -> Result<Entry> {
        d.read_object_value(|d| {
            let ty: u64 = d.read_property(100, "wal_type")?;
            self.read_body(d, ty)
        })
    }

    fn read_body(&mut self, d: &mut BinaryDeserializer<'_>, ty: u64) -> Result<Entry> {
        use wal_type::*;
        let record = match ty {
            WAL_VERSION => {
                self.read_version(d)?;
                return Ok(Entry::Version);
            }
            WAL_FLUSH => return Ok(Entry::Flush),
            CHECKPOINT => return Ok(Entry::Checkpoint(d.read_property(101, "meta_block")?)),
            CREATE_TABLE => create(g::WALCreateTable::read_members(d)?.table)?,
            CREATE_VIEW => create(g::WALCreateView::read_members(d)?.view)?,
            CREATE_SEQUENCE => create(g::WALCreateSequence::read_members(d)?.sequence)?,
            CREATE_MACRO => create(g::WALCreateMacro::read_members(d)?.macro_)?,
            CREATE_TABLE_MACRO => create(g::WALCreateTableMacro::read_members(d)?.table_macro)?,
            CREATE_TYPE => create(g::WALCreateType::read_members(d)?.type_)?,
            CREATE_TRIGGER => create(g::WALCreateTrigger::read_members(d)?.trigger)?,
            DROP_TRIGGER => {
                let e = g::WALDropTrigger::read_members(d)?;
                Record::Drop(
                    DropKind::Trigger(e.table),
                    entry_name(e.schema, e.name, e.qualified_name)?,
                )
            }
            CREATE_SCHEMA => {
                let entry = g::WALCreateSchema::read_members(d)?;
                Record::CreateSchema(schema_name(entry.schema, entry.qualified_name)?)
            }
            DROP_SCHEMA => {
                let entry = g::WALDropSchema::read_members(d)?;
                Record::DropSchema(schema_name(entry.schema, entry.qualified_name)?)
            }
            CREATE_INDEX => {
                let info: Option<Box<g::CreateInfo>> = d.read_property(101, "index_catalog_entry")?;
                let storage: g::IndexStorageInfo = d.read_property(102, "index_storage_info")?;
                let mut record = create(info)?;
                let index = match &mut record {
                    Record::Create(entry) => match &mut **entry {
                        StoredEntry::Index(info, _, tree) => Some((info, tree)),
                        _ => None,
                    },
                    _ => None,
                };
                // a key of columns alone can always be evaluated
                let index = index.filter(|(info, _)| match &info.kind {
                    pintaildb_parser::ast::CreateKind::Index { expressions, .. } => expressions
                        .iter()
                        .any(|e| !matches!(e.kind, pintaildb_parser::ast::ExprKind::ColumnRef(_))),
                    _ => false,
                });
                let buffers = read_index_data(d, &storage, index.is_some())?;
                if let (Some((_, tree)), Some(version)) = (index, self.file.storage_version) {
                    *tree = Some(Box::new(SavedTree::new(storage, Some(buffers), version)));
                }
                record
            }
            DROP_TABLE => {
                let e = g::WALDropTable::read_members(d)?;
                Record::Drop(DropKind::Table, entry_name(e.schema, e.name, e.qualified_name)?)
            }
            DROP_VIEW => {
                let e = g::WALDropView::read_members(d)?;
                Record::Drop(DropKind::View, entry_name(e.schema, e.name, e.qualified_name)?)
            }
            DROP_SEQUENCE => {
                let e = g::WALDropSequence::read_members(d)?;
                Record::Drop(DropKind::Sequence, entry_name(e.schema, e.name, e.qualified_name)?)
            }
            DROP_MACRO => {
                let e = g::WALDropMacro::read_members(d)?;
                Record::Drop(DropKind::Macro, entry_name(e.schema, e.name, e.qualified_name)?)
            }
            DROP_TABLE_MACRO => {
                let e = g::WALDropTableMacro::read_members(d)?;
                Record::Drop(DropKind::TableMacro, entry_name(e.schema, e.name, e.qualified_name)?)
            }
            DROP_TYPE => {
                let e = g::WALDropType::read_members(d)?;
                Record::Drop(DropKind::Type, entry_name(e.schema, e.name, e.qualified_name)?)
            }
            DROP_INDEX => {
                let e = g::WALDropIndex::read_members(d)?;
                Record::Drop(DropKind::Index, entry_name(e.schema, e.name, e.qualified_name)?)
            }
            SEQUENCE_VALUE => {
                let e = g::WALSequenceValue::read_members(d)?;
                Record::SequenceValue {
                    name: entry_name(e.schema, e.name, e.qualified_name)?,
                    usage_count: e.usage_count.unwrap_or(0),
                    counter: e.counter.unwrap_or(0),
                    last_value: e.last_value,
                }
            }
            USE_TABLE => {
                let e = g::WALUseTable::read_members(d)?;
                Record::UseTable(entry_name(e.schema, e.table, e.qualified_name)?)
            }
            INSERT_TUPLE => Record::Insert(read_chunk(d, 101)?),
            ROW_GROUP_DATA => Record::RowGroups(table_data::read_collection_data(d, 101)?),
            DELETE_TUPLE => Record::Delete(read_chunk(d, 101)?),
            UPDATE_TUPLE => {
                let path: Vec<u64> = d.read_property(101, "column_indexes")?;
                let chunk = read_chunk(d, 102)?;
                let (column, validity) = match *path.as_slice() {
                    [column] => (column, false),
                    // the first child of a column is its validity
                    [column, 0] => (column, true),
                    _ => return Err(not_ported("an update of a nested column in a write-ahead log")),
                };
                if chunk.column_count() != 2 {
                    return Err(corrupt("an update needs the values and the row ids"));
                }
                Record::Update {
                    column: column as usize,
                    validity,
                    chunk,
                }
            }
            ALTER_INFO => {
                let info = d.read_property::<Option<Box<g::ParseInfo>>>(101, "info")?;
                let Some(g::ParseInfoKind::AlterInfo(alter)) = info.map(|info| info.kind) else {
                    return Err(corrupt("an ALTER of a log is not an ALTER"));
                };
                // ADD of a UNIQUE constraint comes with the index it makes (`index_storage_info`)
                if let g::AlterInfoKind::AlterTableInfo(g::AlterTableInfo {
                    kind: g::AlterTableInfoKind::AddConstraintInfo(_),
                    ..
                }) = &alter.kind
                {
                    return Err(not_ported("ADD CONSTRAINT in a write-ahead log"));
                }
                if let g::AlterInfoKind::AlterTableInfo(g::AlterTableInfo { kind, .. }) = &alter.kind {
                    check_altered_type(kind)?;
                }
                Record::Alter(super::serialization::convert::alter_info(alter)?)
            }
            other => return Err(corrupt(format!("unknown write-ahead log entry {other}"))),
        };
        Ok(Entry::Record(record))
    }

    fn deserializer<'b>(&self, data: &'b [u8]) -> BinaryDeserializer<'b> {
        checkpoint::catalog_deserializer(data, self.file.before_v2)
    }

    /// `GetEntryDeserializer` and `ReplayEntry`: the next entry, and where the one after it starts.
    fn next(&mut self, data: &[u8], position: usize) -> Result<(Entry, usize)> {
        if self.version < FRAMED_VERSION {
            let mut d = self.deserializer(&data[position..]);
            let entry = self.read_entry(&mut d)?;
            return Ok((entry, position + d.position()));
        }
        let (frame, end) = self.frame(data, position)?;
        let entry = self.read_entry(&mut self.deserializer(&frame))?;
        Ok((entry, end))
    }

    /// Whether a transaction was committed in what follows `position`, where an entry can't be read: a crash leaves
    /// no such log.
    fn commits_after(&self, data: &[u8], mut position: usize) -> bool {
        if self.version < FRAMED_VERSION {
            return false;
        }
        while let Ok((frame, end)) = self.frame(data, position) {
            let mut ty = None;
            let _ = self.deserializer(&frame).read_object_value(|d| {
                ty = Some(d.read_property::<u64>(100, "wal_type")?);
                Ok(())
            });
            if ty == Some(wal_type::WAL_FLUSH) {
                return true;
            }
            position = end;
        }
        false
    }

    /// How many commits end behind an entry at `position` that can't be read, if that is not what a crash leaves; `None`
    /// where it can be.
    ///
    /// A commit is written in one piece that ends with a `WAL_FLUSH`, once the one before it is on the disk. So a
    /// process that stops leaves the start of the last commit, without that end. After a power cut, parts of the last
    /// commit can be missing (zeros) before others, its end among them. Neither leaves the end of a commit with more
    /// behind it, nor a wrong size in front of one. (The C++ baseline writes the commits of several connections before
    /// it has the disk take them all, so a power cut can leave zeros before the ends of several.) A log that was cut
    /// off, or has only zeros from the end of a commit on, can be either, and so can one of version 1, without
    /// checksums.
    fn commits_left_out(&self, data: &[u8], mut position: usize) -> Option<u64> {
        let framed = self.version >= FRAMED_VERSION;
        if framed {
            while let Ok((_, end)) = self.frame(data, position) {
                position = end;
            }
        } else if position != 0 {
            return None;
        }
        let (mut commits, mut last_end) = (0, 0);
        for end in self.commit_ends(data, position) {
            commits += 1;
            last_end = end;
        }
        if commits == 0 {
            return None;
        }
        // the first entry, the version, has no size; without it, none of the others can be read
        let size = data.get(position..position + 8).filter(|_| position != 0);
        let size = size.map_or(0, |size| u64::from_le_bytes(size.try_into().expect("8 bytes")));
        let overhead = match &self.file.encryption {
            Some(encryption) => 8 + encryption.log_entry_overhead(),
            None => FRAME_HEADER_SIZE,
        };
        if size.saturating_add(overhead as u64) <= (data.len() - position) as u64 {
            return (commits > 1 || last_end < data.len()).then_some(commits);
        }
        if self.file.encryption.is_some() {
            return Some(commits);
        }
        // an entry that a crash cut off has the right size, and what looks like the end of a commit can be in its
        // rows: a BLOB with a copy of a log. If the checksum is that of a part of what there is, the size is wrong.
        let entry = data.get(position + FRAME_HEADER_SIZE..)?;
        let stored = u64::from_le_bytes(
            data[position + 8..position + FRAME_HEADER_SIZE]
                .try_into()
                .expect("8 bytes"),
        );
        let starts_as_an_entry = matches!(entry, [100, 0, ty, ..] if u64::from(*ty) <= wal_type::WAL_FLUSH);
        (!starts_as_an_entry || length_of_checksum(entry, stored).is_some()).then_some(commits)
    }

    /// Where the `WAL_FLUSH` entries from `position` on end, wherever they start.
    fn commit_ends<'b>(&'b self, data: &'b [u8], position: usize) -> impl Iterator<Item = usize> + 'b {
        let payload = flush_payload();
        // all there is to look for in an encrypted log is the size, which stays plain
        let mut pattern = (payload.len() as u64).to_le_bytes().to_vec();
        let encryption = self.file.encryption.as_ref();
        if encryption.is_none() {
            pattern.extend_from_slice(&checksum(&payload).to_le_bytes());
            pattern.extend_from_slice(&payload);
        }
        let mut from = position;
        std::iter::from_fn(move || {
            loop {
                let start = from + memchr::memmem::find(data.get(from..)?, &pattern)?;
                let Some(encryption) = encryption else {
                    from = start + pattern.len();
                    return Some(from);
                };
                let end = start + pattern.len() + encryption.log_entry_overhead() + payload.len();
                from = start + 1;
                let entry = encryption.decrypt_log_entry(data.get(start + pattern.len()..end)?);
                if entry.is_ok_and(|(stored, entry)| entry == payload && stored == checksum(&payload)) {
                    from = end;
                    return Some(end);
                }
            }
        })
    }

    /// The bytes of the entry at `position`, whose checksum is right, and where the next one starts.
    fn frame<'b>(&self, data: &'b [u8], position: usize) -> Result<(Cow<'b, [u8]>, usize)> {
        // the size of the entry stays plain, then come the nonce, the encrypted checksum and entry, and GCM's tag
        if self.version == ENCRYPTED_VERSION
            && let Some(encryption) = &self.file.encryption
        {
            let size = data
                .get(position..position + 8)
                .map(|bytes| u64::from_le_bytes(bytes.try_into().expect("8 bytes")))
                .ok_or_else(|| torn("a log ends inside the header of an entry"))?;
            let start = position + 8;
            let end = usize::try_from(size)
                .ok()
                .and_then(|size| size.checked_add(encryption.log_entry_overhead()))
                .and_then(|framed| start.checked_add(framed))
                .filter(|&end| end <= data.len() && size != 0)
                .ok_or_else(|| {
                    torn(&format!(
                        "Corrupt Encrypted WAL file: entry size exceeded remaining data in file at byte position \
                         {start} (found entry with size {size} bytes, file size {} bytes)",
                        data.len()
                    ))
                })?;
            let (stored, entry) = encryption.decrypt_log_entry(&data[start..end])?;
            let computed = checksum(&entry);
            if stored != computed {
                return Err(Error::new(
                    ErrorKind::DataCorruption,
                    format!(
                        "Corrupt WAL file: entry at byte position {start} computed checksum {computed} does not \
                         match stored checksum {stored}"
                    ),
                ));
            }
            return Ok((Cow::Owned(entry), end));
        }
        let header = data
            .get(position..position + FRAME_HEADER_SIZE)
            .ok_or_else(|| torn("a log ends inside the header of an entry"))?;
        let size = u64::from_le_bytes(header[..8].try_into().expect("8 bytes"));
        let stored = u64::from_le_bytes(header[8..].try_into().expect("8 bytes"));
        let start = position + FRAME_HEADER_SIZE;
        let end = usize::try_from(size)
            .ok()
            .and_then(|size| start.checked_add(size))
            .filter(|&end| end <= data.len() && size != 0)
            .ok_or_else(|| torn("an entry exceeds the data in the log"))?;
        let frame = &data[start..end];
        let computed = checksum(frame);
        if stored != computed {
            return Err(Error::new(
                ErrorKind::DataCorruption,
                format!(
                    "Corrupt WAL file: entry at byte position {start} computed checksum {computed} does not match \
                     stored checksum {stored}"
                ),
            ));
        }
        Ok((Cow::Borrowed(frame), end))
    }
}

/// A `WAL_FLUSH` entry without what goes in front of it.
fn flush_payload() -> Vec<u8> {
    let mut s = BinarySerializer::new(SerializationOptions::default());
    s.write_object_value(|s| s.write_property(100, "wal_type", &wal_type::WAL_FLUSH));
    s.into_bytes()
}

/// A log of which a part could not be read and was left out, although it is not what a crash leaves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DamagedLog {
    path: PathBuf,
    size: u64,
    /// Where the part starts, which goes to the end of the log.
    position: u64,
    /// How many commits have their end in it. The one with the entry that can't be read may have lost its own.
    commits: u64,
    /// What came of [`Self::keep`]: the copy, or why there is none.
    copy: Option<std::result::Result<PathBuf, String>>,
}

impl DamagedLog {
    /// Copies the log beside itself, as the next checkpoint removes it: to its name with `.damaged`, or with a number
    /// after that if another log is there. One that was copied before is not copied again. The copy gets its name once
    /// all of it is on the disk, so a crash leaves the log, a whole copy or both.
    pub fn keep(&mut self) -> Result<()> {
        let copied = self.copied();
        self.copy = Some(copied.clone());
        copied.map(drop).map_err(|error| {
            let message = format!("the write-ahead log could not be copied, a part of which can't be read: {error}");
            Error::new(ErrorKind::Io, message)
        })
    }

    fn copied(&self) -> std::result::Result<PathBuf, String> {
        let failed = |path: &Path, error: std::io::Error| format!("{}: {error}", path.display());
        let mut number = 1;
        let copy = loop {
            let suffix = match number {
                1 => ".damaged".to_string(),
                _ => format!(".damaged{number}"),
            };
            let copy = with_suffix(&self.path, &suffix);
            match std::fs::symlink_metadata(&copy) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break copy,
                Err(error) => return Err(failed(&copy, error)),
                Ok(_) => {
                    if same_contents(&self.path, &copy).map_err(|error| failed(&copy, error))? {
                        return Ok(copy);
                    }
                }
            }
            number += 1;
        };
        let unfinished = with_suffix(&self.path, ".damaged.tmp");
        let written = self.write_copy(&unfinished, &copy);
        if written.is_err() {
            let _ = std::fs::remove_file(&unfinished);
        }
        written.map_err(|error| failed(&copy, error))?;
        Ok(copy)
    }

    fn write_copy(&self, unfinished: &Path, copy: &Path) -> std::io::Result<()> {
        // one that a crash left
        match std::fs::remove_file(unfinished) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        // for nobody else until it has the permissions of the log
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(unfinished)?;
        let mut log = std::fs::File::open(&self.path)?;
        std::io::copy(&mut log, &mut file)?;
        #[cfg(unix)]
        file.set_permissions(log.metadata()?.permissions())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(unfinished, copy)?;
        // the name has to be on the disk as well before the log goes; elsewhere a folder can't be opened as a file
        #[cfg(unix)]
        {
            let folder = copy.parent().filter(|folder| !folder.as_os_str().is_empty());
            std::fs::File::open(folder.unwrap_or(Path::new(".")))?.sync_all()?;
        }
        Ok(())
    }
}

/// Whether two files have the same bytes, read a piece at a time. What is no file has none.
fn same_contents(a: &Path, b: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let (there, size) = (std::fs::metadata(b)?, std::fs::metadata(a)?.len());
    if !there.is_file() || there.len() != size {
        return Ok(false);
    }
    const PIECE: u64 = 1 << 20;
    let (mut a, mut b) = (std::fs::File::open(a)?, std::fs::File::open(b)?);
    let (mut of_a, mut of_b) = (Vec::new(), Vec::new());
    loop {
        of_a.clear();
        of_b.clear();
        (&mut a).take(PIECE).read_to_end(&mut of_a)?;
        (&mut b).take(PIECE).read_to_end(&mut of_b)?;
        if of_a != of_b {
            return Ok(false);
        }
        if of_a.is_empty() {
            return Ok(true);
        }
    }
}

impl std::fmt::Display for DamagedLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let commits = if self.commits == 1 { "commit" } else { "commits" };
        write!(
            f,
            "Part of the write-ahead log \"{}\" could not be read. Its last {} of {} bytes, from byte {} on, were left \
             out, and with them the changes of at least {} {commits}. Damage to the file or a power cut can be the \
             reason.",
            // the parameters of an address can have a token
            split_parameters(&self.path.to_string_lossy()).0,
            self.size - self.position,
            self.size,
            self.position,
            self.commits,
        )?;
        match &self.copy {
            None => {}
            Some(Ok(copy)) => write!(f, " A copy of the log is in \"{}\".", copy.display())?,
            Some(Err(error)) => write!(
                f,
                " The log could not be copied, so it stays as it is and the database can only be read. Free some space, \
                 or allow writing to its folder, then open it again. ({error})"
            )?,
        }
        write!(
            f,
            " See {}#part-of-the-log-was-left-out",
            super::unverified::MANUAL_PAGE
        )
    }
}

/// What C++ takes for a log that a crash cut off.
fn torn(message: &str) -> Error {
    Error::new(ErrorKind::Serialization, message)
}

/// The records of one log that were committed.
struct Scan {
    records: Vec<Record>,
    /// With where it ended, if the marker of a checkpoint was read in full.
    checkpoint: Option<(MetaBlockPointer, usize)>,
    /// How many of the records come before that marker.
    before_marker: usize,
    /// Where the marker started.
    marker_start: usize,
    /// Where the version entry ends.
    header_end: usize,
    /// Where what was committed ends.
    committed_end: usize,
    /// the version of its entries
    version: u64,
    expected_iteration: Option<u64>,
    /// `replay_entry_count`: the entries read, of every kind, where the log did not end torn
    entries: Option<u64>,
    /// see [`Reader::commits_left_out`]
    unread_commits: Option<u64>,
}

impl Scan {
    /// Records committed behind the marker of a checkpoint: versions up to 0.1.3 let those go on that waited for a
    /// checkpoint which failed.
    fn behind_marker(&self) -> bool {
        self.checkpoint.is_some() && self.records.len() > self.before_marker
    }
}

/// `abort`, `abort_on_wal_failure`, refuses a log that ends torn, as a crash leaves it.
fn scan(data: &[u8], file: &FileState, kind: LogKind, abort: bool) -> Result<Scan> {
    let mut reader = Reader {
        file,
        kind,
        version: 1,
        expected_iteration: None,
    };
    let mut records = Vec::new();
    let mut committed = 0;
    let mut position = 0;
    let mut checkpoint = None;
    let (mut header_end, mut committed_end) = (0, 0);
    let (mut before_marker, mut marker_start) = (0, 0);
    let mut entries = Some(0u64);
    let mut unread_commits = None;
    loop {
        match reader.next(data, position) {
            Ok((entry, next)) => {
                entries = entries.map(|count| count + 1);
                match entry {
                    Entry::Record(record) => records.push(record),
                    Entry::Version => (header_end, committed_end) = (next, next),
                    Entry::Checkpoint(_) if checkpoint.is_some() => {
                        return Err(corrupt("a log has more than one checkpoint marker"));
                    }
                    Entry::Checkpoint(pointer) => {
                        (before_marker, marker_start) = (records.len(), position);
                        checkpoint = Some((pointer, next));
                    }
                    Entry::Flush => {
                        committed = records.len();
                        committed_end = next;
                        if next == data.len() {
                            break;
                        }
                    }
                }
                position = next;
            }
            // what a crash leaves at the end of a log
            Err(error) if error.kind == ErrorKind::Serialization && !abort && !reader.commits_after(data, position) => {
                entries = None;
                unread_commits = reader.commits_left_out(data, position);
                break;
            }
            Err(error) => return Err(error),
        }
    }
    records.truncate(committed);
    Ok(Scan {
        records,
        checkpoint,
        before_marker,
        marker_start,
        header_end,
        committed_end,
        version: reader.version,
        expected_iteration: reader.expected_iteration,
        entries,
        unread_commits,
    })
}

/// The log of the database at `path` whose name ends in `suffix`, whole, if there is one and it isn't empty.
fn read_log(path: &Path, suffix: &str, buffer: &BufferManager) -> Result<Option<Vec<u8>>> {
    let database = path;
    let path = &with_suffix(database, suffix);
    let text = path.to_string_lossy();
    if pintaildb_common::file_system::is_remote(&text) {
        // the log of a remote database, if its file system has one (`FileExists`, then the whole of it)
        use crate::execution::file_system as files;
        use pintaildb_common::file_system::FileSystem;
        let stats = match files::file_system().stats(&text, &*files::opener()) {
            Ok(stats) => stats,
            Err(error) => return Err(unread_log(&database.to_string_lossy(), &text, error)),
        };
        return match stats {
            Some(stats) if stats.size > 0 => match buffer.block_manager().disk_cache() {
                Some(cache) if cache.enabled() => {
                    read_log_cached(&text, suffix.trim_start_matches('.'), cache).map(Some)
                }
                _ => files::with_database_files(|| files::read_file(&text, files::Compression::Uncompressed)).map(Some),
            },
            _ => Ok(None),
        };
    }
    match std::fs::read(path) {
        Ok(data) if data.is_empty() => Ok(None),
        Ok(data) => Ok(Some(data)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::new(ErrorKind::Io, format!("{}: {error}", path.display()))),
    }
}

/// The error of a remote `database` that is not opened, as its log at `log` could not be asked for.
fn unread_log(database: &str, log: &str, mut error: Error) -> Error {
    // a query that was stopped says so
    if error.kind != ErrorKind::Interrupt {
        let hint = match error.status {
            Some(403) => {
                "\n\nThere may be no log: S3 answers 403 instead of 404 where the key may not list the bucket \
                 (s3:ListBucket). It also does for a signed link, which is for one file alone: open the database with \
                 an s3:// address and a secret instead, or download it."
            }
            _ => "",
        };
        error.message = format!(
            "Cannot open database \"{}\": there may be a log \"{}\" with its newest changes, which could not be \
             read. {}{hint}",
            // the parameters can have a token
            split_parameters(database).0,
            split_parameters(log).0,
            error.message
        );
    }
    error
}

/// The remote log at `url`: from the disk cache of its database's blocks, where it is `name`, if that has the version
/// the file system has now, otherwise read from there and put in the cache.
fn read_log_cached(url: &str, name: &str, cache: &super::remote_block_cache::RemoteBlockFile) -> Result<Vec<u8>> {
    use crate::execution::file_system as files;
    use pintaildb_common::file_system::{FileSystem, OpenFlags};
    let handle = files::file_system().open(url, OpenFlags::READ, &*files::opener())?;
    let version = super::remote_block_cache::version_of(&*handle);
    if let Some(log) = version.as_ref().and_then(|version| cache.get_log(name, url, version)) {
        return Ok(log);
    }
    let mut log = vec![0; usize::try_from(handle.size()?).unwrap_or(usize::MAX)];
    let mut done = 0;
    while done < log.len() {
        match handle.read_at(&mut log[done..], done as u64)? {
            // never a part of it: replay would take that for what a crash left
            0 => {
                return Err(Error::new(
                    ErrorKind::Io,
                    format!(
                        "Could not read all of \"{url}\": it ends after {done} of {} bytes",
                        log.len()
                    ),
                ));
            }
            read => done += read,
        }
    }
    if let Some(version) = version {
        cache.put_log(name, url, &version, &log);
    }
    Ok(log)
}

/// The name in `path` and its parameters, from the question mark on: those of an HTTP address, and of one in S3 where
/// `s3_enable_deprecated_url_parameters` is on. Elsewhere a question mark is part of the name.
fn split_parameters(path: &str) -> (&str, &str) {
    use crate::execution::file_system::opener;
    let Some(at) = path
        .find('?')
        .filter(|_| pintaildb_common::file_system::is_remote(path))
    else {
        return (path, "");
    };
    let starts_with = |schemes: &[&str]| schemes.iter().any(|scheme| path.starts_with(scheme));
    let on = |setting| {
        let value = opener().setting(setting);
        value.is_some_and(|value| value.try_to_string().is_ok_and(|text| text == "true"))
    };
    let has_parameters = starts_with(&["http://", "https://"])
        || !starts_with(&["az://", "azure://", "abfss://", "hf://"])
            && on("s3_enable_deprecated_url_parameters")
            && !on("s3_url_compatibility_mode");
    if has_parameters { path.split_at(at) } else { (path, "") }
}

/// `Path::AddSuffixToPath`: the suffix goes before the parameters of an address (`?token=...`). Where a question mark
/// is part of the name, the log is at the end of it, where it was written.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let text = path.to_string_lossy();
    let (name, parameters) = split_parameters(&text);
    if !parameters.is_empty() {
        return format!("{name}{suffix}{parameters}").into();
    }
    let mut result = path.as_os_str().to_owned();
    result.push(suffix);
    result.into()
}

/// `ReplayLog` of a connection that can't change the log.
#[allow(clippy::too_many_arguments)]
fn replay_log(
    data: &[u8],
    path: &Path,
    buffer: &BufferManager,
    file: &FileState,
    kind: LogKind,
    abort: bool,
    read: &mut LogRead,
    damaged: &mut Vec<DamagedLog>,
) -> Result<Vec<Record>> {
    let scanned = scan(data, file, kind, abort)?;
    read.bytes += data.len() as u64;
    read.left_out += (data.len() - scanned.committed_end) as u64;
    if let Some(commits) = scanned.unread_commits {
        damaged.push(DamagedLog {
            path: with_suffix(
                path,
                match kind {
                    LogKind::Main => ".wal",
                    LogKind::Checkpoint => ".wal.checkpoint",
                },
            ),
            size: data.len() as u64,
            position: scanned.committed_end as u64,
            commits,
            copy: None,
        });
    }
    if let Some(entries) = scanned.entries {
        crate::execution::profiler::add_counter("storage.wal_replay_entry_count", entries);
    }
    let mut after = None;
    if let Some((marker, _)) = scanned.checkpoint {
        if kind == LogKind::Checkpoint {
            return Err(corrupt("a checkpoint WAL cannot contain a checkpoint marker"));
        }
        let clean = marker.block_pointer == buffer.block_manager().header().meta_block;
        let checkpoint_log = read_log(path, ".wal.checkpoint", buffer)?;
        match (checkpoint_log, clean) {
            // the file has what comes before the marker, and only that
            (None, true) => return behind_marker(scanned),
            (Some(_), true) if scanned.behind_marker() => {
                return Err(corrupt("WAL checkpoint marker must be at the end of the WAL"));
            }
            (None, false) => {}
            (Some(log), true) => {
                return replay_log(&log, path, buffer, file, LogKind::Checkpoint, abort, read, damaged);
            }
            (Some(log), false) => after = Some(log),
        }
    }
    if let Some(expected) = scanned.expected_iteration {
        return Err(version_error(expected - 1, expected));
    }
    let mut records = scanned.records;
    if let Some(log) = after {
        records.extend(replay_log(
            &log,
            path,
            buffer,
            file,
            LogKind::Checkpoint,
            abort,
            read,
            damaged,
        )?);
    }
    Ok(records)
}

/// The records behind the marker of a checkpoint that is in the file. They name rows by the ids from before it, which
/// may be others in the file, as a checkpoint leaves out deleted rows.
fn behind_marker(mut scanned: Scan) -> Result<Vec<Record>> {
    let records = scanned.records.split_off(scanned.before_marker);
    let by_row_id = |record: &Record| matches!(record, Record::Delete(_) | Record::Update { .. });
    if records.iter().any(by_row_id) {
        return Err(corrupt(
            "the WAL has an UPDATE or DELETE behind the marker of a checkpoint that finished, whose rows can't be told",
        ));
    }
    Ok(records)
}

/// `WriteAheadLog::Replay`: the committed records of the log of the file at `path`. With `abort`
/// (`abort_on_wal_failure`), a torn log is an error rather than what a crash left. `read` gets how much there was, and
/// `damaged` the logs of which a part was left out that no crash explains.
pub(super) fn read_records(
    path: &Path,
    buffer: &BufferManager,
    abort: bool,
    read: &mut Option<LogRead>,
    damaged: &mut Vec<DamagedLog>,
) -> Result<Vec<Record>> {
    let wal = with_suffix(path, ".wal");
    let Some(data) = read_log(path, ".wal", buffer)? else {
        return Ok(Vec::new());
    };
    let file = FileState::of(buffer);
    replay_log(
        &data,
        path,
        buffer,
        &file,
        LogKind::Main,
        abort,
        read.insert(LogRead::default()),
        damaged,
    )
    .map_err(|error| {
        if error.kind == ErrorKind::Serialization {
            let message = format!(
                "Failure while replaying WAL file \"{}\": {}",
                wal.display(),
                error.message
            );
            Error::new(ErrorKind::Serialization, message)
        } else {
            error
        }
    })
}

/// What became of the log of a file that was replayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayedLog {
    /// none, or one that doesn't belong to the file
    None,
    /// `IsCheckpointClean`: all of it is in the file already, as its marker says
    Checkpointed,
    /// it goes on at the end of what it committed, before a checkpoint marker, with entries of this version
    Ends(u64, u64),
}

/// [`ReplayedLog`] of the log of the file at `path`, which becomes one that can go on, as `ReplayInternal` leaves it: a
/// second log, or what was committed behind the marker of a checkpoint, is made part of it. A crash at any point leaves
/// logs that say the same.
pub(super) fn replayed_end(path: &Path, buffer: &BufferManager) -> Result<ReplayedLog> {
    let (wal, second) = (with_suffix(path, ".wal"), with_suffix(path, ".wal.checkpoint"));
    let failed = |path: &Path, error: std::io::Error| Error::new(ErrorKind::Io, format!("{}: {error}", path.display()));
    let Some(data) = read_log(path, ".wal", buffer)? else {
        return Ok(ReplayedLog::None);
    };
    let blocks = buffer.block_manager();
    let file = FileState::of(buffer);
    let Ok(scanned) = scan(&data, &file, LogKind::Main, false) else {
        return Ok(ReplayedLog::None);
    };
    let Some((marker, marker_end)) = scanned.checkpoint else {
        return Ok(ReplayedLog::Ends(scanned.committed_end as u64, scanned.version));
    };
    let clean = marker.block_pointer == blocks.header().meta_block;
    let second_log = match read_log(path, ".wal.checkpoint", buffer)? {
        Some(data) => Some((scan(&data, &file, LogKind::Checkpoint, false)?, data)),
        None => None,
    };
    if clean && let Some((second_scan, _)) = &second_log {
        std::fs::rename(&second, &wal).map_err(|error| failed(&second, error))?;
        return Ok(ReplayedLog::Ends(second_scan.committed_end as u64, second_scan.version));
    }
    if !scanned.behind_marker() && second_log.is_none() {
        return Ok(if clean {
            ReplayedLog::Checkpointed
        } else {
            let end = scanned.marker_start.min(scanned.committed_end);
            ReplayedLog::Ends(end as u64, scanned.version)
        });
    }
    // `MergeIntoRecoveryWAL`
    let mut merged = match scanned.expected_iteration {
        // the first log was of the file before the checkpoint, and what is left of it goes on after that
        Some(iteration) => super::log_writer::log_header(
            pintaildb_common::serializer::StorageVersion::V1_3_0,
            scanned.version,
            &blocks.main_header().db_identifier,
            iteration,
        ),
        None if clean => data[..scanned.header_end].to_vec(),
        None => data[..scanned.marker_start].to_vec(),
    };
    if scanned.behind_marker() {
        merged.extend_from_slice(&data[marker_end..scanned.committed_end]);
    }
    if let Some((second_scan, data)) = &second_log {
        if second_scan.version != scanned.version {
            return Err(corrupt("the logs of a checkpoint are of different versions"));
        }
        merged.extend_from_slice(&data[second_scan.header_end..second_scan.committed_end]);
    }
    let recovery = with_suffix(path, ".wal.recovery");
    let written = std::fs::File::create(&recovery).and_then(|mut file| {
        std::io::Write::write_all(&mut file, &merged)?;
        file.sync_all()
    });
    written.map_err(|error| failed(&recovery, error))?;
    std::fs::rename(&recovery, &wal).map_err(|error| failed(&recovery, error))?;
    super::remove_if_there(&second)?;
    Ok(ReplayedLog::Ends(merged.len() as u64, scanned.version))
}

/// A table while a log is replayed. Row ids are what records name rows by, and deleting rows in
/// the file leaves gaps: `row_ids[position]` is the id of the row at that position of the table.
#[derive(Default)]
struct LiveTable {
    row_ids: Vec<u64>,
    next_row_id: u64,
    /// rows that were left out as they can't be read, which a log may still delete or update
    skipped: Vec<super::damaged::SkippedRows>,
    /// The ids of those that it did, with the entry of `skipped` they are in.
    changed_skipped: HashSet<(usize, u64)>,
    deleted: HashSet<usize>,
    /// By position, then column.
    updates: HashMap<usize, HashMap<usize, UpdatedCell>>,
}

/// The last update of a cell. The value of a NULL is whatever the vector held, so `null` decides.
#[derive(Default)]
struct UpdatedCell {
    value: Option<Value>,
    null: Option<bool>,
}

impl LiveTable {
    /// Where the row of this id is that the log changes; `None` for one that was left out, whose change is counted.
    fn position(&mut self, row_id: i64) -> Result<Option<usize>> {
        let missing = || corrupt("a log names a row that does not exist");
        let row_id = u64::try_from(row_id).map_err(|_| missing())?;
        if let Ok(position) = self.row_ids.binary_search(&row_id) {
            return Ok(Some(position));
        }
        let skipped = self.skipped.iter().find(|skipped| skipped.ids.contains(&row_id));
        self.changed_skipped
            .insert((skipped.ok_or_else(missing)?.entry, row_id));
        Ok(None)
    }

    fn add_rows(&mut self, count: usize) {
        let next = self.next_row_id + count as u64;
        self.row_ids.extend(self.next_row_id..next);
        self.next_row_id = next;
    }
}

fn key(name: &EntryName) -> EntryName {
    (name.0.to_lowercase(), name.1.to_lowercase())
}

/// Puts entries in the catalog: those of a checkpoint, then those of a log.
pub(super) struct Replay<'a> {
    buffer: Arc<BufferManager>,
    catalog: &'a Catalog,
    before_v2: bool,
    /// The tables of the file, of which only those that a log changes get read.
    disk: HashMap<EntryName, Arc<DiskTable>>,
    tables: HashMap<EntryName, LiveTable>,
    sequence_usage: HashMap<EntryName, u64>,
    current: Option<EntryName>,
    /// The `storage_version` of each index whose ART the file has, by schema and name.
    index_versions: HashMap<EntryName, Option<u64>>,
    /// The ART of each, which only those need whose key can't be evaluated.
    stored_trees: HashMap<EntryName, g::IndexStorageInfo>,
}

impl<'a> Replay<'a> {
    pub(super) fn new(buffer: Arc<BufferManager>, catalog: &'a Catalog) -> Self {
        let before_v2 = checkpoint::is_before_v2(&buffer.block_manager().header());
        Self {
            buffer,
            catalog,
            before_v2,
            disk: HashMap::new(),
            tables: HashMap::new(),
            sequence_usage: HashMap::new(),
            current: None,
            index_versions: HashMap::new(),
            stored_trees: HashMap::new(),
        }
    }

    /// Binds the definition of a table as `CREATE TABLE` does, for its defaults, generated columns
    /// and constraints. Its rows stay in the file.
    fn load_table(&mut self, table: StoredTable) -> Result<()> {
        // `ART::ART` of an index with storage: the version it has, if it says
        let mut table = table;
        for index in std::mem::take(&mut table.indexes) {
            let version = index
                .options
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("storage_version"))
                .and_then(|(_, value)| value.as_i128())
                .map(|version| version as u64);
            let name = key(&(table.schema.clone(), index.name.clone()));
            self.index_versions.insert(name.clone(), version);
            self.stored_trees.insert(name, index);
        }
        let plan = Binder::new(self.catalog).bind_stored_table(&table.definition, &table.schema)?;
        let LogicalOperatorKind::CreateTable {
            schema,
            name,
            columns,
            generated,
            constraints,
            on_conflict,
            type_dependencies: _,
        } = plan.kind
        else {
            unreachable!("CREATE TABLE without a query binds to CreateTable");
        };
        let table_key = key(&(table.schema.clone(), table.name.clone()));
        let (comment, column_comments) = (table.comment.clone(), table.column_comments.clone());
        let (type_dependencies, unclear_types) = (table.type_dependencies.clone(), table.unclear_types.clone());
        let mut columns = columns;
        for column in &mut columns {
            column.comment = column_comments
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(&column.name))
                .map(|(_, c)| c.clone());
        }
        let disk = Arc::new(DiskTable::new(self.buffer.clone(), table)?);
        let entry = schema
            .create_table(&name, columns, generated, constraints, on_conflict)?
            .expect("OnCreateConflict::Error fails or creates");
        *entry.comment.lock() = comment;
        self.catalog
            .attach_used_types(&entry, &type_dependencies, &unclear_types);
        entry.set_source(disk.clone());
        // the deleted rows of the file are known only by scanning it
        let ids = entry.row_ids(0);
        let stored: usize = ids.stored_groups().iter().map(|&(_, rows)| rows).sum();
        entry
            .unloaded_deletes
            .store(stored > ids.len(), std::sync::atomic::Ordering::Relaxed);
        entry.reset_log();
        self.disk.insert(table_key, disk);
        Ok(())
    }

    /// A table that a log changes, whose rows that takes in memory.
    fn live_table(&mut self, name: &EntryName) -> Result<&mut LiveTable> {
        let table_key = key(name);
        if !self.tables.contains_key(&table_key) {
            let disk = self
                .disk
                .get(&table_key)
                .ok_or_else(|| corrupt("a log names a table that does not exist"))?;
            // the rows stay in the file until what the log does needs them: an INSERT or an UPDATE reads them, a
            // DELETE doesn't
            let ids = crate::catalog::TableSource::row_ids(&**disk);
            let live = LiveTable {
                row_ids: (0..ids.len()).map(|position| ids.id(position)).collect(),
                next_row_id: disk.next_row_id(),
                skipped: disk.skipped_rows().to_vec(),
                ..LiveTable::default()
            };
            self.tables.insert(table_key.clone(), live);
        }
        Ok(self.tables.get_mut(&table_key).expect("just ensured"))
    }

    fn create_sequence(&mut self, schema: &str, name: &str, stored: StoredSequence) -> Result<()> {
        let data = SequenceData {
            usage_count: stored.usage_count,
            counter: stored.counter,
            last_value: stored.last_value,
            increment: stored.increment,
            min_value: stored.min_value,
            max_value: stored.max_value,
            cycle: stored.cycle,
            start_value: stored.counter,
        };
        let entry = self.catalog.schema_for(Some(schema))?;
        entry.create_sequence(name, data, OnCreateConflict::Error)?;
        self.sequence_usage
            .insert(key(&(schema.to_string(), name.to_string())), stored.usage_count);
        if self.before_v2 && stored.usage_count > 0 {
            let sequence = entry.get_sequence(name).expect("just created");
            sequence.derive_last_value();
        }
        Ok(())
    }

    /// Puts an entry in the catalog.
    pub(super) fn add_entry(&mut self, entry: StoredEntry) -> Result<()> {
        crate::function::binder::as_bound_before(|| self.add_stored_entry(entry))
    }

    fn add_stored_entry(&mut self, entry: StoredEntry) -> Result<()> {
        match entry {
            // `CheckpointReader::ReadSchema` ignores a conflict: older files hold the internal schemas of the system
            // catalog too, which exist already
            StoredEntry::Schema(path) if path.len() == 1 && crate::catalog::defaults::is_default_schema(&path[0]) => {}
            StoredEntry::Schema(path) => self.catalog.create_schema_path(&path, OnCreateConflict::Ignore)?,
            StoredEntry::Table(table) => self.load_table(*table)?,
            StoredEntry::View {
                schema,
                name,
                query,
                aliases,
                comment,
                column_comments,
                secure,
            } => {
                let schema = self.catalog.schema_for(Some(&schema))?;
                schema.create_view(&name, *query, aliases, OnCreateConflict::Error, Vec::new(), secure)?;
                if comment.is_some() || !column_comments.is_empty() {
                    schema.set_view_comments(&name, comment, column_comments);
                }
            }
            StoredEntry::Macro {
                schema,
                name,
                table_macro,
                macros,
                comment,
            } => {
                let schema = self.catalog.schema_for(Some(&schema))?;
                schema.create_macro(&name, table_macro, macros, OnCreateConflict::Error, Vec::new())?;
                if comment.is_some() {
                    schema.set_macro_comment(&name, table_macro, comment);
                }
            }
            StoredEntry::Sequence {
                schema,
                name,
                data,
                comment,
            } => {
                self.create_sequence(&schema, &name, data)?;
                if comment.is_some() {
                    self.catalog
                        .schema_for(Some(&schema))?
                        .set_sequence_comment(&name, comment);
                }
            }
            StoredEntry::Type {
                schema,
                name,
                ty,
                comment,
                uses,
            } => {
                // `ReplayCreateType` takes IGNORE_ON_CONFLICT: a type can be logged twice
                let schema = self.catalog.schema_for(Some(&schema))?;
                schema.create_type(&name, ty, uses, OnCreateConflict::Ignore)?;
                if comment.is_some() {
                    schema.set_type_comment(&name, comment);
                }
            }
            StoredEntry::Trigger { schema, trigger } => {
                let schema = self.catalog.schema_for(Some(&schema))?;
                schema.create_trigger(*trigger, OnCreateConflict::Error)?;
            }
            StoredEntry::Index(mut info, comment, tree) => {
                let index_type = match &mut info.kind {
                    pintaildb_parser::ast::CreateKind::Index { index_type, .. } => {
                        std::mem::replace(index_type, "ART".to_string())
                    }
                    _ => unreachable!("an index has the info of an index"),
                };
                // the file has these rows under the index already, so they aren't checked again
                if let Some((table, mut index)) = Binder::new(self.catalog).bind_stored_index(&info)? {
                    let name = key(&(table.schema.clone(), index.name.clone()));
                    index.storage_version = self.index_versions.get(&name).copied();
                    index.index_type = index_type;
                    index.comment = comment;
                    if let Some(unbound) = &index.unbound {
                        let version = self.buffer.block_manager().storage_version()?;
                        let stored = self.stored_trees.get(&name).cloned();
                        *unbound.tree.lock() = tree
                            .map(|tree| Arc::new(*tree))
                            .or_else(|| stored.map(|info| Arc::new(SavedTree::new(info, None, version))));
                    }
                    table.indexes.write().push(Arc::new(index));
                }
            }
        }
        Ok(())
    }

    fn drop_entry(&mut self, kind: DropKind, (schema, name): &EntryName) -> Result<()> {
        let entry = self.catalog.schema_for(Some(schema))?;
        let dropped = match kind {
            DropKind::Table => {
                let table_key = key(&(schema.clone(), name.clone()));
                self.tables.remove(&table_key);
                self.disk.remove(&table_key);
                // its triggers go with it
                entry.drop_triggers_on(name);
                entry.drop_entry(name, "Table")?
            }
            DropKind::View => entry.drop_entry(name, "View")?,
            DropKind::Sequence => entry.drop_sequence(name),
            DropKind::Macro => entry.drop_macro(name, false),
            DropKind::TableMacro => entry.drop_macro(name, true),
            DropKind::Type => entry.drop_type(name),
            DropKind::Index => entry.drop_index(name),
            DropKind::Trigger(table) => entry.drop_trigger(&table, name),
        };
        if !dropped {
            return Err(corrupt(format!("a log drops {name}, which does not exist")));
        }
        Ok(())
    }

    fn sequence_value(
        &mut self,
        name: &EntryName,
        usage_count: u64,
        counter: i64,
        last_value: Option<i64>,
    ) -> Result<()> {
        let sequence = self
            .catalog
            .schema_for(Some(&name.0))?
            .get_sequence(&name.1)
            .ok_or_else(|| corrupt("a log names a sequence that does not exist"))?;
        // `SequenceCatalogEntry::ReplayValue`: transactions can log them out of order
        let usage = self.sequence_usage.entry(key(name)).or_default();
        if usage_count > *usage {
            *usage = usage_count;
            sequence.replay_value(usage_count, counter, last_value);
        }
        if self.before_v2 {
            sequence.derive_last_value();
        }
        Ok(())
    }

    fn current_table(&mut self) -> Result<&mut LiveTable> {
        let name = self
            .current
            .clone()
            .ok_or_else(|| corrupt("a log changes rows without a table"))?;
        self.forget_trees(&name)?;
        self.live_table(&name)
    }

    /// The rows of the table change, so that the tree of an index whose key can't be evaluated is out of date.
    fn forget_trees(&self, (schema, name): &EntryName) -> Result<()> {
        let table = self.catalog.get_table(Some(schema), name)?;
        for unbound in table.indexes.read().iter().filter_map(|index| index.unbound.as_ref()) {
            *unbound.tree.lock() = None;
        }
        Ok(())
    }

    fn append(&mut self, chunk: &DataChunk) -> Result<()> {
        let live = self.current_table()?;
        live.add_rows(chunk.len());
        let (schema, name) = self.current.as_ref().expect("the table above");
        let table = self.catalog.get_table(Some(schema), name)?;
        if chunk.types() != table.types() {
            return Err(corrupt("a log inserts rows of other types"));
        }
        table.append_storage()?.append(chunk);
        Ok(())
    }

    /// `ReplayRowGroupData`: row groups an append wrote to blocks ahead of a checkpoint stay there
    /// (`RowGroupCollection::MergeStorage`, `MarkBlockAsUsed`), after the rows of the table, where those are in its
    /// file or there are none in memory; others are read into memory, as rows.
    fn row_groups(&mut self, row_groups: Vec<table_data::PersistentRowGroup>) -> Result<()> {
        use super::appended::{AppendedPart, AppendedTable};
        self.current_table()?;
        let (schema, name) = self.current.clone().expect("the table above");
        let table = self.catalog.get_table(Some(&schema), &name)?;
        let version = self.buffer.block_manager().storage_version()?;
        let keep = table.rows_in_memory() == 0 && table.appends_after_source();
        let mut kept = Vec::new();
        let mut rest = Vec::new();
        for row_group in row_groups {
            let rows = row_group.count as usize;
            // also where the rows are read into memory: a checkpoint of them must not write over these blocks, as the log
            // is replayed again if it stops
            let blocks = self.buffer.block_manager();
            for column in &row_group.columns {
                table_data::named_blocks(column, &mut |block| blocks.mark_used(block))?;
            }
            let group = if keep && rest.is_empty() && row_group.types == table.types() {
                let row_start = self.current_table()?.next_row_id;
                super::writer::WrittenGroup::from_persistent(
                    row_start,
                    rows,
                    &row_group.columns,
                    row_group.types.clone(),
                    version,
                    self.buffer.clone(),
                )?
            } else {
                None
            };
            match group {
                Some(group) => {
                    self.current_table()?.add_rows(rows);
                    kept.push(Arc::new(group));
                }
                None => rest.push(row_group),
            }
        }
        if !kept.is_empty() {
            let mut parts = match table.source() {
                Some(source) => AppendedTable::parts_of(&source),
                None => Vec::new(),
            };
            parts.extend(kept.into_iter().map(AppendedPart::Written));
            let live = self.current_table()?;
            let ids = crate::catalog::RowIds::of_list(&live.row_ids, live.next_row_id);
            table.set_appended(Arc::new(AppendedTable::new(
                parts,
                ids,
                table.types(),
                table.row_group_size(),
            )));
        }
        for row_group in &rest {
            let chunk = table_data::scan_row_group(&self.buffer, row_group)?;
            self.append(&chunk)?;
        }
        Ok(())
    }

    /// Applies a record, in the order of the log.
    fn apply(&mut self, record: Record) -> Result<()> {
        match record {
            Record::Create(entry) => {
                if let StoredEntry::Table(table) = &*entry {
                    // rows of a table of a log come from that log
                    debug_assert!(table.row_groups.is_empty());
                }
                self.add_entry(*entry)
            }
            Record::CreateSchema(path) => self.catalog.create_schema_path(&path, OnCreateConflict::Ignore),
            Record::DropSchema(path) => self
                .catalog
                .drop_schema(&crate::catalog::schema_key(&path), false, true),
            Record::Drop(kind, name) => self.drop_entry(kind, &name),
            Record::SequenceValue {
                name,
                usage_count,
                counter,
                last_value,
            } => self.sequence_value(&name, usage_count, counter, last_value),
            Record::UseTable(name) => {
                if !self.disk.contains_key(&key(&name)) {
                    return Err(corrupt("a log uses a table that does not exist"));
                }
                self.current = Some(name);
                Ok(())
            }
            Record::Insert(chunk) => self.append(&chunk),
            Record::RowGroups(row_groups) => self.row_groups(row_groups),
            Record::Delete(chunk) => {
                let table = self.current_table()?;
                for row in 0..chunk.len() {
                    if let Some(position) = table.position(chunk.column(0).data::<i64>()[row])? {
                        table.deleted.insert(position);
                    }
                }
                Ok(())
            }
            Record::Alter(info) => self.alter(&info),
            Record::Update {
                column,
                validity,
                chunk,
            } => {
                let table = self.current_table()?;
                for row in 0..chunk.len() {
                    let Some(position) = table.position(chunk.column(1).data::<i64>()[row])? else {
                        continue;
                    };
                    let value = chunk.get_value(0, row);
                    let cell = table.updates.entry(position).or_default().entry(column).or_default();
                    if validity {
                        cell.null = Some(value.is_null());
                    } else {
                        cell.value = Some(value);
                    }
                }
                Ok(())
            }
        }
    }

    /// Rewrites the tables that a log deleted or updated rows of.
    fn finish(self) -> Result<()> {
        for ((schema, name), live) in self.tables {
            let table = self.catalog.get_table(Some(&schema), &name)?;
            settle(&table, &live)?;
            if let Some(skipped) = &mut *self.catalog.skipped_rows.lock() {
                for &(entry, _) in &live.changed_skipped {
                    skipped[entry].log_changes += 1;
                }
            }
        }
        Ok(())
    }

    /// `ReplayAlter`: the ALTER as the statement did it, on the rows as the log has them so far, whose columns it
    /// may move. A table renamed is the same table under its new name.
    fn alter(&mut self, info: &pintaildb_parser::ast::AlterInfo) -> Result<()> {
        let name = &info.name;
        let schema = match name.qualification.last() {
            Some(schema) => schema.clone(),
            None => self.catalog.schema_for(None)?.name.clone(),
        };
        let entry_name = (schema.clone(), name.name.clone());
        let table_key = key(&entry_name);
        if self.disk.contains_key(&table_key) {
            self.forget_trees(&entry_name)?;
        }
        if self.disk.contains_key(&table_key) || self.tables.contains_key(&table_key) {
            self.live_table(&entry_name)?;
            let table = self.catalog.get_table(Some(&schema), &name.name)?;
            let live = self.tables.get_mut(&table_key).expect("just made live");
            settle(&table, live)?;
            let kept: Vec<u64> = (0..live.row_ids.len())
                .filter(|position| !live.deleted.contains(position))
                .map(|position| live.row_ids[position])
                .collect();
            live.row_ids = kept;
            live.deleted.clear();
            live.updates.clear();
        }
        // the database is this one, whatever it was called
        let mut info = info.clone();
        info.name.qualification = vec![schema.clone()];
        let bound = crate::function::binder::as_bound_before(|| Binder::new(self.catalog).bind_alter(&info))?;
        crate::execution::alter::execute_alter(bound)?;
        // the rows keep the ids the log has them under, which C++ doesn't change (`RowGroup::AlterType`)
        if !self.tables.contains_key(&table_key) {
            return Ok(());
        }
        let new_name = match &info.kind {
            pintaildb_parser::ast::AlterKind::RenameTable(new_name) => new_name.clone(),
            _ => name.name.clone(),
        };
        let table = self.catalog.get_table(Some(&schema), &new_name)?;
        if new_name != name.name {
            let new_key = key(&(schema.clone(), new_name));
            if let Some(live) = self.tables.remove(&table_key) {
                self.tables.insert(new_key.clone(), live);
            }
            if let Some(disk) = self.disk.remove(&table_key) {
                self.disk.insert(new_key, disk);
            }
            if self.current.as_ref().is_some_and(|current| key(current) == table_key) {
                self.current = Some((schema, table.name.clone()));
            }
        }
        Ok(())
    }

    /// Applies what a log committed.
    pub(super) fn replay(mut self, records: Vec<Record>) -> Result<()> {
        if records.iter().any(|record| matches!(record, Record::RowGroups(_))) {
            self.buffer.block_manager().include_blocks_past_checkpoint()?;
        }
        for record in records {
            self.apply(record)?;
        }
        self.finish()
    }
}

/// What a log deleted and updated of a table, put into its rows, which it numbers as the log does.
fn settle(table: &TableCatalogEntry, live: &LiveTable) -> Result<()> {
    let ids: Vec<u64> = (0..live.row_ids.len())
        .filter(|position| !live.deleted.contains(position))
        .map(|position| live.row_ids[position])
        .collect();
    // the row groups of the file and those in blocks of their own stay row groups of their own
    let stored = table.stored_groups();
    let left = RowIds::of_list(&ids, live.next_row_id).with_stored_groups(stored.clone());
    if live.deleted.is_empty() && live.updates.is_empty() {
        table.set_row_ids(left);
        table.reset_log();
        return Ok(());
    }
    // the ids of all the rows, deleted ones too, as long as the table has them
    table.set_row_ids(RowIds::of_list(&live.row_ids, live.next_row_id).with_stored_groups(stored));
    // deletes of rows still in the file only say which are left, as a DELETE does
    if let (true, Some(source)) = (live.updates.is_empty(), table.source())
        && crate::execution::physical::delete_leaves_in_file(table)
        && source.row_count() == live.row_ids.len()
    {
        let mut removed: Vec<usize> = live.deleted.iter().copied().collect();
        removed.sort_unstable();
        let mut layered = super::layered::LayeredTable::of(&source, table.types());
        layered.delete(&removed);
        table.keep_in_file(Arc::new(layered));
        table.reset_log();
        return Ok(());
    }
    let mut storage = table.write_storage()?;
    let types = storage.types().to_vec();
    let mut result = ColumnDataCollection::new(types.clone());
    let mut chunk = DataChunk::new(&types);
    for position in (0..storage.len()).filter(|position| !live.deleted.contains(position)) {
        let mut row = storage.row(position);
        for (&column, cell) in live.updates.get(&position).into_iter().flatten() {
            let target = row
                .get_mut(column)
                .ok_or_else(|| corrupt("a log updates a column that does not exist"))?;
            if cell.null == Some(true) {
                *target = Value::null(types[column].clone());
            } else if let Some(value) = &cell.value {
                *target = value.clone();
            }
        }
        chunk.append_row(&row)?;
        if chunk.len() == STANDARD_VECTOR_SIZE {
            result.append(&chunk);
            chunk.reset();
        }
    }
    if !chunk.is_empty() {
        result.append(&chunk);
    }
    *storage = result;
    drop(storage);
    table.set_row_ids(left);
    table.reset_log();
    Ok(())
}
