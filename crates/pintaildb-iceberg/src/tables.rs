//! The metadata table functions: `iceberg_metadata`, `iceberg_snapshots`, `iceberg_history`, `iceberg_refs`,
//! `iceberg_manifests`, `iceberg_files` and `iceberg_partition_specs` (`src/function/metadata/*.cpp`). Their rows
//! are made when the call binds, a value at a time: they are the table's metadata, not its data.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use pintaildb_common::Result;
use pintaildb_common::STANDARD_VECTOR_SIZE;
use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_core::function::udf::{TableUdf, TableUdfBindInput, TableUdfBinding, TableUdfRun, TableUdfScan};

use crate::bounds;
use crate::manifest::{self, STATUS_DELETED, field, int_of};
use crate::metadata::{Field, IcebergType, TableMetadata, invalid_input, logical_type};
use crate::scan::{map_value, resolve};

// ---------------------------------------------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------------------------------------------

struct Rows {
    types: Vec<LogicalType>,
    rows: Arc<Vec<Vec<Value>>>,
}

struct RowsRun {
    types: Vec<LogicalType>,
    rows: Arc<Vec<Vec<Value>>>,
    column_ids: Vec<usize>,
    offset: usize,
}

impl TableUdfScan for Rows {
    fn init(&self, column_ids: &[usize]) -> Result<Box<dyn TableUdfRun>> {
        Ok(Box::new(RowsRun {
            types: self.types.clone(),
            rows: self.rows.clone(),
            column_ids: column_ids.to_vec(),
            offset: 0,
        }))
    }
}

impl TableUdfRun for RowsRun {
    fn next(&mut self, output: &mut DataChunk) -> Result<()> {
        let count = (self.rows.len() - self.offset).min(STANDARD_VECTOR_SIZE);
        for (i, &column) in self.column_ids.iter().enumerate() {
            let mut vector = Vector::new(self.types[column].clone(), count);
            for row in 0..count {
                vector.set_value(row, &self.rows[self.offset + row][column])?;
            }
            *output.column_mut(i) = vector;
        }
        self.offset += count;
        output.set_len(count);
        Ok(())
    }
}

fn binding(columns: Vec<(&str, LogicalType)>, rows: Vec<Vec<Value>>) -> TableUdfBinding {
    let (names, types): (Vec<String>, Vec<LogicalType>) =
        columns.into_iter().map(|(name, ty)| (name.to_string(), ty)).unzip();
    TableUdfBinding {
        names,
        types: types.clone(),
        cardinality: Some((rows.len() as u64, true)),
        scan: Arc::new(Rows {
            types,
            rows: Arc::new(rows),
        }),
    }
}

fn optional_bigint(value: Option<i64>) -> Value {
    value.map_or_else(|| Value::null(LogicalType::BIGINT), Value::bigint)
}

fn optional_integer(value: Option<i64>) -> Value {
    value.map_or_else(|| Value::null(LogicalType::INTEGER), |v| Value::integer(v as i32))
}

fn timestamp_ms(ms: i64) -> Value {
    Value::new(LogicalType::new(LogicalTypeId::TimestampMs), ValueData::Int64(ms)).expect("an int64 timestamp")
}

/// `memory.main.t1`: a table of a database that is not an Iceberg catalog.
fn check_not_catalog_table(input: &TableUdfBindInput) -> Result<()> {
    let Some(value) = input.parameters.first() else {
        return Ok(());
    };
    let text = value.try_to_string().unwrap_or_default();
    let parts: Vec<&str> = text.split('.').collect();
    if parts.len() == 3
        && !text.contains('/')
        && !text.contains('\\')
        && pintaildb_core::execution::file_system::file_size(&text).is_none()
    {
        return Err(invalid_input(format!("Table {text} is not an Iceberg table")));
    }
    Ok(())
}

fn varchar() -> LogicalType {
    LogicalType::VARCHAR
}

// ---------------------------------------------------------------------------------------------------------------
// iceberg_snapshots, iceberg_history, iceberg_refs, iceberg_partition_specs
// ---------------------------------------------------------------------------------------------------------------

pub struct Snapshots;

impl TableUdf for Snapshots {
    fn bind(&self, input: TableUdfBindInput) -> Result<TableUdfBinding> {
        check_not_catalog_table(&input)?;
        let (_, _, metadata) = resolve(&input)?;
        let summary_type = LogicalType::map(varchar(), varchar());
        let mut rows = Vec::new();
        for snapshot in &metadata.snapshots {
            // `SummaryValue`: by key, as the extension keeps the summary in an ordered map
            let mut summary: Vec<(&String, &String)> = snapshot
                .summary
                .iter()
                .filter(|(key, _)| key != "operation")
                .map(|(k, v)| (k, v))
                .collect();
            summary.sort();
            let summary: Vec<(Value, Value)> = summary
                .into_iter()
                .map(|(k, v)| (Value::varchar(k), Value::varchar(v)))
                .collect();
            rows.push(vec![
                Value::ubigint(snapshot.sequence_number as u64),
                Value::ubigint(snapshot.snapshot_id as u64),
                optional_bigint(snapshot.parent_id),
                timestamp_ms(snapshot.timestamp_ms),
                snapshot
                    .manifest_list
                    .as_ref()
                    .map_or_else(|| Value::null(varchar()), Value::varchar),
                snapshot
                    .operation()
                    .map_or_else(|| Value::null(varchar()), Value::varchar),
                map_value(varchar(), varchar(), summary)?,
            ]);
        }
        Ok(binding(
            vec![
                ("sequence_number", LogicalType::UBIGINT),
                ("snapshot_id", LogicalType::UBIGINT),
                ("parent_id", LogicalType::BIGINT),
                ("timestamp_ms", LogicalType::new(LogicalTypeId::TimestampMs)),
                ("manifest_list", varchar()),
                ("operation", varchar()),
                ("summary", summary_type),
            ],
            rows,
        ))
    }
}

pub struct History;

impl TableUdf for History {
    fn bind(&self, input: TableUdfBindInput) -> Result<TableUdfBinding> {
        check_not_catalog_table(&input)?;
        let (_, _, metadata) = resolve(&input)?;
        // the ancestors of the current snapshot
        let mut ancestors = HashSet::new();
        let mut next = metadata.current_snapshot_id;
        while let Some(id) = next {
            if !ancestors.insert(id) {
                break;
            }
            next = metadata.find_snapshot(id).and_then(|s| s.parent_id);
        }
        let rows = metadata
            .snapshot_log
            .iter()
            .map(|(id, at)| {
                vec![
                    timestamp_ms(*at),
                    Value::bigint(*id),
                    optional_bigint(metadata.find_snapshot(*id).and_then(|s| s.parent_id)),
                    Value::boolean(ancestors.contains(id)),
                ]
            })
            .collect();
        Ok(binding(
            vec![
                ("made_current_at", LogicalType::new(LogicalTypeId::TimestampMs)),
                ("snapshot_id", LogicalType::BIGINT),
                ("parent_id", LogicalType::BIGINT),
                ("is_current_ancestor", LogicalType::BOOLEAN),
            ],
            rows,
        ))
    }
}

pub struct Refs;

impl TableUdf for Refs {
    fn bind(&self, input: TableUdfBindInput) -> Result<TableUdfBinding> {
        check_not_catalog_table(&input)?;
        let (_, _, metadata) = resolve(&input)?;
        let mut refs = metadata.refs.clone();
        // a table with a current snapshot and no refs has `main` at it
        if refs.is_empty()
            && let Some(id) = metadata.current_snapshot_id
        {
            refs.push(crate::metadata::SnapshotRef {
                name: "main".to_string(),
                kind: "branch".to_string(),
                snapshot_id: id,
                max_ref_age_ms: None,
                min_snapshots_to_keep: None,
                max_snapshot_age_ms: None,
            });
        }
        let rows = refs
            .iter()
            .map(|r| {
                vec![
                    Value::varchar(&r.name),
                    Value::varchar(r.kind.to_uppercase()),
                    Value::bigint(r.snapshot_id),
                    optional_bigint(r.max_ref_age_ms),
                    optional_integer(r.min_snapshots_to_keep),
                    optional_bigint(r.max_snapshot_age_ms),
                ]
            })
            .collect();
        Ok(binding(
            vec![
                ("name", varchar()),
                ("type", varchar()),
                ("snapshot_id", LogicalType::BIGINT),
                ("max_reference_age_in_ms", LogicalType::BIGINT),
                ("min_snapshots_to_keep", LogicalType::INTEGER),
                ("max_snapshot_age_in_ms", LogicalType::BIGINT),
            ],
            rows,
        ))
    }
}

/// The source column of a partition field in `fields` (top level or nested), by field id.
fn source_field(fields: &[Field], id: i32) -> Option<&Field> {
    for field in fields {
        if field.id == id {
            return Some(field);
        }
        if let IcebergType::Struct(children) = &field.ty
            && let Some(found) = source_field(children, id)
        {
            return Some(found);
        }
    }
    None
}

pub struct PartitionSpecs;

impl TableUdf for PartitionSpecs {
    fn bind(&self, input: TableUdfBindInput) -> Result<TableUdfBinding> {
        check_not_catalog_table(&input)?;
        let (_, _, metadata) = resolve(&input)?;
        let schema = metadata.schema(metadata.current_schema_id)?;
        let mut specs: Vec<_> = metadata.specs.iter().collect();
        specs.sort_by_key(|spec| spec.spec_id);
        let mut rows = Vec::new();
        for spec in specs {
            for field in &spec.fields {
                rows.push(vec![
                    Value::integer(spec.spec_id),
                    Value::boolean(spec.spec_id == metadata.default_spec_id),
                    Value::bigint(i64::from(field.field_id)),
                    Value::varchar(&field.name),
                    Value::varchar(&field.transform),
                    Value::bigint(i64::from(field.source_id)),
                    source_field(&schema.fields, field.source_id)
                        .map_or_else(|| Value::null(varchar()), |f| Value::varchar(&f.name)),
                ]);
            }
        }
        Ok(binding(
            vec![
                ("spec_id", LogicalType::INTEGER),
                ("is_default", LogicalType::BOOLEAN),
                ("field_id", LogicalType::BIGINT),
                ("name", varchar()),
                ("transform", varchar()),
                ("source_id", LogicalType::BIGINT),
                ("source_column", varchar()),
            ],
            rows,
        ))
    }
}

// ---------------------------------------------------------------------------------------------------------------
// iceberg_metadata, iceberg_manifests, iceberg_files
// ---------------------------------------------------------------------------------------------------------------

pub struct Metadata;

impl TableUdf for Metadata {
    fn bind(&self, input: TableUdfBindInput) -> Result<TableUdfBinding> {
        check_not_catalog_table(&input)?;
        let (path, options, metadata) = resolve(&input)?;
        let (snapshot, _) = metadata.select_snapshot(&options.snapshot)?;
        let mut rows = Vec::new();
        if let Some(snapshot) = snapshot {
            for manifest in manifest::read_all(&path, &metadata, snapshot, &options)? {
                for entry in &manifest.entries {
                    let file = &entry.data_file;
                    rows.push(vec![
                        Value::varchar(&manifest.file.path),
                        Value::bigint(manifest.file.sequence_number),
                        Value::varchar(manifest::manifest_content_name(manifest.file.content)),
                        Value::varchar(manifest::status_name(entry.status)),
                        Value::varchar(manifest::content_name(file.content)),
                        Value::varchar(&file.file_path),
                        Value::varchar(&file.file_format),
                        Value::bigint(file.record_count),
                        Value::bigint(entry.data_sequence_number(&manifest.file)?),
                        Value::bigint(entry.file_sequence_number(&manifest.file)?),
                    ]);
                }
            }
        }
        Ok(binding(
            vec![
                ("manifest_path", varchar()),
                ("manifest_sequence_number", LogicalType::BIGINT),
                ("manifest_content", varchar()),
                ("status", varchar()),
                ("content", varchar()),
                ("file_path", varchar()),
                ("file_format", varchar()),
                ("record_count", LogicalType::BIGINT),
                ("data_sequence_number", LogicalType::BIGINT),
                ("file_sequence_number", LogicalType::BIGINT),
            ],
            rows,
        ))
    }
}

fn partition_summary_type() -> LogicalType {
    LogicalType::struct_type(vec![
        ("contains_null".to_string(), LogicalType::BOOLEAN),
        ("contains_nan".to_string(), LogicalType::BOOLEAN),
        ("lower_bound".to_string(), varchar()),
        ("upper_bound".to_string(), varchar()),
    ])
}

fn blob_of(value: Option<&Value>) -> Option<Vec<u8>> {
    match value?.data() {
        ValueData::Bytes(bytes) => Some(bytes.clone()),
        _ => None,
    }
}

pub struct Manifests;

impl TableUdf for Manifests {
    fn bind(&self, input: TableUdfBindInput) -> Result<TableUdfBinding> {
        check_not_catalog_table(&input)?;
        let (path, options, metadata) = resolve(&input)?;
        let (snapshot, schema_id) = metadata.select_snapshot(&options.snapshot)?;
        let mut rows = Vec::new();
        if let Some(snapshot) = snapshot {
            let schema = metadata.schema(schema_id)?;
            for file in manifest::read_manifest_list(&path, &metadata, snapshot, &options)? {
                let spec = metadata.spec(file.spec_id).ok_or_else(|| {
                    invalid_input(format!(
                        "Manifest {} references 'partition_spec_id' {} which doesn't exist",
                        file.path, file.spec_id
                    ))
                })?;
                let mut summaries = Vec::new();
                if let ValueData::List(items) = file.partitions.data() {
                    for (summary, spec_field) in items.iter().zip(&spec.fields) {
                        let (mut lower, mut upper) = (Value::null(varchar()), Value::null(varchar()));
                        if let Some(source) = source_field(&schema.fields, spec_field.source_id) {
                            let ty =
                                bounds::transform_serialized_type(&spec_field.transform, &logical_type(&source.ty)?);
                            let text = |bytes: Option<Vec<u8>>| match bytes {
                                Some(bytes) => Value::varchar(bounds::partition_value_text(
                                    &spec_field.transform,
                                    &bounds::deserialize(&bytes, &ty),
                                )),
                                None => Value::null(varchar()),
                            };
                            lower = text(blob_of(field(summary, "lower_bound")));
                            upper = text(blob_of(field(summary, "upper_bound")));
                        }
                        let boolean = |name: &str| match field(summary, name).map(Value::data) {
                            Some(ValueData::Bool(b)) => Value::boolean(*b),
                            _ => Value::null(LogicalType::BOOLEAN),
                        };
                        summaries.push(Value::struct_value(vec![
                            ("contains_null".to_string(), boolean("contains_null")),
                            ("contains_nan".to_string(), boolean("contains_nan")),
                            ("lower_bound".to_string(), lower),
                            ("upper_bound".to_string(), upper),
                        ]));
                    }
                }
                let is_data = file.content == manifest::CONTENT_DATA;
                let count = |count: Option<i64>, matches: bool| {
                    if matches {
                        optional_integer(count)
                    } else {
                        Value::integer(0)
                    }
                };
                rows.push(vec![
                    Value::integer(file.content),
                    Value::varchar(&file.path),
                    Value::bigint(file.length),
                    Value::integer(file.spec_id),
                    Value::bigint(file.added_snapshot_id),
                    count(file.added_files, is_data),
                    count(file.existing_files, is_data),
                    count(file.deleted_files, is_data),
                    count(file.added_files, !is_data),
                    count(file.existing_files, !is_data),
                    count(file.deleted_files, !is_data),
                    Value::list(partition_summary_type(), summaries)?,
                ]);
            }
        }
        Ok(binding(
            vec![
                ("content", LogicalType::INTEGER),
                ("path", varchar()),
                ("length", LogicalType::BIGINT),
                ("partition_spec_id", LogicalType::INTEGER),
                ("added_snapshot_id", LogicalType::BIGINT),
                ("added_data_files_count", LogicalType::INTEGER),
                ("existing_data_files_count", LogicalType::INTEGER),
                ("deleted_data_files_count", LogicalType::INTEGER),
                ("added_delete_files_count", LogicalType::INTEGER),
                ("existing_delete_files_count", LogicalType::INTEGER),
                ("deleted_delete_files_count", LogicalType::INTEGER),
                ("partition_summaries", LogicalType::list(partition_summary_type())),
            ],
            rows,
        ))
    }
}

/// A partition field of `iceberg_files`: all fields of all specs (`GetPartitionFields`).
struct FilesPartitionField {
    name: String,
    ty: LogicalType,
    field_id: i32,
    transform: String,
}

fn files_partition_fields(metadata: &TableMetadata) -> Result<Vec<FilesPartitionField>> {
    let schema = metadata.schema(metadata.current_schema_id)?;
    let mut specs: Vec<_> = metadata.specs.iter().collect();
    specs.sort_by_key(|spec| std::cmp::Reverse(spec.spec_id));
    let mut fields: BTreeMap<i32, FilesPartitionField> = BTreeMap::new();
    for spec in specs {
        for spec_field in &spec.fields {
            let Some(source) = source_field(&schema.fields, spec_field.source_id) else {
                continue;
            };
            let ty = bounds::transform_result_type(&spec_field.transform, &logical_type(&source.ty)?);
            match fields.get_mut(&spec_field.field_id) {
                None => {
                    fields.insert(
                        spec_field.field_id,
                        FilesPartitionField {
                            name: spec_field.name.clone(),
                            ty,
                            field_id: spec_field.field_id,
                            transform: spec_field.transform.clone(),
                        },
                    );
                }
                Some(existing) if existing.transform == "void" && spec_field.transform != "void" => {
                    existing.ty = ty;
                    existing.transform = spec_field.transform.clone();
                }
                Some(_) => {}
            }
        }
    }
    let mut names: HashSet<String> = HashSet::new();
    let mut result = Vec::new();
    for (_, mut field) in fields {
        if !names.insert(field.name.to_lowercase()) {
            field.name = format!("{}_{}", field.name, field.field_id);
            names.insert(field.name.to_lowercase());
        }
        result.push(field);
    }
    Ok(result)
}

/// A primitive column of `readable_metrics`, named by its path.
struct MetricsField {
    name: String,
    id: i32,
    ty: LogicalType,
}

fn metrics_fields(name: &str, id: i32, ty: &IcebergType, prefix: &str, out: &mut Vec<MetricsField>) -> Result<()> {
    let name = if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}.{name}")
    };
    match ty {
        IcebergType::Struct(fields) => {
            for f in fields {
                metrics_fields(&f.name, f.id, &f.ty, &name, out)?;
            }
        }
        IcebergType::List {
            element_id, element, ..
        } => metrics_fields("element", *element_id, element, &name, out)?,
        IcebergType::Map {
            key_id,
            key,
            value_id,
            value,
            ..
        } => {
            metrics_fields("key", *key_id, key, &name, out)?;
            metrics_fields("value", *value_id, value, &name, out)?;
        }
        IcebergType::Variant => {}
        IcebergType::Primitive(_) => out.push(MetricsField {
            name,
            id,
            ty: logical_type(ty)?,
        }),
    }
    Ok(())
}

/// The value of field id `id` of a map of the manifest (an Avro array of key/value records).
fn map_entry(map: &Value, id: i32) -> Option<Value> {
    let ValueData::List(entries) = map.data() else {
        return None;
    };
    entries
        .iter()
        .find(|entry| int_of(field(entry, "key")) == Some(i64::from(id)))
        .and_then(|entry| field(entry, "value").cloned())
}

/// A map of the manifest as MAP(INTEGER, `value_type`), sorted by field id.
fn field_id_map(map: &Value, value_type: &LogicalType) -> Result<Value> {
    let ValueData::List(entries) = map.data() else {
        return Ok(Value::null(LogicalType::map(LogicalType::INTEGER, value_type.clone())));
    };
    let mut sorted: BTreeMap<i64, Value> = BTreeMap::new();
    for entry in entries {
        if let Some(key) = int_of(field(entry, "key")) {
            let value = field(entry, "value")
                .cloned()
                .unwrap_or_else(|| Value::null(value_type.clone()));
            let value = if value.logical_type() == value_type || value.is_null() {
                if value.is_null() {
                    Value::null(value_type.clone())
                } else {
                    value
                }
            } else {
                pintaildb_core::function::cast::cast_value(&value, value_type)?
            };
            sorted.insert(key, value);
        }
    }
    if sorted.is_empty() {
        return Ok(Value::null(LogicalType::map(LogicalType::INTEGER, value_type.clone())));
    }
    map_value(
        LogicalType::INTEGER,
        value_type.clone(),
        sorted.into_iter().map(|(k, v)| (Value::integer(k as i32), v)).collect(),
    )
}

fn list_of(value: &Value, item: &LogicalType) -> Result<Value> {
    match value.data() {
        ValueData::List(items) if !items.is_empty() => Value::list(
            item.clone(),
            items
                .iter()
                .map(|v| {
                    if v.logical_type() == item {
                        Ok(v.clone())
                    } else {
                        pintaildb_core::function::cast::cast_value(v, item)
                    }
                })
                .collect::<Result<_>>()?,
        ),
        _ => Ok(Value::null(LogicalType::list(item.clone()))),
    }
}

fn metrics_type(ty: &LogicalType) -> LogicalType {
    LogicalType::struct_type(vec![
        ("column_size".to_string(), LogicalType::BIGINT),
        ("value_count".to_string(), LogicalType::BIGINT),
        ("null_value_count".to_string(), LogicalType::BIGINT),
        ("nan_value_count".to_string(), LogicalType::BIGINT),
        ("lower_bound".to_string(), ty.clone()),
        ("upper_bound".to_string(), ty.clone()),
    ])
}

pub struct Files;

impl TableUdf for Files {
    fn bind(&self, input: TableUdfBindInput) -> Result<TableUdfBinding> {
        check_not_catalog_table(&input)?;
        let (path, options, metadata) = resolve(&input)?;
        let (snapshot, schema_id) = metadata.select_snapshot(&options.snapshot)?;
        let partition_fields = files_partition_fields(&metadata)?;
        let schema = metadata.schema(schema_id)?;
        let mut metrics = Vec::new();
        for f in &schema.fields {
            metrics_fields(&f.name, f.id, &f.ty, "", &mut metrics)?;
        }
        let partition_type = LogicalType::struct_type(
            partition_fields
                .iter()
                .map(|f| (f.name.clone(), f.ty.clone()))
                .collect(),
        );
        let readable_type =
            LogicalType::struct_type(metrics.iter().map(|m| (m.name.clone(), metrics_type(&m.ty))).collect());
        let count_map = LogicalType::map(LogicalType::INTEGER, LogicalType::BIGINT);
        let bounds_map = LogicalType::map(LogicalType::INTEGER, LogicalType::BLOB);
        let mut rows = Vec::new();
        if let Some(snapshot) = snapshot {
            for manifest in manifest::read_all(&path, &metadata, snapshot, &options)? {
                // a data file without a first row id inherits the next of its manifest
                let mut next_row_id = manifest.file.first_row_id;
                for entry in &manifest.entries {
                    let file = &entry.data_file;
                    let first_row_id = if file.content == manifest::DATA_FILE {
                        match (file.first_row_id, next_row_id) {
                            (Some(id), _) => Some(id),
                            (None, Some(next)) => {
                                if entry.status != STATUS_DELETED {
                                    next_row_id = Some(next + file.record_count);
                                }
                                Some(next)
                            }
                            (None, None) => None,
                        }
                    } else {
                        None
                    };
                    if entry.status == STATUS_DELETED {
                        continue;
                    }
                    let mut row = vec![
                        Value::integer(file.content),
                        Value::varchar(&file.file_path),
                        Value::varchar(&file.file_format),
                        Value::integer(manifest.file.spec_id),
                    ];
                    if !partition_fields.is_empty() {
                        let mut children = Vec::new();
                        for pf in &partition_fields {
                            // the partition struct of the manifest names its fields; find the one of this field id
                            let value = partition_value(&file.partition, pf, &metadata, manifest.file.spec_id);
                            let value = match value {
                                Some(v) if !v.is_null() => {
                                    if v.logical_type() == &pf.ty {
                                        v
                                    } else if pf.ty.id() == LogicalTypeId::Date
                                        && let ValueData::Int32(days) = v.data()
                                    {
                                        Value::date(pintaildb_common::types::Date(*days))
                                    } else {
                                        pintaildb_core::function::cast::cast_value(&v, &pf.ty)?
                                    }
                                }
                                _ => Value::null(pf.ty.clone()),
                            };
                            children.push((pf.name.clone(), value));
                        }
                        row.push(Value::struct_value(children));
                    }
                    let mut readable = Vec::new();
                    for m in &metrics {
                        let metric = |map: &Value| optional_bigint(map_entry(map, m.id).and_then(|v| int_of(Some(&v))));
                        let bound = |map: &Value| match map_entry(map, m.id).and_then(|v| blob_of(Some(&v))) {
                            Some(bytes) => bounds::deserialize(&bytes, &m.ty),
                            None => Value::null(m.ty.clone()),
                        };
                        readable.push((
                            m.name.clone(),
                            Value::struct_value(vec![
                                ("column_size".to_string(), metric(&file.column_sizes)),
                                ("value_count".to_string(), metric(&file.value_counts)),
                                ("null_value_count".to_string(), metric(&file.null_value_counts)),
                                ("nan_value_count".to_string(), metric(&file.nan_value_counts)),
                                ("lower_bound".to_string(), bound(&file.lower_bounds)),
                                ("upper_bound".to_string(), bound(&file.upper_bounds)),
                            ]),
                        ));
                    }
                    row.extend([
                        Value::bigint(file.record_count),
                        Value::bigint(file.file_size_in_bytes),
                        field_id_map(&file.column_sizes, &LogicalType::BIGINT)?,
                        field_id_map(&file.value_counts, &LogicalType::BIGINT)?,
                        field_id_map(&file.null_value_counts, &LogicalType::BIGINT)?,
                        field_id_map(&file.nan_value_counts, &LogicalType::BIGINT)?,
                        field_id_map(&file.lower_bounds, &LogicalType::BLOB)?,
                        field_id_map(&file.upper_bounds, &LogicalType::BLOB)?,
                        Value::null(LogicalType::BLOB),
                        list_of(&file.split_offsets, &LogicalType::BIGINT)?,
                        if file.equality_ids.is_empty() {
                            Value::null(LogicalType::list(LogicalType::INTEGER))
                        } else {
                            Value::list(
                                LogicalType::INTEGER,
                                file.equality_ids.iter().map(|id| Value::integer(*id)).collect(),
                            )?
                        },
                        optional_integer(file.sort_order_id),
                        optional_bigint(first_row_id),
                        file.referenced_data_file
                            .as_ref()
                            .map_or_else(|| Value::null(varchar()), Value::varchar),
                        optional_bigint(file.content_offset),
                        optional_bigint(file.content_size_in_bytes),
                        if readable.is_empty() {
                            Value::null(readable_type.clone())
                        } else {
                            Value::struct_value(readable)
                        },
                    ]);
                    rows.push(row);
                }
            }
        }
        let mut columns = vec![
            ("content", LogicalType::INTEGER),
            ("file_path", varchar()),
            ("file_format", varchar()),
            ("spec_id", LogicalType::INTEGER),
        ];
        if !partition_fields.is_empty() {
            columns.push(("partition", partition_type));
        }
        columns.extend([
            ("record_count", LogicalType::BIGINT),
            ("file_size_in_bytes", LogicalType::BIGINT),
            ("column_sizes", count_map.clone()),
            ("value_counts", count_map.clone()),
            ("null_value_counts", count_map.clone()),
            ("nan_value_counts", count_map),
            ("lower_bounds", bounds_map.clone()),
            ("upper_bounds", bounds_map),
            ("key_metadata", LogicalType::BLOB),
            ("split_offsets", LogicalType::list(LogicalType::BIGINT)),
            ("equality_ids", LogicalType::list(LogicalType::INTEGER)),
            ("sort_order_id", LogicalType::INTEGER),
            ("first_row_id", LogicalType::BIGINT),
            ("referenced_data_file", varchar()),
            ("content_offset", LogicalType::BIGINT),
            ("content_size_in_bytes", LogicalType::BIGINT),
            ("readable_metrics", readable_type),
        ]);
        Ok(binding(columns, rows))
    }
}

/// The value of partition field `pf` in the `partition` struct of a file of spec `spec_id`: the struct has the
/// fields of that spec, in its order.
fn partition_value(
    partition: &Value,
    pf: &FilesPartitionField,
    metadata: &TableMetadata,
    spec_id: i32,
) -> Option<Value> {
    let ValueData::Struct(values) = partition.data() else {
        return None;
    };
    let spec = metadata.spec(spec_id)?;
    let at = spec.fields.iter().position(|f| f.field_id == pf.field_id)?;
    values.get(at).cloned()
}
