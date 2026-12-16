//! The manifest list of a snapshot and its manifests (`IcebergManifestList`, `IcebergManifest`), read with
//! [`pintaildb_avro::AvroReader`]. These are metadata, a row per file: their values are read one at a time.

use pintaildb_avro::AvroReader;
use pintaildb_common::Result;
use pintaildb_common::value::{Value, ValueData};

use crate::metadata::{TableMetadata, full_path, invalid_config};
use crate::options::IcebergOptions;

/// `IcebergManifestContentType`
pub const CONTENT_DATA: i32 = 0;
/// `IcebergManifestEntryContentType`
pub const DATA_FILE: i32 = 0;
pub const POSITION_DELETES: i32 = 1;
pub const EQUALITY_DELETES: i32 = 2;
/// `IcebergManifestEntryStatusType`
pub const STATUS_EXISTING: i32 = 0;
pub const STATUS_ADDED: i32 = 1;
pub const STATUS_DELETED: i32 = 2;

/// An entry of a manifest list (`IcebergManifestListEntry`).
#[derive(Debug, Clone)]
pub struct ManifestFile {
    pub path: String,
    pub length: i64,
    pub spec_id: i32,
    /// 0 data, 1 deletes
    pub content: i32,
    pub sequence_number: i64,
    pub min_sequence_number: i64,
    pub added_snapshot_id: i64,
    pub added_files: Option<i64>,
    pub existing_files: Option<i64>,
    pub deleted_files: Option<i64>,
    pub added_rows: Option<i64>,
    pub existing_rows: Option<i64>,
    pub deleted_rows: Option<i64>,
    /// `partitions`: a list of `field_summary` structs, or NULL
    pub partitions: Value,
    pub first_row_id: Option<i64>,
}

/// `IcebergDataFile`: the `data_file` of a manifest entry.
#[derive(Debug, Clone)]
pub struct DataFile {
    pub content: i32,
    pub file_path: String,
    pub file_format: String,
    /// the `partition` struct, as the manifest has it
    pub partition: Value,
    pub record_count: i64,
    pub file_size_in_bytes: i64,
    pub column_sizes: Value,
    pub value_counts: Value,
    pub null_value_counts: Value,
    pub nan_value_counts: Value,
    pub lower_bounds: Value,
    pub upper_bounds: Value,
    pub key_metadata: Value,
    pub split_offsets: Value,
    pub equality_ids: Vec<i32>,
    pub sort_order_id: Option<i64>,
    pub first_row_id: Option<i64>,
    pub referenced_data_file: Option<String>,
    pub content_offset: Option<i64>,
    pub content_size_in_bytes: Option<i64>,
}

/// `IcebergManifestEntry`
#[derive(Debug, Clone)]
pub struct ManifestEntry {
    pub status: i32,
    pub snapshot_id: Option<i64>,
    pub sequence_number: Option<i64>,
    pub file_sequence_number: Option<i64>,
    pub data_file: DataFile,
}

impl ManifestEntry {
    /// `GetSequenceNumber`: a NULL is inherited from the manifest, by an ADDED entry only.
    pub fn data_sequence_number(&self, manifest: &ManifestFile) -> Result<i64> {
        inherit(self.sequence_number, self.status, manifest, "sequence_number")
    }

    /// `GetFileSequenceNumber`
    pub fn file_sequence_number(&self, manifest: &ManifestFile) -> Result<i64> {
        inherit(self.file_sequence_number, self.status, manifest, "file_sequence_number")
    }
}

fn inherit(value: Option<i64>, status: i32, manifest: &ManifestFile, name: &str) -> Result<i64> {
    match value {
        Some(value) => Ok(value),
        None if status == STATUS_ADDED || manifest.sequence_number == 0 => Ok(manifest.sequence_number),
        None => Err(invalid_config(format!(
            "'manifest_entry.{name}' is only allowed to be NULL for ADDED entries"
        ))),
    }
}

/// A manifest with its entries.
#[derive(Debug, Clone)]
pub struct Manifest {
    pub file: ManifestFile,
    pub entries: Vec<ManifestEntry>,
}

// ---------------------------------------------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------------------------------------------

/// The field `name` of a struct value.
pub fn field<'a>(value: &'a Value, name: &str) -> Option<&'a Value> {
    let ValueData::Struct(fields) = value.data() else {
        return None;
    };
    value
        .logical_type()
        .struct_children()
        .iter()
        .position(|(n, _)| n == name)
        .and_then(|at| fields.get(at))
}

pub fn int_of(value: Option<&Value>) -> Option<i64> {
    match value?.data() {
        ValueData::Int8(v) => Some(i64::from(*v)),
        ValueData::Int16(v) => Some(i64::from(*v)),
        ValueData::Int32(v) => Some(i64::from(*v)),
        ValueData::Int64(v) => Some(*v),
        ValueData::UInt32(v) => Some(i64::from(*v)),
        ValueData::UInt64(v) => i64::try_from(*v).ok(),
        _ => None,
    }
}

pub fn text_of(value: Option<&Value>) -> Option<String> {
    match value?.data() {
        ValueData::Bytes(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
        ValueData::Null => None,
        _ => value?.try_to_string().ok(),
    }
}

fn or_null(value: Option<&Value>) -> Value {
    value.cloned().unwrap_or_else(Value::sql_null)
}

/// The rows of an Avro file, each as a struct value of its columns, and the key-value metadata of the file.
/// The key-value metadata of an Avro file.
type AvroMetadata = Vec<(String, Vec<u8>)>;

fn read_rows(path: &str) -> Result<(Vec<Value>, AvroMetadata)> {
    let mut reader = AvroReader::open(path)?;
    let metadata = reader.file().metadata.clone();
    let names: Vec<String> = reader.columns().iter().map(|c| c.name.clone()).collect();
    let mut rows = Vec::new();
    while let Some(chunk) = reader.next_chunk()? {
        for row in 0..chunk.len() {
            let fields = names
                .iter()
                .enumerate()
                .map(|(column, name)| (name.clone(), chunk.get_value(column, row)))
                .collect();
            rows.push(Value::struct_value(fields));
        }
    }
    Ok((rows, metadata))
}

fn metadata_text(metadata: &[(String, Vec<u8>)], key: &str) -> Option<String> {
    metadata
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| String::from_utf8_lossy(v).into_owned())
}

/// The path a manifest or file is read at: moved under the table with `allow_moved_paths`.
pub fn resolve_path(table_path: &str, path: &str, options: &IcebergOptions) -> Result<String> {
    if options.allow_moved_paths {
        full_path(table_path, path)
    } else {
        Ok(path.to_string())
    }
}

/// `IcebergManifestList::Load`: the manifests of `snapshot`, in their order.
pub fn read_manifest_list(
    table_path: &str,
    metadata: &TableMetadata,
    snapshot: &crate::metadata::Snapshot,
    options: &IcebergOptions,
) -> Result<Vec<ManifestFile>> {
    let Some(list) = &snapshot.manifest_list else {
        // v1 without a manifest list: the manifests are listed in the snapshot, each telling its spec
        let mut files = Vec::new();
        for path in &snapshot.manifests {
            let (_, file_metadata) = read_rows(&resolve_path(table_path, path, options)?)?;
            files.push(ManifestFile {
                path: path.clone(),
                length: 0,
                spec_id: metadata_text(&file_metadata, "partition-spec-id")
                    .and_then(|id| id.parse().ok())
                    .unwrap_or(0),
                content: CONTENT_DATA,
                sequence_number: 0,
                min_sequence_number: 0,
                added_snapshot_id: snapshot.snapshot_id,
                added_files: None,
                existing_files: None,
                deleted_files: None,
                added_rows: None,
                existing_rows: None,
                deleted_rows: None,
                partitions: Value::sql_null(),
                first_row_id: None,
            });
        }
        return Ok(files);
    };
    let (rows, _) = read_rows(&resolve_path(table_path, list, options)?)?;
    let v1 = metadata.format_version == 1;
    let mut files = Vec::with_capacity(rows.len());
    for row in rows {
        let count = |v2: &str, v1_name: &str| int_of(field(&row, v2)).or_else(|| int_of(field(&row, v1_name)));
        files.push(ManifestFile {
            path: text_of(field(&row, "manifest_path"))
                .ok_or_else(|| invalid_config("manifest_file.manifest_path is missing"))?,
            length: int_of(field(&row, "manifest_length")).unwrap_or(0),
            spec_id: int_of(field(&row, "partition_spec_id")).unwrap_or(0) as i32,
            content: int_of(field(&row, "content")).unwrap_or(0) as i32,
            sequence_number: if v1 {
                0
            } else {
                int_of(field(&row, "sequence_number")).unwrap_or(0)
            },
            min_sequence_number: if v1 {
                0
            } else {
                int_of(field(&row, "min_sequence_number")).unwrap_or(0)
            },
            added_snapshot_id: int_of(field(&row, "added_snapshot_id")).unwrap_or(0),
            added_files: count("added_files_count", "added_data_files_count"),
            existing_files: count("existing_files_count", "existing_data_files_count"),
            deleted_files: count("deleted_files_count", "deleted_data_files_count"),
            added_rows: int_of(field(&row, "added_rows_count")),
            existing_rows: int_of(field(&row, "existing_rows_count")),
            deleted_rows: int_of(field(&row, "deleted_rows_count")),
            partitions: or_null(field(&row, "partitions")),
            first_row_id: int_of(field(&row, "first_row_id")),
        });
    }
    Ok(files)
}

/// `IcebergManifest::Load`: the entries of the manifest `file`.
pub fn read_manifest(table_path: &str, file: &ManifestFile, options: &IcebergOptions) -> Result<Vec<ManifestEntry>> {
    let (rows, _) = read_rows(&resolve_path(table_path, &file.path, options)?)?;
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        let data = field(&row, "data_file").cloned().unwrap_or_else(Value::sql_null);
        let equality_ids = match field(&data, "equality_ids").map(Value::data) {
            Some(ValueData::List(ids)) => ids
                .iter()
                .filter_map(|id| int_of(Some(id)))
                .map(|id| id as i32)
                .collect(),
            _ => Vec::new(),
        };
        let data_file = DataFile {
            content: int_of(field(&data, "content")).unwrap_or(DATA_FILE as i64) as i32,
            file_path: text_of(field(&data, "file_path")).unwrap_or_default(),
            file_format: text_of(field(&data, "file_format")).unwrap_or_default(),
            partition: or_null(field(&data, "partition")),
            record_count: int_of(field(&data, "record_count")).unwrap_or(0),
            file_size_in_bytes: int_of(field(&data, "file_size_in_bytes")).unwrap_or(0),
            column_sizes: or_null(field(&data, "column_sizes")),
            value_counts: or_null(field(&data, "value_counts")),
            null_value_counts: or_null(field(&data, "null_value_counts")),
            nan_value_counts: or_null(field(&data, "nan_value_counts")),
            lower_bounds: or_null(field(&data, "lower_bounds")),
            upper_bounds: or_null(field(&data, "upper_bounds")),
            key_metadata: or_null(field(&data, "key_metadata")),
            split_offsets: or_null(field(&data, "split_offsets")),
            equality_ids,
            sort_order_id: int_of(field(&data, "sort_order_id")),
            first_row_id: int_of(field(&data, "first_row_id")),
            referenced_data_file: text_of(field(&data, "referenced_data_file")),
            content_offset: int_of(field(&data, "content_offset")),
            content_size_in_bytes: int_of(field(&data, "content_size_in_bytes")),
        };
        entries.push(ManifestEntry {
            status: int_of(field(&row, "status")).unwrap_or(STATUS_ADDED as i64) as i32,
            snapshot_id: int_of(field(&row, "snapshot_id")),
            sequence_number: int_of(field(&row, "sequence_number")),
            file_sequence_number: int_of(field(&row, "file_sequence_number")),
            data_file,
        });
    }
    Ok(entries)
}

/// Every manifest of `snapshot`, with its entries.
pub fn read_all(
    table_path: &str,
    metadata: &TableMetadata,
    snapshot: &crate::metadata::Snapshot,
    options: &IcebergOptions,
) -> Result<Vec<Manifest>> {
    read_manifest_list(table_path, metadata, snapshot, options)?
        .into_iter()
        .map(|file| {
            let entries = read_manifest(table_path, &file, options)?;
            Ok(Manifest { file, entries })
        })
        .collect()
}

/// `IcebergManifestContentTypeToString`
pub fn manifest_content_name(content: i32) -> &'static str {
    if content == CONTENT_DATA { "DATA" } else { "DELETE" }
}

/// `IcebergManifestEntryStatusTypeToString`
pub fn status_name(status: i32) -> &'static str {
    match status {
        STATUS_EXISTING => "EXISTING",
        STATUS_ADDED => "ADDED",
        _ => "DELETED",
    }
}

/// `IcebergManifestEntryContentTypeToString`
pub fn content_name(content: i32) -> &'static str {
    match content {
        DATA_FILE => "DATA",
        POSITION_DELETES => "POSITION_DELETES",
        _ => "EQUALITY_DELETES",
    }
}
