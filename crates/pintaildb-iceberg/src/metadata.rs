//! The table metadata: finding the `metadata.json` of a table (`IcebergTableMetadata::GetMetaDataPath`) and
//! reading it (`IcebergTableMetadata::FromTableMetadata`, `IcebergTableSchema::ParseSchema`,
//! `IcebergSnapshot::ParseSnapshot`, `IcebergPartitionSpec::ParseFromJson`).

use pintaildb_common::json::{self, Json};
use pintaildb_common::types::LogicalType;
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::execution::file_system;

use crate::options::{IcebergOptions, SnapshotLookup};

/// `MAX_ICEBERG_FORMAT_VERSION`
pub const MAX_FORMAT_VERSION: i64 = 3;
/// `DEFAULT_VERSION_HINT_FILE`
const VERSION_HINT_FILE: &str = "version-hint.text";
/// `VERSION_GUESSING_CONFIG_VARIABLE`
pub const VERSION_GUESSING_SETTING: &str = "unsafe_enable_version_guessing";

pub(crate) fn invalid_config(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidConfiguration, message.into())
}

pub(crate) fn invalid_input(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidInput, message.into())
}

pub(crate) fn not_implemented(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::NotImplemented, message.into())
}

// ---------------------------------------------------------------------------------------------------------------
// JSON access
// ---------------------------------------------------------------------------------------------------------------

pub(crate) fn member<'a>(object: &'a Json, key: &str) -> Option<&'a Json> {
    match object {
        Json::Object(members) => members.iter().find(|(k, _)| k == key).map(|(_, v)| v),
        _ => None,
    }
}

pub(crate) fn as_i64(value: &Json) -> Option<i64> {
    match value {
        Json::Int(v) => Some(*v),
        // ids above i64::MAX wrap, as the extension reads them as uint64 into an int64
        Json::UInt(v) => Some(i64::from_ne_bytes(v.to_ne_bytes())),
        Json::Real(v) if v.fract() == 0.0 => Some(*v as i64),
        Json::Raw(text) => text.parse().ok(),
        _ => None,
    }
}

pub(crate) fn as_str(value: &Json) -> Option<&str> {
    match value {
        Json::Str(text) => Some(text),
        _ => None,
    }
}

fn int_member(object: &Json, key: &str) -> Option<i64> {
    member(object, key).and_then(as_i64)
}

fn str_member(object: &Json, key: &str) -> Option<String> {
    member(object, key).and_then(as_str).map(str::to_string)
}

fn array_member<'a>(object: &'a Json, key: &str) -> &'a [Json] {
    match member(object, key) {
        Some(Json::Array(items)) => items,
        _ => &[],
    }
}

/// A JSON value as the text of a property (a string as it is, anything else as JSON).
fn json_text(value: &Json) -> String {
    match value {
        Json::Str(text) => text.clone(),
        other => other.text(),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Schemas
// ---------------------------------------------------------------------------------------------------------------

/// An Iceberg type (`rest_api_objects::Type`).
#[derive(Debug, Clone)]
pub enum IcebergType {
    /// a primitive by its name: `int`, `decimal(9,2)`, `fixed[16]`, ...
    Primitive(String),
    Struct(Vec<Field>),
    List {
        element_id: i32,
        element_required: bool,
        element: Box<IcebergType>,
    },
    Map {
        key_id: i32,
        key: Box<IcebergType>,
        value_id: i32,
        value_required: bool,
        value: Box<IcebergType>,
    },
    Variant,
}

/// A field of a schema or struct (`IcebergColumnDefinition`).
#[derive(Debug, Clone)]
pub struct Field {
    pub id: i32,
    pub name: String,
    pub required: bool,
    pub ty: IcebergType,
    /// `initial-default`: the value of the field in files written before it was added
    pub initial_default: Option<String>,
}

/// A schema of the table (`IcebergTableSchema`).
#[derive(Debug, Clone)]
pub struct Schema {
    pub id: i32,
    pub fields: Vec<Field>,
}

fn parse_type(value: &Json) -> Result<IcebergType> {
    match value {
        Json::Str(name) if name == "variant" => Ok(IcebergType::Variant),
        Json::Str(name) => Ok(IcebergType::Primitive(name.clone())),
        Json::Object(_) => {
            let kind = str_member(value, "type").unwrap_or_default();
            match kind.as_str() {
                "struct" => Ok(IcebergType::Struct(
                    array_member(value, "fields")
                        .iter()
                        .map(parse_field)
                        .collect::<Result<_>>()?,
                )),
                "list" => Ok(IcebergType::List {
                    element_id: int_member(value, "element-id").unwrap_or(0) as i32,
                    element_required: matches!(member(value, "element-required"), Some(Json::Bool(true))),
                    element: Box::new(parse_type(
                        member(value, "element")
                            .ok_or_else(|| invalid_config("Encountered an invalid type in JSON schema"))?,
                    )?),
                }),
                "map" => Ok(IcebergType::Map {
                    key_id: int_member(value, "key-id").unwrap_or(0) as i32,
                    key: Box::new(parse_type(
                        member(value, "key")
                            .ok_or_else(|| invalid_config("Encountered an invalid type in JSON schema"))?,
                    )?),
                    value_id: int_member(value, "value-id").unwrap_or(0) as i32,
                    value_required: matches!(member(value, "value-required"), Some(Json::Bool(true))),
                    value: Box::new(parse_type(
                        member(value, "value")
                            .ok_or_else(|| invalid_config("Encountered an invalid type in JSON schema"))?,
                    )?),
                }),
                "variant" => Ok(IcebergType::Variant),
                _ => Err(invalid_config("Encountered an invalid type in JSON schema")),
            }
        }
        _ => Err(invalid_config("Encountered an invalid type in JSON schema")),
    }
}

fn parse_field(value: &Json) -> Result<Field> {
    Ok(Field {
        id: int_member(value, "id").unwrap_or(0) as i32,
        name: str_member(value, "name").unwrap_or_default(),
        required: matches!(member(value, "required"), Some(Json::Bool(true))),
        ty: parse_type(member(value, "type").unwrap_or(&Json::Null))?,
        initial_default: member(value, "initial-default")
            .filter(|v| !matches!(v, Json::Null))
            .map(json_text),
    })
}

fn parse_schema(value: &Json, default_id: i32) -> Result<Schema> {
    Ok(Schema {
        id: int_member(value, "schema-id").map_or(default_id, |id| id as i32),
        fields: array_member(value, "fields")
            .iter()
            .map(parse_field)
            .collect::<Result<_>>()?,
    })
}

/// `IcebergColumnDefinition::ParsePrimitiveType` and the nested types of `ParseStructField`.
pub fn logical_type(ty: &IcebergType) -> Result<LogicalType> {
    Ok(match ty {
        IcebergType::Primitive(name) => primitive_type(name)?,
        IcebergType::Struct(fields) => LogicalType::struct_type(
            fields
                .iter()
                .map(|field| Ok((field.name.clone(), logical_type(&field.ty)?)))
                .collect::<Result<_>>()?,
        ),
        IcebergType::List { element, .. } => LogicalType::list(logical_type(element)?),
        IcebergType::Map { key, value, .. } => LogicalType::map(logical_type(key)?, logical_type(value)?),
        IcebergType::Variant => LogicalType::new(pintaildb_common::types::LogicalTypeId::Variant),
    })
}

fn primitive_type(name: &str) -> Result<LogicalType> {
    use pintaildb_common::types::LogicalTypeId;
    Ok(match name {
        "boolean" => LogicalType::BOOLEAN,
        "int" => LogicalType::INTEGER,
        "long" => LogicalType::BIGINT,
        "float" => LogicalType::FLOAT,
        "double" => LogicalType::DOUBLE,
        "date" => LogicalType::DATE,
        "time" => LogicalType::TIME,
        "timestamp" => LogicalType::TIMESTAMP,
        "timestamptz" => LogicalType::new(LogicalTypeId::TimestampTz),
        "timestamp_ns" => LogicalType::new(LogicalTypeId::TimestampNs),
        "timestamptz_ns" => LogicalType::new(LogicalTypeId::TimestampTzNs),
        "string" => LogicalType::VARCHAR,
        "uuid" => LogicalType::UUID,
        "binary" => LogicalType::BLOB,
        "unknown" => LogicalType::SQLNULL,
        _ if name.starts_with("fixed") => LogicalType::BLOB,
        _ if name.starts_with("decimal") => {
            let inner = name
                .find('(')
                .zip(name.rfind(')'))
                .map(|(start, end)| &name[start + 1..end])
                .ok_or_else(|| invalid_config(format!("Encountered an invalid type in JSON schema: {name}")))?;
            let mut digits = inner.split(',').map(|d| d.trim().parse::<u8>());
            match (digits.next(), digits.next()) {
                (Some(Ok(width)), Some(Ok(scale))) => LogicalType::decimal(width, scale),
                _ => {
                    return Err(invalid_config(format!(
                        "Encountered an invalid type in JSON schema: {name}"
                    )));
                }
            }
        }
        _ if name.starts_with("geometry") || name.starts_with("geography") => {
            return Err(not_implemented(format!("Iceberg type '{name}' is not supported")));
        }
        _ => {
            return Err(invalid_config(format!(
                "Encountered an invalid type in JSON schema: {name}"
            )));
        }
    })
}

// ---------------------------------------------------------------------------------------------------------------
// Partition specs, snapshots, refs
// ---------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct PartitionField {
    pub field_id: i32,
    pub name: String,
    pub transform: String,
    pub source_id: i32,
}

#[derive(Debug, Clone)]
pub struct PartitionSpec {
    pub spec_id: i32,
    pub fields: Vec<PartitionField>,
}

impl PartitionSpec {
    /// An identity (or void) only spec partitions nothing an equality delete needs to scope by.
    pub fn is_unpartitioned(&self) -> bool {
        self.fields.iter().all(|field| field.transform == "void")
    }
}

fn parse_spec(value: &Json, spec_id: i32, v1: bool) -> Result<PartitionSpec> {
    let fields = match value {
        Json::Array(items) => items.as_slice(),
        _ => array_member(value, "fields"),
    };
    let missing = fields.iter().filter(|f| int_member(f, "field-id").is_none()).count();
    if missing > 0 && missing < fields.len() {
        return Err(invalid_config(format!(
            "Cannot parse partition spec {spec_id} with missing field IDs: {missing} missing of {} fields",
            fields.len()
        )));
    }
    Ok(PartitionSpec {
        spec_id,
        fields: fields
            .iter()
            .enumerate()
            .map(|(i, field)| PartitionField {
                // v1 specs may leave out field ids: they count from 1000
                field_id: int_member(field, "field-id").map_or(if v1 { 1000 + i as i32 } else { 0 }, |id| id as i32),
                name: str_member(field, "name").unwrap_or_default(),
                transform: str_member(field, "transform").unwrap_or_default(),
                source_id: int_member(field, "source-id").unwrap_or(0) as i32,
            })
            .collect(),
    })
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub snapshot_id: i64,
    pub parent_id: Option<i64>,
    pub sequence_number: i64,
    pub timestamp_ms: i64,
    pub manifest_list: Option<String>,
    /// v1: the manifests themselves, when there is no manifest list
    pub manifests: Vec<String>,
    /// `operation` and the rest of the summary, in their order
    pub summary: Vec<(String, String)>,
    pub schema_id: Option<i32>,
    pub first_row_id: Option<i64>,
}

impl Snapshot {
    pub fn operation(&self) -> Option<&str> {
        self.summary
            .iter()
            .find(|(key, _)| key == "operation")
            .map(|(_, value)| value.as_str())
    }
}

fn parse_snapshot(value: &Json) -> Result<Snapshot> {
    let snapshot_id = int_member(value, "snapshot-id")
        .ok_or_else(|| invalid_config("Snapshot required property 'snapshot-id' is missing"))?;
    let summary = match member(value, "summary") {
        Some(Json::Object(members)) => members.iter().map(|(k, v)| (k.clone(), json_text(v))).collect(),
        _ => Vec::new(),
    };
    Ok(Snapshot {
        snapshot_id,
        parent_id: int_member(value, "parent-snapshot-id"),
        sequence_number: int_member(value, "sequence-number").unwrap_or(0),
        timestamp_ms: int_member(value, "timestamp-ms").unwrap_or(0),
        manifest_list: str_member(value, "manifest-list"),
        manifests: array_member(value, "manifests")
            .iter()
            .filter_map(|m| as_str(m).map(str::to_string))
            .collect(),
        summary,
        schema_id: int_member(value, "schema-id").map(|id| id as i32),
        first_row_id: int_member(value, "first-row-id"),
    })
}

#[derive(Debug, Clone)]
pub struct SnapshotRef {
    pub name: String,
    pub kind: String,
    pub snapshot_id: i64,
    pub max_ref_age_ms: Option<i64>,
    pub min_snapshots_to_keep: Option<i64>,
    pub max_snapshot_age_ms: Option<i64>,
}

/// `IcebergTableMetadata`.
#[derive(Debug, Clone)]
pub struct TableMetadata {
    pub format_version: i64,
    pub table_uuid: Option<String>,
    pub location: String,
    pub last_sequence_number: i64,
    pub schemas: Vec<Schema>,
    pub current_schema_id: i32,
    pub specs: Vec<PartitionSpec>,
    pub default_spec_id: i32,
    pub properties: Vec<(String, String)>,
    pub current_snapshot_id: Option<i64>,
    pub snapshots: Vec<Snapshot>,
    /// (snapshot id, timestamp ms), sorted by time
    pub snapshot_log: Vec<(i64, i64)>,
    pub refs: Vec<SnapshotRef>,
}

impl TableMetadata {
    /// `FromTableMetadata`.
    pub fn parse(text: &str) -> Result<TableMetadata> {
        let root = json::parse(text).map_err(|e| {
            invalid_config(format!(
                "Could not parse Iceberg metadata: {}",
                json::parse_error_text(text, &e)
            ))
        })?;
        if !matches!(root, Json::Object(_)) {
            return Err(invalid_config(
                "Could not parse Iceberg metadata: the root is no JSON object",
            ));
        }
        let format_version = int_member(&root, "format-version")
            .ok_or_else(|| invalid_config("TableMetadata required property 'format-version' is missing"))?;
        if format_version > MAX_FORMAT_VERSION {
            return Err(not_implemented(format!(
                "Iceberg format-version {format_version} is not supported, the highest supported version is \
                 {MAX_FORMAT_VERSION}"
            )));
        }
        let properties: Vec<(String, String)> = match member(&root, "properties") {
            Some(Json::Object(members)) => members.iter().map(|(k, v)| (k.clone(), json_text(v))).collect(),
            _ => Vec::new(),
        };
        if properties.iter().any(|(key, _)| key == "encryption.key-id") {
            return Err(not_implemented(
                "Iceberg table encryption is not supported (encryption.key-id is set)",
            ));
        }
        if !array_member(&root, "encryption-keys").is_empty() {
            return Err(not_implemented(
                "Iceberg table encryption is not supported (encryption-keys is not empty)",
            ));
        }
        let v1 = format_version == 1;
        let mut schemas: Vec<Schema> = array_member(&root, "schemas")
            .iter()
            .map(|schema| parse_schema(schema, 0))
            .collect::<Result<_>>()?;
        if schemas.is_empty()
            && v1
            && let Some(schema) = member(&root, "schema")
        {
            schemas.push(parse_schema(schema, 0)?);
        }
        let current_schema_id = match int_member(&root, "current-schema-id") {
            Some(id) => id as i32,
            None if v1 && member(&root, "schema").is_some() => member(&root, "schema")
                .and_then(|schema| int_member(schema, "schema-id"))
                .unwrap_or(0) as i32,
            None => {
                return Err(invalid_config(
                    "'current_schema_id' field is missing from the metadata.json file",
                ));
            }
        };
        let mut specs: Vec<PartitionSpec> = array_member(&root, "partition-specs")
            .iter()
            .map(|spec| parse_spec(spec, int_member(spec, "spec-id").unwrap_or(0) as i32, v1))
            .collect::<Result<_>>()?;
        if specs.is_empty()
            && v1
            && let Some(spec) = member(&root, "partition-spec")
        {
            specs.push(parse_spec(spec, 0, true)?);
        }
        let default_spec_id = match int_member(&root, "default-spec-id") {
            Some(id) => id as i32,
            None if v1 && member(&root, "partition-spec").is_some() => 0,
            None => {
                return Err(invalid_config(
                    "'default-spec-id' field is missing from the metadata.json file",
                ));
            }
        };
        let mut snapshot_log: Vec<(i64, i64)> = array_member(&root, "snapshot-log")
            .iter()
            .map(|entry| {
                (
                    int_member(entry, "snapshot-id").unwrap_or(0),
                    int_member(entry, "timestamp-ms").unwrap_or(0),
                )
            })
            .collect();
        snapshot_log.sort_by_key(|(_, timestamp)| *timestamp);
        let refs = match member(&root, "refs") {
            Some(Json::Object(members)) => members
                .iter()
                .map(|(name, value)| SnapshotRef {
                    name: name.clone(),
                    kind: str_member(value, "type").unwrap_or_default(),
                    snapshot_id: int_member(value, "snapshot-id").unwrap_or(0),
                    max_ref_age_ms: int_member(value, "max-ref-age-ms"),
                    min_snapshots_to_keep: int_member(value, "min-snapshots-to-keep"),
                    max_snapshot_age_ms: int_member(value, "max-snapshot-age-ms"),
                })
                .collect(),
            _ => Vec::new(),
        };
        Ok(TableMetadata {
            format_version,
            table_uuid: str_member(&root, "table-uuid"),
            location: str_member(&root, "location").unwrap_or_default(),
            last_sequence_number: int_member(&root, "last-sequence-number").unwrap_or(0),
            schemas,
            current_schema_id,
            specs,
            default_spec_id,
            properties,
            current_snapshot_id: int_member(&root, "current-snapshot-id").filter(|id| *id != -1),
            snapshots: array_member(&root, "snapshots")
                .iter()
                .map(parse_snapshot)
                .collect::<Result<_>>()?,
            snapshot_log,
            refs,
        })
    }

    pub fn schema(&self, id: i32) -> Result<&Schema> {
        self.schemas
            .iter()
            .find(|schema| schema.id == id)
            .ok_or_else(|| invalid_config(format!("Schema id {id} not found in Iceberg metadata")))
    }

    pub fn spec(&self, id: i32) -> Option<&PartitionSpec> {
        self.specs.iter().find(|spec| spec.spec_id == id)
    }

    pub fn find_snapshot(&self, id: i64) -> Option<&Snapshot> {
        self.snapshots.iter().find(|snapshot| snapshot.snapshot_id == id)
    }

    /// `GetSnapshotById`
    pub fn snapshot_by_id(&self, id: i64) -> Result<&Snapshot> {
        self.find_snapshot(id)
            .ok_or_else(|| invalid_config(format!("Could not find snapshot with id {id}")))
    }

    /// `GetSnapshotByTimestampMS`: the snapshot-log first (the history of `main`), all snapshots without one.
    fn snapshot_by_timestamp(&self, timestamp_ms: i64) -> Option<&Snapshot> {
        if !self.snapshot_log.is_empty() {
            return self
                .snapshot_log
                .iter()
                .rev()
                .filter(|(_, at)| *at <= timestamp_ms)
                .find_map(|(id, _)| self.find_snapshot(*id));
        }
        let mut best: Option<&Snapshot> = None;
        for snapshot in &self.snapshots {
            if snapshot.timestamp_ms <= timestamp_ms && best.is_none_or(|b| snapshot.timestamp_ms >= b.timestamp_ms) {
                best = Some(snapshot);
            }
        }
        best
    }

    /// `GetSnapshot`: the snapshot to read, if the table has one, and the schema to read it with.
    pub fn select_snapshot(&self, lookup: &SnapshotLookup) -> Result<(Option<&Snapshot>, i32)> {
        match lookup {
            SnapshotLookup::Latest => {
                let snapshot = match self.current_snapshot_id {
                    Some(id) => Some(self.snapshot_by_id(id)?),
                    None => None,
                };
                Ok((snapshot, self.current_schema_id))
            }
            SnapshotLookup::Id(id) => {
                let snapshot = self.snapshot_by_id(*id)?;
                Ok((Some(snapshot), snapshot.schema_id.unwrap_or(self.current_schema_id)))
            }
            SnapshotLookup::Timestamp(timestamp_ms) => {
                let snapshot = self.snapshot_by_timestamp(*timestamp_ms).ok_or_else(|| {
                    invalid_config(format!(
                        "Could not find snapshot at or before timestamp '{}'",
                        format_timestamp_ms(*timestamp_ms)
                    ))
                })?;
                Ok((Some(snapshot), snapshot.schema_id.unwrap_or(self.current_schema_id)))
            }
        }
    }

    /// The field of any schema with field id `id` (`FindColumnByFieldId`).
    pub fn find_field(&self, id: i32) -> Option<&Field> {
        fn find(fields: &[Field], id: i32) -> Option<&Field> {
            for field in fields {
                if field.id == id {
                    return Some(field);
                }
                if let IcebergType::Struct(children) = &field.ty
                    && let Some(found) = find(children, id)
                {
                    return Some(found);
                }
            }
            None
        }
        self.schemas.iter().find_map(|schema| find(&schema.fields, id))
    }

    pub fn property(&self, key: &str) -> Option<&str> {
        self.properties
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }
}

/// `Value::TIMESTAMPMS(..).ToString()`
pub fn format_timestamp_ms(timestamp_ms: i64) -> String {
    pintaildb_common::value::Value::timestamp(pintaildb_common::types::Timestamp(timestamp_ms.saturating_mul(1000)))
        .try_to_string()
        .unwrap_or_else(|_| timestamp_ms.to_string())
}

// ---------------------------------------------------------------------------------------------------------------
// Finding the metadata file
// ---------------------------------------------------------------------------------------------------------------

/// `FileSystem::JoinPath`
pub fn join_path(base: &str, rest: &str) -> String {
    if base.is_empty() {
        return rest.to_string();
    }
    if base.ends_with('/') {
        format!("{base}{rest}")
    } else {
        format!("{base}/{rest}")
    }
}

fn exists(path: &str) -> bool {
    file_system::file_size(path).is_some()
}

fn read_text(path: &str, gzip: bool) -> Result<String> {
    let compression = if gzip {
        file_system::Compression::Gzip
    } else {
        file_system::Compression::Uncompressed
    };
    let bytes = file_system::read_file(path, compression)?;
    String::from_utf8(bytes).map_err(|_| invalid_config(format!("Iceberg metadata file '{path}' is not UTF-8")))
}

/// `GenerateMetaDataUrl`
fn metadata_url(meta_path: &str, version: &str, options: &IcebergOptions) -> Result<String> {
    let suffix = if options.metadata_compression_codec == "gzip" {
        ".gz"
    } else {
        ""
    };
    let mut tried = Vec::new();
    for format in options.version_name_format.split(',') {
        let url = join_path(meta_path, &substitute(format, version, suffix));
        if exists(&url) {
            return Ok(url);
        }
        tried.push(url);
    }
    Err(invalid_config(format!(
        "Iceberg metadata file not found for table version '{version}' using '{}' compression and format(s): '{}', \
         tried paths:\n{}",
        options.metadata_compression_codec,
        options.version_name_format,
        tried.join("\n")
    )))
}

/// `StringUtil::Format(format, a, b)` of a format with two `%s`.
fn substitute(format: &str, first: &str, second: &str) -> String {
    let mut out = String::new();
    let mut arguments = [first, second].into_iter();
    let mut rest = format;
    while let Some(at) = rest.find("%s") {
        out.push_str(&rest[..at]);
        out.push_str(arguments.next().unwrap_or(""));
        rest = &rest[at + 2..];
    }
    out.push_str(rest);
    out
}

/// `GuessTableVersion`: the largest name the formats match.
fn guess_version(meta_path: &str, options: &IcebergOptions) -> Result<String> {
    let suffix = if options.metadata_compression_codec == "gzip" {
        ".gz"
    } else {
        ""
    };
    for format in options.version_name_format.split(',') {
        let pattern = join_path(meta_path, &substitute(format, "*", suffix));
        let mut found = file_system::try_glob(&pattern)?;
        found.sort();
        if let Some(last) = found.pop() {
            return Ok(last);
        }
    }
    Err(invalid_config(format!(
        "Could not guess Iceberg table version using '{}' compression and format(s): '{}'",
        options.metadata_compression_codec, options.version_name_format
    )))
}

/// `GetMetaDataPath`
pub fn metadata_path(path: &str, options: &IcebergOptions, guessing_allowed: bool) -> Result<String> {
    if path.ends_with(".json") {
        return Ok(path.to_string());
    }
    let meta_path = join_path(path, "metadata");
    let version = &options.table_version;
    if version.ends_with(".text") || version.ends_with(".txt") {
        let hint = read_text(&join_path(&meta_path, version), false)?;
        return metadata_url(&meta_path, hint.trim(), options);
    }
    if version != crate::options::UNKNOWN_TABLE_VERSION {
        return metadata_url(&meta_path, version, options);
    }
    let hint_path = join_path(&meta_path, VERSION_HINT_FILE);
    if exists(&hint_path) {
        let hint = read_text(&hint_path, false)?;
        return metadata_url(&meta_path, hint.trim(), options);
    }
    if !options.version_explicitly_set && !guessing_allowed {
        return Err(invalid_config(format!(
            "Failed to read iceberg table. No version was provided and no version-hint could be found, globbing the \
             filesystem to locate the latest version is disabled by default as this is considered unsafe and could \
             result in reading uncommitted data. To enable this use 'SET {VERSION_GUESSING_SETTING} = true;'"
        )));
    }
    guess_version(&meta_path, options)
}

/// `IcebergUtils::ResolveTableMetadata` for a path: the table's location as given, and its metadata.
pub fn resolve(path: &str, options: &IcebergOptions, guessing_allowed: bool) -> Result<TableMetadata> {
    let file = metadata_path(path, options, guessing_allowed)?;
    let gzip = options.metadata_compression_codec == "gzip" || file.ends_with("gz.metadata.json");
    let text = read_text(&file, gzip)?;
    TableMetadata::parse(&text)
}

/// `IcebergUtils::GetFullPath`: a path of the table's metadata, moved under `table_path` (`allow_moved_paths`).
pub fn full_path(table_path: &str, path: &str) -> Result<String> {
    let lower = path.to_lowercase();
    if let Some(found) = lower.rfind("/metadata/") {
        return Ok(join_path(table_path, &path[found + 1..]));
    }
    // `rfind(..) + 1` of C++ is 0 when there is no "/data/": the whole path, under the table
    let found = if lower.starts_with("data") {
        0
    } else {
        lower.rfind("/data/").map_or(0, |at| at + 1)
    };
    Ok(join_path(table_path, &path[found..]))
}
