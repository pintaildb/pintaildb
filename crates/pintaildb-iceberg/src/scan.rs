//! `iceberg_scan`: the data files of a snapshot, read with `read_parquet`, without the rows their delete files
//! delete.
//!
//! The extension drives the parquet scan with its own `MultiFileReader` (`IcebergMultiFileList`,
//! `IcebergMultiFileReader`, the delete filters of `iceberg_delete_file_scanner.cpp`). Here the call is replaced by
//! a query (`bind_replace`, as the extension's first versions did): the manifests are read when the call binds,
//! and the query reads the live data files with `read_parquet`, its `schema` mapping the columns of the snapshot's
//! schema by field id (so renamed, added, dropped and promoted columns read as the snapshot has them, and a column
//! a file lacks reads as its `initial-default`). Positional deletes and deletion vectors are an anti join on the
//! file and its row number; equality deletes an anti join on their columns, for the data files older than the
//! delete (and of its partition, if the delete's spec partitions). Filters and projections reach the parquet scan
//! as for any `read_parquet`.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use pintaildb_common::types::LogicalType;
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::function::udf::{TableUdf, TableUdfBindInput, TableUdfBinding, TableUdfReplacement};

use crate::manifest::{self, DATA_FILE, EQUALITY_DELETES, POSITION_DELETES, STATUS_DELETED};
use crate::metadata::{Field, IcebergType, TableMetadata, invalid_config, logical_type, not_implemented};
use crate::options::IcebergOptions;
use crate::puffin;

/// The column the data files' paths are read into, when deletes need them.
const FILENAME_COLUMN: &str = "__iceberg_filename";

pub struct IcebergScan;

impl TableUdf for IcebergScan {
    fn bind(&self, _input: TableUdfBindInput) -> Result<TableUdfBinding> {
        Err(Error::new(ErrorKind::Internal, "iceberg_scan binds as a query"))
    }

    fn bind_replace(&self, input: &TableUdfBindInput) -> Result<Option<TableUdfReplacement>> {
        build(input).map(Some)
    }
}

/// Whether the setting `name` is true.
pub fn setting_is_true(input: &TableUdfBindInput, name: &str) -> bool {
    input
        .try_setting(name)
        .is_some_and(|value| matches!(value.data(), ValueData::Bool(true)))
}

pub fn path_parameter(input: &TableUdfBindInput) -> Result<String> {
    let value = input
        .parameters
        .first()
        .ok_or_else(|| Error::new(ErrorKind::Binder, "the function needs the path of a table"))?;
    if value.is_null() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "the path of an Iceberg table cannot be NULL",
        ));
    }
    value.try_to_string()
}

/// Resolves the table a call names: its path as given, its options and its metadata.
pub fn resolve(input: &TableUdfBindInput) -> Result<(String, IcebergOptions, TableMetadata)> {
    let path = path_parameter(input)?;
    let options = IcebergOptions::from_named(&input.named_parameters)?;
    let guessing = setting_is_true(input, crate::metadata::VERSION_GUESSING_SETTING);
    let metadata = crate::metadata::resolve(&path, &options, guessing)?;
    Ok((path, options, metadata))
}

/// `"name"`
pub fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

// ---------------------------------------------------------------------------------------------------------------
// The `schema` of read_parquet
// ---------------------------------------------------------------------------------------------------------------

/// How deep the nested types of a field go.
fn depth(ty: &IcebergType) -> usize {
    match ty {
        IcebergType::Primitive(_) | IcebergType::Variant => 0,
        IcebergType::Struct(fields) => 1 + fields.iter().map(|f| depth(&f.ty)).max().unwrap_or(0),
        IcebergType::List { element, .. } => 1 + depth(element),
        IcebergType::Map { key, value, .. } => 1 + depth(key).max(depth(value)),
    }
}

/// The type of a definition of the `schema` map at `level` levels above the leaves: all definitions of a level share
/// it, as the entries of a MAP value must, so leaves have a NULL `children` where the level has one.
fn definition_type(level: usize) -> LogicalType {
    let mut fields = vec![
        ("name".to_string(), LogicalType::VARCHAR),
        ("type".to_string(), LogicalType::VARCHAR),
        ("default_value".to_string(), LogicalType::VARCHAR),
    ];
    if level > 0 {
        fields.push((
            "children".to_string(),
            LogicalType::map(LogicalType::INTEGER, definition_type(level - 1)),
        ));
    }
    LogicalType::struct_type(fields)
}

/// A MAP value of `entries`.
pub fn map_value(key: LogicalType, value: LogicalType, entries: Vec<(Value, Value)>) -> Result<Value> {
    let items = entries
        .into_iter()
        .map(|(k, v)| Value::struct_value(vec![("key".to_string(), k), ("value".to_string(), v)]))
        .collect();
    Value::new(LogicalType::map(key, value), ValueData::List(items))
}

/// The children of a nested type, as (field id, name, type, default).
fn children_of(ty: &IcebergType) -> Vec<(i32, String, IcebergType, Option<String>)> {
    match ty {
        IcebergType::Struct(fields) => fields
            .iter()
            .map(|f| (f.id, f.name.clone(), f.ty.clone(), f.initial_default.clone()))
            .collect(),
        IcebergType::List {
            element_id, element, ..
        } => {
            vec![(*element_id, "element".to_string(), (**element).clone(), None)]
        }
        IcebergType::Map {
            key_id,
            key,
            value_id,
            value,
            ..
        } => vec![
            (*key_id, "key".to_string(), (**key).clone(), None),
            (*value_id, "value".to_string(), (**value).clone(), None),
        ],
        _ => Vec::new(),
    }
}

/// An `initial-default` as text that casts to the column's type (`ParsePrimitiveValue`): binary and fixed defaults
/// are hexadecimal in the metadata.
fn default_text(ty: &IcebergType, default: &str) -> Result<String> {
    let IcebergType::Primitive(name) = ty else {
        return Ok(default.to_string());
    };
    if name != "binary" && !name.starts_with("fixed") {
        return Ok(default.to_string());
    }
    if !default.len().is_multiple_of(2) || !default.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid_config(format!("Invalid hexadecimal default '{default}'")));
    }
    if let Some(length) = name.strip_prefix("fixed[").and_then(|l| l.strip_suffix(']'))
        && length.parse::<usize>().ok() != Some(default.len() / 2)
    {
        return Err(invalid_config(format!(
            "Invalid default length for {name}: '{default}'"
        )));
    }
    let mut text = String::with_capacity(default.len() * 2);
    for pair in default.as_bytes().chunks(2) {
        text.push_str("\\x");
        text.push(pair[0] as char);
        text.push(pair[1] as char);
    }
    Ok(text)
}

/// The definition of one column of the `schema` map.
fn definition(name: &str, ty: &IcebergType, default: Option<&str>, level: usize) -> Result<Value> {
    let default = default.map(|d| default_text(ty, d)).transpose()?;
    let default = default.as_deref();
    let mut fields = vec![
        ("name".to_string(), Value::varchar(name)),
        ("type".to_string(), Value::varchar(logical_type(ty)?.to_string())),
        (
            "default_value".to_string(),
            default.map_or_else(|| Value::null(LogicalType::VARCHAR), Value::varchar),
        ),
    ];
    if level > 0 {
        let child_type = definition_type(level - 1);
        let children = children_of(ty);
        let value = if children.is_empty() {
            Value::null(LogicalType::map(LogicalType::INTEGER, child_type))
        } else {
            let entries = children
                .iter()
                .map(|(id, name, ty, default)| {
                    Ok((
                        Value::integer(*id),
                        definition(name, ty, default.as_deref(), level - 1)?,
                    ))
                })
                .collect::<Result<_>>()?;
            map_value(LogicalType::INTEGER, child_type, entries)?
        };
        fields.push(("children".to_string(), value));
    }
    Ok(Value::struct_value(fields))
}

/// The `schema` of `read_parquet`: `columns` (field id, name, type, default) by field id.
fn schema_value(columns: &[(i32, String, IcebergType, Option<String>)]) -> Result<Value> {
    let level = columns.iter().map(|(_, _, ty, _)| depth(ty)).max().unwrap_or(0);
    let entries = columns
        .iter()
        .map(|(id, name, ty, default)| Ok((Value::integer(*id), definition(name, ty, default.as_deref(), level)?)))
        .collect::<Result<_>>()?;
    map_value(LogicalType::INTEGER, definition_type(level), entries)
}

fn varchar_list(items: impl IntoIterator<Item = String>) -> Result<Value> {
    Value::list(LogicalType::VARCHAR, items.into_iter().map(Value::varchar).collect())
}

// ---------------------------------------------------------------------------------------------------------------
// Planning the files
// ---------------------------------------------------------------------------------------------------------------

struct DataFileTask {
    /// as the manifest has it, which deletes refer to
    original: String,
    /// as it is read
    path: String,
    sequence_number: i64,
    spec_id: i32,
    partition: Value,
    /// `lower_bounds`, `upper_bounds` and `null_value_counts` of the manifest, by field id
    lower_bounds: Value,
    upper_bounds: Value,
    null_value_counts: Value,
}

struct DeleteFile {
    path: String,
    sequence_number: i64,
    spec_id: i32,
    partition: Value,
    equality_ids: Vec<i32>,
    referenced_data_file: Option<String>,
    is_puffin: bool,
    content_offset: Option<i64>,
    content_size: Option<i64>,
}

/// What makes data files read together: the equality deletes that apply to them, and the columns (by position)
/// their identity partition fixes.
type GroupKey = (Vec<usize>, Vec<(usize, Value)>);

/// What a group of data files with the same equality deletes reads.
#[derive(Default)]
struct Group {
    files: Vec<usize>,
    /// the equality delete files, by their equality ids
    equality: BTreeMap<Vec<i32>, Vec<usize>>,
}

struct Query {
    sql: String,
    parameters: Vec<(String, Value)>,
}

impl Query {
    fn parameter(&mut self, value: Value) -> String {
        let name = format!("__iceberg_{}", self.parameters.len());
        self.parameters.push((name.clone(), value));
        format!("${name}")
    }
}

fn build(input: &TableUdfBindInput) -> Result<TableUdfReplacement> {
    let (path, options, metadata) = resolve(input)?;
    let (snapshot, schema_id) = metadata.select_snapshot(&options.snapshot)?;
    let schema = metadata.schema(schema_id)?.clone();
    let mut query = Query {
        sql: String::new(),
        parameters: Vec::new(),
    };
    // names that differ in case only are made unique, as `read_parquet` does
    let names = pintaildb_core::execution::parquet::deduplicate_names(schema.fields.iter().map(|f| &f.name));
    let empty = |query: &mut Query| -> Result<()> {
        let mut items = Vec::new();
        for (field, name) in schema.fields.iter().zip(&names) {
            let parameter = query.parameter(Value::null(logical_type(&field.ty)?));
            items.push(format!("{parameter} AS {}", quote(name)));
        }
        query.sql = format!("SELECT {} WHERE false", items.join(", "));
        Ok(())
    };
    let Some(snapshot) = snapshot else {
        empty(&mut query)?;
        return Ok(TableUdfReplacement {
            sql: query.sql,
            parameters: query.parameters,
        });
    };
    // the manifests and data files the WHERE rules out by their partitions are left out; the delete manifests are
    // all read
    let collated = input
        .try_setting("default_collation")
        .is_some_and(|value| !value.is_null() && value.try_to_string().is_ok_and(|text| !text.is_empty()));
    let pruner = crate::prune::Pruner::new(&input.filters, &schema.fields, &names, collated);
    let mut manifests = Vec::new();
    for file in manifest::read_manifest_list(&path, &metadata, snapshot, &options)? {
        if file.content == manifest::CONTENT_DATA
            && !pruner.is_empty()
            && metadata
                .spec(file.spec_id)
                .is_some_and(|spec| pruner.skips_manifest(spec, &file.partitions))
        {
            continue;
        }
        let entries = manifest::read_manifest(&path, &file, &options)?;
        manifests.push(manifest::Manifest { file, entries });
    }
    let mut data_files = Vec::new();
    let mut deletes = Vec::new();
    for manifest in &manifests {
        for entry in &manifest.entries {
            if entry.status == STATUS_DELETED {
                continue;
            }
            let file = &entry.data_file;
            let resolved = manifest::resolve_path(&path, &file.file_path, &options)?;
            let sequence_number = entry.data_sequence_number(&manifest.file)?;
            match file.content {
                DATA_FILE => {
                    if file.file_format.eq_ignore_ascii_case("puffin") {
                        continue;
                    }
                    if !pruner.is_empty()
                        && metadata
                            .spec(manifest.file.spec_id)
                            .is_some_and(|spec| pruner.skips_file(spec, &file.partition))
                    {
                        continue;
                    }
                    if !file.file_format.eq_ignore_ascii_case("parquet") {
                        return Err(not_implemented(format!(
                            "Iceberg data files in the {} format are not supported",
                            file.file_format
                        )));
                    }
                    data_files.push(DataFileTask {
                        original: file.file_path.clone(),
                        path: resolved,
                        sequence_number,
                        spec_id: manifest.file.spec_id,
                        partition: file.partition.clone(),
                        lower_bounds: file.lower_bounds.clone(),
                        upper_bounds: file.upper_bounds.clone(),
                        null_value_counts: file.null_value_counts.clone(),
                    });
                }
                POSITION_DELETES | EQUALITY_DELETES => {
                    let is_puffin = file.file_format.eq_ignore_ascii_case("puffin");
                    if !is_puffin && !file.file_format.eq_ignore_ascii_case("parquet") {
                        return Err(not_implemented(format!(
                            "Iceberg delete files in the {} format are not supported",
                            file.file_format
                        )));
                    }
                    deletes.push(DeleteFile {
                        path: resolved,
                        sequence_number,
                        spec_id: manifest.file.spec_id,
                        partition: file.partition.clone(),
                        equality_ids: if file.content == EQUALITY_DELETES {
                            file.equality_ids.clone()
                        } else {
                            Vec::new()
                        },
                        referenced_data_file: file.referenced_data_file.clone(),
                        is_puffin,
                        content_offset: file.content_offset,
                        content_size: file.content_size_in_bytes,
                    });
                }
                other => return Err(invalid_config(format!("Unknown data file content type {other}"))),
            }
        }
    }
    if data_files.is_empty() {
        empty(&mut query)?;
        return Ok(TableUdfReplacement {
            sql: query.sql,
            parameters: query.parameters,
        });
    }

    // deletion vectors: decoded now, a list of positions per data file
    let skip_verification = setting_is_true(input, puffin::SKIP_VERIFICATION_SETTING);
    let mut vectors: HashMap<String, Vec<i64>> = HashMap::new();
    for delete in deletes.iter().filter(|d| d.is_puffin) {
        if metadata.format_version < 3 {
            return Err(invalid_config(format!(
                "DeletionVector not supported in Iceberg V{}",
                metadata.format_version
            )));
        }
        let referenced = delete
            .referenced_data_file
            .clone()
            .ok_or_else(|| invalid_config("Puffin delete file is missing 'referenced_data_file'"))?;
        let offset = delete
            .content_offset
            .ok_or_else(|| invalid_config("Puffin delete file is missing 'content_offset"))?;
        let size = delete
            .content_size
            .ok_or_else(|| invalid_config("Puffin delete file is missing 'content_size_in_bytes"))?;
        if !skip_verification && let Some(error) = puffin::verify(&delete.path, offset, size)? {
            return Err(invalid_config(format!(
                "{error}. Older versions of PintailDB wrote deletion vector files as bare blobs. To read those files, \
                 run \"SET {} = true\"",
                puffin::SKIP_VERIFICATION_SETTING
            )));
        }
        let blob = pintaildb_core::execution::file_system::read_range(&delete.path, offset as u64, size as usize)?;
        if vectors.contains_key(&referenced) {
            return Err(invalid_config(
                "Table is corrupt, two or more deletion vectors exist for the same referenced_data_file",
            ));
        }
        vectors.insert(referenced, puffin::decode(&blob)?);
    }

    // the equality deletes of each data file: newer, and of its partition if the delete's spec partitions
    // and the columns an identity partition gives: the files of a partition need not have them
    let mut groups: Vec<(GroupKey, Group)> = Vec::new();
    for (index, data) in data_files.iter().enumerate() {
        let constants = partition_constants(&metadata, &schema.fields, data)?;
        let applicable: Vec<usize> = deletes
            .iter()
            .enumerate()
            .filter(|(_, delete)| {
                !delete.equality_ids.is_empty()
                    && delete.sequence_number > data.sequence_number
                    && (metadata.spec(delete.spec_id).is_none_or(|spec| spec.is_unpartitioned())
                        || (delete.spec_id == data.spec_id && delete.partition == data.partition))
            })
            .map(|(at, _)| at)
            .collect();
        let key = (applicable.clone(), constants);
        let at = match groups.iter().position(|(k, _)| *k == key) {
            Some(at) => at,
            None => {
                groups.push((key, Group::default()));
                groups.len() - 1
            }
        };
        let group = &mut groups[at].1;
        group.files.push(index);
        if group.equality.is_empty() {
            for at in applicable {
                let mut ids = deletes[at].equality_ids.clone();
                ids.sort_unstable();
                group.equality.entry(ids).or_default().push(at);
            }
        }
    }

    // the columns of the data: the schema's, and those equality deletes compare that it lacks
    let mut read_columns: Vec<(i32, String, IcebergType, Option<String>)> = schema
        .fields
        .iter()
        .zip(&names)
        .map(|(f, name): (&Field, &String)| (f.id, name.clone(), f.ty.clone(), f.initial_default.clone()))
        .collect();
    let mut equality_column: HashMap<i32, String> = HashMap::new();
    for delete in &deletes {
        for id in &delete.equality_ids {
            if equality_column.contains_key(id) {
                continue;
            }
            let name = match schema.fields.iter().position(|f| f.id == *id) {
                Some(at) => names[at].clone(),
                None => {
                    let field = metadata.find_field(*id).ok_or_else(|| {
                        invalid_config(format!(
                            "Equality delete column with field id {id} is not in any schema"
                        ))
                    })?;
                    if read_columns.iter().any(|(existing, ..)| existing == id) {
                        return Err(not_implemented(
                            "equality deletes on a nested column of the table are not supported",
                        ));
                    }
                    let name = format!("__iceberg_equality_{id}");
                    read_columns.push((*id, name.clone(), field.ty.clone(), None));
                    name
                }
            };
            equality_column.insert(*id, name);
        }
    }
    let schema_parameter = query.parameter(schema_value(&read_columns)?);
    // `IcebergTableMetadata::mappings`: files written without field ids (migrated tables) are read by name
    // a file without field ids reads a column the name mapping leaves out as NULL: its bounds don't hold then
    let mapped_ids: Option<Vec<i32>> =
        metadata
            .property("schema.name-mapping.default")
            .map(|text| match &pintaildb_common::json::parse(text) {
                Ok(pintaildb_common::json::Json::Array(entries)) => entries
                    .iter()
                    .filter_map(|entry| crate::metadata::member(entry, "field-id").and_then(crate::metadata::as_i64))
                    .filter_map(|id| i32::try_from(id).ok())
                    .collect(),
                _ => Vec::new(),
            });
    let name_mapping = match metadata.property("schema.name-mapping.default") {
        Some(mapping) => format!(", name_mapping={}", query.parameter(Value::varchar(mapping))),
        None => String::new(),
    };
    let position_files: Vec<&DeleteFile> = deletes
        .iter()
        .filter(|d| d.equality_ids.is_empty() && !d.is_puffin)
        .collect();

    let mut parts = Vec::new();
    for ((_, constants), group) in &groups {
        let mut select = Vec::with_capacity(names.len());
        for (at, name) in names.iter().enumerate() {
            match constants.iter().find(|(column, _)| *column == at) {
                Some((_, value)) => {
                    let parameter = query.parameter(value.clone());
                    select.push(format!("{parameter} AS {}", quote(name)));
                }
                None => select.push(quote(name)),
            }
        }
        let files: Vec<&DataFileTask> = group.files.iter().map(|&i| &data_files[i]).collect();
        // each file with the bounds of its columns, which `read_parquet` leaves the file out by
        let file_entries = files
            .iter()
            .map(|file| file_entry(file, &schema.fields, &names, mapped_ids.as_deref()))
            .collect::<Result<Vec<_>>>()?;
        let files_parameter = match file_entries.first() {
            Some(first) => query.parameter(Value::list(first.logical_type().clone(), file_entries)?),
            None => query.parameter(varchar_list(Vec::new())?),
        };
        // the positional deletes that may apply: older data files, the referenced file if any
        let positional: Vec<&DeleteFile> = position_files
            .iter()
            .copied()
            .filter(|delete| {
                files.iter().any(|data| {
                    delete.sequence_number >= data.sequence_number
                        && delete.referenced_data_file.as_ref().is_none_or(|r| *r == data.original)
                })
            })
            .collect();
        let mut vector_files = Vec::new();
        let mut vector_positions = Vec::new();
        for data in &files {
            if let Some(positions) = vectors.get(&data.original) {
                for position in positions {
                    vector_files.push(Value::varchar(&data.path));
                    vector_positions.push(Value::bigint(*position));
                }
            }
        }
        let has_positions = !positional.is_empty() || !vector_files.is_empty();
        let mut sql = format!(
            "SELECT {} FROM read_parquet({files_parameter}, schema={schema_parameter}{name_mapping}",
            select.join(", ")
        );
        if has_positions {
            sql += &format!(", filename='{FILENAME_COLUMN}', file_row_number=true");
        }
        sql += ") AS __iceberg_data";
        let mut conditions = Vec::new();
        if has_positions {
            let mut sources = Vec::new();
            if !positional.is_empty() {
                let delete_files = query.parameter(varchar_list(positional.iter().map(|d| d.path.clone()))?);
                if options.allow_moved_paths {
                    // the deletes name the files as the manifests do: read them where they were moved to
                    let original = query.parameter(varchar_list(files.iter().map(|f| f.original.clone()))?);
                    let moved = query.parameter(varchar_list(files.iter().map(|f| f.path.clone()))?);
                    sources.push(format!(
                        "SELECT __iceberg_map.n AS f, __iceberg_pos.pos AS pos FROM read_parquet({delete_files}, \
                         union_by_name=true) AS __iceberg_pos JOIN (SELECT unnest({original}) AS o, unnest({moved}) \
                         AS n) AS __iceberg_map ON __iceberg_pos.file_path = __iceberg_map.o"
                    ));
                } else {
                    sources.push(format!(
                        "SELECT file_path AS f, pos FROM read_parquet({delete_files}, union_by_name=true)"
                    ));
                }
            }
            if !vector_files.is_empty() {
                let paths = query.parameter(Value::list(LogicalType::VARCHAR, vector_files)?);
                let positions = query.parameter(Value::list(LogicalType::BIGINT, vector_positions)?);
                sources.push(format!("SELECT unnest({paths}) AS f, unnest({positions}) AS pos"));
            }
            conditions.push(format!(
                "NOT EXISTS (SELECT 1 FROM ({}) AS __iceberg_deleted WHERE __iceberg_deleted.f = \
                 __iceberg_data.{FILENAME_COLUMN} AND __iceberg_deleted.pos = __iceberg_data.file_row_number)",
                sources.join(" UNION ALL ")
            ));
        }
        for (ids, delete_indexes) in &group.equality {
            let mut delete_columns = Vec::new();
            for id in ids {
                let field = metadata.find_field(*id).ok_or_else(|| {
                    invalid_config(format!(
                        "Equality delete column with field id {id} is not in any schema"
                    ))
                })?;
                delete_columns.push((*id, format!("__iceberg_delete_{id}"), field.ty.clone(), None));
            }
            let delete_schema = query.parameter(schema_value(&delete_columns)?);
            let delete_files = query.parameter(varchar_list(delete_indexes.iter().map(|&i| deletes[i].path.clone()))?);
            let mut matches = Vec::with_capacity(ids.len());
            for id in ids {
                // a column an identity partition fixes compares with the partition's value
                let constant = schema
                    .fields
                    .iter()
                    .position(|f| f.id == *id)
                    .and_then(|at| constants.iter().find(|(column, _)| *column == at));
                let data = match constant {
                    Some((_, value)) => query.parameter(value.clone()),
                    None => format!("__iceberg_data.{}", quote(&equality_column[id])),
                };
                matches.push(format!(
                    "__iceberg_equality.__iceberg_delete_{id} IS NOT DISTINCT FROM {data}"
                ));
            }
            conditions.push(format!(
                "NOT EXISTS (SELECT 1 FROM read_parquet({delete_files}, schema={delete_schema}) AS __iceberg_equality \
                 WHERE {})",
                matches.join(" AND ")
            ));
        }
        if !conditions.is_empty() {
            sql += " WHERE ";
            sql += &conditions.join(" AND ");
        }
        parts.push(sql);
    }
    query.sql = if parts.len() == 1 {
        parts.pop().expect("one part")
    } else {
        format!("SELECT * FROM ({}) AS __iceberg_scan", parts.join(" UNION ALL "))
    };
    Ok(TableUdfReplacement {
        sql: query.sql,
        parameters: query.parameters,
    })
}

/// A data file as `read_parquet` takes it: its path, and its `column_statistics` from the bounds and null counts
/// the manifest has for the top-level columns of `fields` (named `names`), for skipping it by the filters
/// (`IcebergMultiFileList`'s pruning by the data file's bounds). Floating point columns (NaN), binary ones and
/// strings that aren't UTF-8 get none, and with a name mapping the columns it doesn't map.
fn file_entry(file: &DataFileTask, fields: &[Field], names: &[String], mapped_ids: Option<&[i32]>) -> Result<Value> {
    use pintaildb_common::types::LogicalTypeId as Id;
    let by_id = |map: &Value, id: i32| -> Option<Value> {
        let ValueData::List(entries) = map.data() else {
            return None;
        };
        entries
            .iter()
            .find(|entry| manifest::int_of(manifest::field(entry, "key")) == Some(i64::from(id)))
            .and_then(|entry| manifest::field(entry, "value").cloned())
    };
    let bytes = |value: Option<Value>| -> Option<Vec<u8>> {
        match value?.data() {
            ValueData::Bytes(bytes) => Some(bytes.clone()),
            _ => None,
        }
    };
    let stats_type = LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR);
    let mut columns = Vec::new();
    for (field, name) in fields.iter().zip(names) {
        let IcebergType::Primitive(_) = &field.ty else {
            continue;
        };
        if mapped_ids.is_some_and(|ids| !ids.contains(&field.id)) {
            continue;
        }
        let ty = logical_type(&field.ty)?;
        if !matches!(
            ty.id(),
            Id::Boolean
                | Id::Integer
                | Id::BigInt
                | Id::Decimal
                | Id::Date
                | Id::Time
                | Id::Timestamp
                | Id::TimestampTz
                | Id::TimestampNs
                | Id::TimestampTzNs
                | Id::Varchar
                | Id::Uuid
        ) {
            continue;
        }
        let (Some(lower), Some(upper)) = (
            bytes(by_id(&file.lower_bounds, field.id)),
            bytes(by_id(&file.upper_bounds, field.id)),
        ) else {
            continue;
        };
        if ty.id() == Id::Varchar && (std::str::from_utf8(&lower).is_err() || std::str::from_utf8(&upper).is_err()) {
            continue;
        }
        let (min, max) = (
            crate::bounds::deserialize(&lower, &ty),
            crate::bounds::deserialize(&upper, &ty),
        );
        if min.is_null() || max.is_null() {
            continue;
        }
        let mut stats = vec![
            (Value::varchar("min"), Value::varchar(min.try_to_string()?)),
            (Value::varchar("max"), Value::varchar(max.try_to_string()?)),
        ];
        if let Some(nulls) = manifest::int_of(by_id(&file.null_value_counts, field.id).as_ref()) {
            stats.push((Value::varchar("null_count"), Value::varchar(nulls.to_string())));
        }
        columns.push((
            Value::varchar(name),
            map_value(LogicalType::VARCHAR, LogicalType::VARCHAR, stats)?,
        ));
    }
    Ok(Value::struct_value(vec![
        ("filename".to_string(), Value::varchar(&file.path)),
        (
            "column_statistics".to_string(),
            map_value(LogicalType::VARCHAR, stats_type, columns)?,
        ),
    ]))
}

/// `IcebergPartitionConstants::Resolve`: the columns of `fields` (by position) an identity partition of `data`'s
/// spec fixes, with their values cast to the columns' types.
fn partition_constants(metadata: &TableMetadata, fields: &[Field], data: &DataFileTask) -> Result<Vec<(usize, Value)>> {
    let (Some(spec), ValueData::Struct(values)) = (metadata.spec(data.spec_id), data.partition.data()) else {
        return Ok(Vec::new());
    };
    let mut constants = Vec::new();
    for (spec_field, value) in spec.fields.iter().zip(values) {
        if spec_field.transform != "identity" {
            continue;
        }
        let Some(at) = fields.iter().position(|f| f.id == spec_field.source_id) else {
            continue;
        };
        let ty = logical_type(&fields[at].ty)?;
        let value = if value.is_null() {
            Value::null(ty)
        } else if *value.logical_type() == ty {
            value.clone()
        } else {
            match pintaildb_core::function::cast::cast_value(value, &ty) {
                Ok(value) => value,
                Err(_) => continue,
            }
        };
        constants.push((at, value));
    }
    Ok(constants)
}

/// `iceberg_scan(path, ...)` with its named parameters.
pub fn named_parameters() -> Vec<(String, LogicalType)> {
    let mut parameters = crate::options::named_parameters(true);
    parameters.push(("mode".to_string(), LogicalType::VARCHAR));
    parameters
}

/// The overload of `iceberg_scan`.
pub fn function() -> Arc<dyn TableUdf> {
    Arc::new(IcebergScan)
}
