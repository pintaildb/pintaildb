//! `IcebergOptions`: the named parameters the functions share.

use pintaildb_common::Result;
use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::value::{Value, ValueData};

use crate::metadata::invalid_input;

/// `UNKNOWN_TABLE_VERSION`
pub const UNKNOWN_TABLE_VERSION: &str = "?";
/// `DEFAULT_TABLE_VERSION_FORMAT`
pub const DEFAULT_VERSION_NAME_FORMAT: &str = "v%s%s.metadata.json,%s%s.metadata.json";

/// `IcebergSnapshotLookup`
#[derive(Debug, Clone, PartialEq)]
pub enum SnapshotLookup {
    Latest,
    Id(i64),
    /// epoch milliseconds
    Timestamp(i64),
}

#[derive(Debug, Clone)]
pub struct IcebergOptions {
    pub allow_moved_paths: bool,
    pub metadata_compression_codec: String,
    pub table_version: String,
    pub version_explicitly_set: bool,
    pub version_name_format: String,
    pub snapshot: SnapshotLookup,
}

impl Default for IcebergOptions {
    fn default() -> Self {
        IcebergOptions {
            allow_moved_paths: false,
            metadata_compression_codec: "none".to_string(),
            table_version: UNKNOWN_TABLE_VERSION.to_string(),
            version_explicitly_set: false,
            version_name_format: DEFAULT_VERSION_NAME_FORMAT.to_string(),
            snapshot: SnapshotLookup::Latest,
        }
    }
}

/// The named parameters of the functions that read a table's metadata (`AddNamedParameters`).
pub fn named_parameters(with_snapshot: bool) -> Vec<(String, LogicalType)> {
    let mut parameters = vec![
        ("allow_moved_paths".to_string(), LogicalType::BOOLEAN),
        ("metadata_compression_codec".to_string(), LogicalType::VARCHAR),
        ("version".to_string(), LogicalType::new(LogicalTypeId::Any)),
        ("version_name_format".to_string(), LogicalType::VARCHAR),
    ];
    if with_snapshot {
        parameters.push((
            "snapshot_from_timestamp".to_string(),
            LogicalType::new(LogicalTypeId::Any),
        ));
        parameters.push(("snapshot_from_id".to_string(), LogicalType::UBIGINT));
    }
    parameters
}

fn text(value: &Value) -> Result<String> {
    value.try_to_string()
}

/// `CountOccurrences(value, "%s")`
fn count_substitutions(format: &str) -> usize {
    format.matches("%s").count()
}

impl IcebergOptions {
    /// `IcebergOptions::IcebergOptions(named_parameters)`
    pub fn from_named(named: &[(String, Value)]) -> Result<IcebergOptions> {
        let mut options = IcebergOptions::default();
        let mut snapshot: Option<SnapshotLookup> = None;
        for (name, value) in named {
            match name.to_lowercase().as_str() {
                "allow_moved_paths" => {
                    options.allow_moved_paths = matches!(value.data(), ValueData::Bool(true));
                }
                "metadata_compression_codec" => options.metadata_compression_codec = text(value)?,
                "version" => {
                    options.table_version = text(value)?;
                    options.version_explicitly_set = true;
                }
                "version_name_format" => {
                    let format = text(value)?;
                    let count = count_substitutions(&format);
                    if count != 2 {
                        return Err(invalid_input(format!(
                            "'version_name_format' has to contain two occurrences of '%s' in it, found {count}"
                        )));
                    }
                    options.version_name_format = format;
                }
                "snapshot_from_id" => {
                    if snapshot.is_some() {
                        return Err(invalid_input(
                            "Can't use 'snapshot_from_id' in combination with 'snapshot_from_timestamp'",
                        ));
                    }
                    let id = match value.data() {
                        ValueData::UInt64(id) => *id as i64,
                        _ => text(value)?
                            .parse::<u64>()
                            .map_err(|_| invalid_input("Invalid snapshot_from_id"))?
                            as i64,
                    };
                    snapshot = Some(SnapshotLookup::Id(id));
                }
                "snapshot_from_timestamp" => {
                    if snapshot.is_some() {
                        return Err(invalid_input(
                            "Can't use 'snapshot_from_id' in combination with 'snapshot_from_timestamp'",
                        ));
                    }
                    let ms = pintaildb_core::function::cast::cast_value(
                        value,
                        &LogicalType::new(LogicalTypeId::TimestampMs),
                    )?;
                    let ms = match ms.data() {
                        ValueData::Int64(ms) => *ms,
                        _ => return Err(invalid_input("snapshot_from_timestamp cannot be NULL")),
                    };
                    // `IcebergSnapshotLookup::FromTimestamp`: not in the future
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_millis() as i64);
                    if ms > now {
                        return Err(invalid_input(format!(
                            "Can not time travel to '{}', it lies in the future (the current timestamp is '{}')",
                            crate::metadata::format_timestamp_ms(ms),
                            crate::metadata::format_timestamp_ms(now)
                        )));
                    }
                    snapshot = Some(SnapshotLookup::Timestamp(ms));
                }
                _ => {}
            }
        }
        options.snapshot = snapshot.unwrap_or(SnapshotLookup::Latest);
        Ok(options)
    }
}
