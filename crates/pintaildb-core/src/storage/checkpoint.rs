//! Ported from cpp-baseline/src/storage/checkpoint_manager.cpp, checkpoint/table_data_reader.cpp and
//! table/row_group.cpp @ rust-port-baseline.
//!
//! Reads what the last checkpoint left: the catalog and, per table, where its row groups are.
//! A serialized object can't be skipped, so what is not ported (indexes and so on) stops the whole
//! load with an error instead of going missing silently.

use super::block_manager::{DatabaseHeader, INVALID_BLOCK, corrupt};
use super::buffer_manager::BufferManager;
use super::metadata::{MetaBlockPointer, MetadataChains};
use super::serialization::convert;
use super::serialization::generated::{self as g, enums::catalog_type};
use super::serialization::{not_ported, read_type_expression};
use super::statistics::{BaseStatistics, read_column_statistics, skip_table_sample};
use crate::catalog::{UsedType, schema_key};
use pintaildb_common::serializer::{BinaryDeserializer, Deserialize};
use pintaildb_common::types::LogicalType;
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_parser::ast;

/// `StorageVersion::V2_0_0`. Older files have a smaller number here.
pub(super) const STORAGE_VERSION_V2_0_0: u64 = 69;

pub(super) fn is_before_v2(header: &DatabaseHeader) -> bool {
    header.storage_compatibility < STORAGE_VERSION_V2_0_0
}

/// For what a file holds of its catalog, in its checkpoints and logs.
pub(super) fn catalog_deserializer(data: &[u8], before_v2: bool) -> BinaryDeserializer<'_> {
    BinaryDeserializer::new(data)
        .with_type_expressions(read_type_expression)
        .from_before_v2(before_v2)
}

fn not_ported_entry(_entry_type: u64) -> Error {
    not_ported("this kind of catalog entry")
}

/// A stored column of a table in a file.
#[derive(Debug, Clone)]
pub struct StoredColumn {
    pub name: String,
    pub ty: LogicalType,
}

/// `RowGroupPointer`.
#[derive(Debug, Clone)]
pub struct RowGroupPointer {
    pub row_start: u64,
    pub tuple_count: u64,
    pub data_pointers: Vec<MetaBlockPointer>,
    pub deletes_pointers: Vec<MetaBlockPointer>,
    /// `has_per_column_metadata_blocks`: it says which metadata blocks each column takes, which a checkpoint
    /// needs to keep the columns of it that stay the same
    pub per_column: bool,
    /// `per_column_metadata_blocks`, by column: what a debug build checks against the columns
    pub column_blocks: Vec<(u64, Vec<u64>)>,
}

impl Deserialize for RowGroupPointer {
    fn read_value(d: &mut BinaryDeserializer<'_>) -> Result<Self> {
        d.read_object_value(|d| {
            let mut result = Self {
                row_start: d.read_property(100, "row_start")?,
                tuple_count: d.read_property(101, "tuple_count")?,
                data_pointers: d.read_property(102, "data_pointers")?,
                deletes_pointers: d.read_property(103, "delete_pointers")?,
                per_column: false,
                column_blocks: Vec::new(),
            };
            d.read_optional_property::<bool>(104, "has_metadata_blocks")?;
            d.read_property_with_default::<Vec<u64>>(105, "extra_metadata_blocks")?;
            result.per_column = d.read_optional_property::<bool>(106, "has_per_column_metadata_blocks")? == Some(true);
            // which metadata blocks each column takes, packed (`PerColumnMetadataBlock`): the top bit marks a column
            for packed in d.read_property_with_default::<Vec<u64>>(107, "per_column_metadata_blocks")? {
                let index = packed & !(1 << 63);
                match result.column_blocks.last_mut() {
                    _ if packed >> 63 == 1 => result.column_blocks.push((index, Vec::new())),
                    Some((_, blocks)) => blocks.push(index),
                    None => return Err(corrupt("per_column_metadata_blocks starts without a column")),
                }
            }
            Ok(result)
        })
    }
}

/// A table in a file (`BoundCreateTableInfo` with its `PersistentTableData`).
#[derive(Debug, Clone)]
pub struct StoredTable {
    pub schema: String,
    pub name: String,
    /// What a statement that creates the table would say, generated columns included.
    pub definition: ast::CreateTableInfo,
    /// The columns with data.
    pub columns: Vec<StoredColumn>,
    pub total_rows: u64,
    pub row_groups: Vec<RowGroupPointer>,
    /// What the last checkpoint knew of each column.
    pub column_statistics: Vec<Option<BaseStatistics>>,
    /// The id of the next row, past the gaps that a vacuum leaves.
    pub next_row_id: u64,
    /// Where its statistics and row groups are (`base_table_pointer`), and the metadata sub-blocks they take
    /// (`read_metadata_pointers`).
    pub table_pointer: MetaBlockPointer,
    pub table_blocks: Vec<u64>,
    /// The rows left out of `row_groups` because they can't be read ([`super::damaged`]).
    pub skipped_rows: Vec<super::damaged::SkippedRows>,
    /// Where the ART of each index is, for what reads one.
    pub indexes: Vec<g::IndexStorageInfo>,
    /// What `COMMENT ON TABLE` and `COMMENT ON COLUMN` said, the columns by name.
    pub comment: Option<String>,
    pub column_comments: Vec<(String, String)>,
    /// The user types it depends on, by name and the path of their schema (the TYPE entries of its `dependencies`).
    pub type_dependencies: Vec<(String, Vec<String>)>,
    /// The names of the types that it may use, of which an older file did not say whose they are.
    pub unclear_types: Vec<String>,
}

/// `CreateSequenceInfo`, which is what C++ checkpoints of a sequence.
#[derive(Debug, Clone)]
pub struct StoredSequence {
    pub usage_count: u64,
    pub counter: i64,
    pub last_value: Option<i64>,
    pub increment: i64,
    pub min_value: i64,
    pub max_value: i64,
    pub cycle: bool,
}

/// An entry of the catalog of a file.
#[derive(Debug, Clone)]
pub enum StoredEntry {
    /// the schemas from the outermost down to it
    Schema(Vec<String>),
    Table(Box<StoredTable>),
    View {
        schema: String,
        name: String,
        query: Box<ast::SelectStatement>,
        aliases: Vec<String>,
        comment: Option<String>,
        column_comments: Vec<(String, String)>,
        secure: bool,
        /// the columns of its query, if the file says them
        columns: Option<crate::catalog::ViewColumns>,
    },
    Macro {
        schema: String,
        name: String,
        table_macro: bool,
        macros: Vec<ast::MacroFunction>,
        comment: Option<String>,
    },
    Sequence {
        schema: String,
        name: String,
        data: StoredSequence,
        comment: Option<String>,
    },
    Type {
        schema: String,
        name: String,
        ty: LogicalType,
        comment: Option<String>,
        /// the user types it was made of, where the file lists any
        uses: Option<Vec<UsedType>>,
    },
    /// With what `COMMENT ON INDEX` said, and its tree where a log has it.
    Index(
        Box<ast::CreateInfo>,
        Option<String>,
        Option<Box<super::index_data::SavedTree>>,
    ),
    Trigger {
        schema: String,
        trigger: Box<crate::catalog::TriggerCatalogEntry>,
    },
}

impl StoredEntry {
    /// Where it goes when a file is loaded, entries of the same place in the order of the file. The defaults, checks,
    /// generated columns and index keys of a table are bound then, and can use the types, sequences and macros of any
    /// schema, which themselves are only read.
    pub fn load_order(&self) -> u8 {
        match self {
            Self::Schema(_) => 0,
            Self::Type { .. } => 1,
            Self::Sequence { .. } => 2,
            Self::Macro { .. } => 3,
            Self::Table(_) | Self::View { .. } | Self::Index(..) | Self::Trigger { .. } => 4,
        }
    }
}

/// The catalog of a file.
#[derive(Debug, Clone, Default)]
pub struct StoredCatalog {
    pub entries: Vec<StoredEntry>,
}

/// The schema of an entry. Files from v2.0.0 on can have a path in place of `schema`.
fn schema_of(info: &g::CreateInfo) -> Result<String> {
    match info.qualified_name.as_ref().map_or(&[][..], |name| &name.path) {
        [] => Ok(info.schema.clone()),
        [_, schema, _] => Ok(schema.clone()),
        // [catalog, schema path..., name] of an entry in a nested schema
        [_, path @ .., _] if !path.is_empty() => Ok(crate::catalog::schema_key(path)),
        _ => Err(corrupt("an entry has no schema")),
    }
}

/// `CreateTableInfo::Deserialize`: what it says of a table.
pub(super) fn table_definition(
    schema: &str,
    stored: g::CreateTableInfo,
) -> Result<(ast::CreateTableInfo, Vec<StoredColumn>)> {
    if stored.query.is_some() {
        return Err(not_ported("CREATE TABLE AS queries"));
    }
    if !stored.partition_keys.is_empty() {
        return Err(not_ported("partition keys"));
    }
    if !stored.sort_keys.is_empty() {
        return Err(not_ported("sort keys"));
    }
    if !stored.options.is_empty() {
        return Err(not_ported("table options"));
    }
    let mut columns = Vec::with_capacity(stored.columns.columns.len());
    let mut physical = Vec::new();
    for column in stored.columns.columns {
        let (definition, stored) = convert::column(column)?;
        columns.push(definition);
        physical.extend(stored.map(|(name, ty)| StoredColumn { name, ty }));
    }
    let mut constraints = Vec::with_capacity(stored.constraints.len());
    for constraint in stored.constraints {
        let constraint = constraint.ok_or_else(|| corrupt("a constraint is missing"))?;
        constraints.extend(convert::constraint(*constraint)?);
    }
    let definition = ast::CreateTableInfo {
        name: ast::QualifiedName {
            qualification: vec![schema.to_string()],
            name: stored.table,
        },
        on_conflict: ast::OnCreateConflict::Error,
        temporary: false,
        columns,
        constraints,
        query: None,
        partition_keys: Vec::new(),
        sort_keys: Vec::new(),
        options: Vec::new(),
    };
    Ok((definition, physical))
}

/// `TableDataReader::ReadTableData` and the row group pointers after it.
#[allow(clippy::type_complexity, reason = "the pointers, the statistics and the row counts")]
fn read_row_groups(
    buffer: &BufferManager,
    chains: &mut MetadataChains,
    pointer: MetaBlockPointer,
    columns: &[StoredColumn],
) -> Result<(Vec<RowGroupPointer>, Vec<Option<BaseStatistics>>, Vec<u64>)> {
    let mut d = BinaryDeserializer::new(chains.at(buffer, pointer)?);
    let statistics = d.read_object_value(|d| {
        let mut column = columns.iter();
        let statistics = d.read_list(100, "column_stats", |d| {
            let column = column
                .next()
                .ok_or_else(|| corrupt("a table has more statistics than columns"))?;
            read_column_statistics(d, &column.ty)
        })?;
        if d.has_property(101)? {
            d.read_object_field(101, "table_sample", skip_table_sample)?;
        }
        Ok(statistics)
    })?;
    let count = u64::from_le_bytes(d.read_raw(8)?.try_into().expect("8 bytes"));
    let row_groups = (0..count)
        .map(|_| RowGroupPointer::read_value(&mut d))
        .collect::<Result<_>>()?;
    let read = d.position();
    Ok((row_groups, statistics, chains.sub_blocks(buffer, pointer, read)))
}

/// `CheckpointReader::LoadCheckpoint`.
pub fn read_catalog(buffer: &BufferManager) -> Result<StoredCatalog> {
    let mut catalog = StoredCatalog::default();
    let root = MetaBlockPointer::new(buffer.block_manager().header().meta_block, 0);
    if !root.is_valid() {
        return Ok(catalog);
    }
    let mut chains = MetadataChains::default();
    // the tables need `chains` for more of the file, so the entries are taken first
    let root_bytes = chains.at(buffer, root)?.to_vec();
    let before_v2 = is_before_v2(&buffer.block_manager().header());
    for entry in read_entries(&root_bytes, before_v2)? {
        catalog.entries.push(match entry {
            Pending::Done(entry) => entry,
            Pending::Table(mut table, pointer) => {
                // (what can't be read from the disk, or has a wrong checksum, is an error in any case)
                chains.at(buffer, pointer)?;
                let read = read_row_groups(buffer, &mut chains, pointer, &table.columns);
                // Versions up to 0.4.4 kept, on a checkpoint, the list of a table without rows as it was when an ALTER had
                // changed its columns, and what the list says of those before can't be read. Without rows, there is
                // nothing in it that is needed: the next checkpoint writes another.
                let of_other_columns = match &read {
                    Ok((groups, statistics, _)) => groups.is_empty() && statistics.len() != table.columns.len(),
                    Err(_) => true,
                };
                if table.total_rows > 0 || !of_other_columns {
                    (table.row_groups, table.column_statistics, table.table_blocks) = read?;
                    table.table_pointer = pointer;
                }
                StoredEntry::Table(table)
            }
        });
    }
    Ok(catalog)
}

/// An entry of the root, which for a table says where to go on reading.
enum Pending {
    Done(StoredEntry),
    Table(Box<StoredTable>, MetaBlockPointer),
}

/// The entries of the root.
fn read_entries(root: &[u8], before_v2: bool) -> Result<Vec<Pending>> {
    let mut d = catalog_deserializer(root, before_v2);
    d.read_object_value(|d| d.read_list(100, "catalog_entries", |d| d.read_object_value(|d| read_entry(d, true))))
}

/// Fails where the catalog that a checkpoint is about to write could not be read again. The header still names the last
/// one then, which the file goes on having.
pub(super) fn check_catalog(root: &[u8], before_v2: bool) -> Result<()> {
    let mut d = catalog_deserializer(root, before_v2);
    // each entry goes as soon as it was read: together they take many times the bytes of the catalog
    d.read_object_value(|d| {
        d.read_list(100, "catalog_entries", |d| {
            d.read_object_value(|d| read_entry(d, false).map(drop))
        })
    })
    .map(|_: Vec<()>| ())
}

/// `CheckpointReader::ReadEntry`.
fn read_entry(d: &mut BinaryDeserializer<'_>, stand_ins: bool) -> Result<Pending> {
    let entry_type: u64 = d.read_property(99, "type")?;
    if ![
        catalog_type::SCHEMA_ENTRY,
        catalog_type::TABLE_ENTRY,
        catalog_type::VIEW_ENTRY,
        catalog_type::SEQUENCE_ENTRY,
        catalog_type::TYPE_ENTRY,
        catalog_type::INDEX_ENTRY,
        catalog_type::MACRO_ENTRY,
        catalog_type::TABLE_MACRO_ENTRY,
        catalog_type::TRIGGER_ENTRY,
    ]
    .contains(&entry_type)
    {
        return Err(not_ported_entry(entry_type));
    }
    let info: Option<Box<g::CreateInfo>> = d.read_property(100, "info")?;
    let info = *info.ok_or_else(|| {
        let name = if entry_type == catalog_type::SCHEMA_ENTRY {
            "schema"
        } else {
            "catalog"
        };
        Error::new(
            ErrorKind::DataCorruption,
            format!("corrupt database file - {name} entry without create info"),
        )
    })?;
    if info.type_ != entry_type {
        return Err(corrupt("catalog entry type mismatch"));
    }
    let is_index = matches!(info.kind, g::CreateInfoKind::CreateIndexInfo(_));
    let converted = convert_entry(info, stand_ins)?;
    if is_index {
        // where the ART is in files from before there were `index_storage_infos`
        d.read_optional_property::<g::BlockPointer>(101, "root_block_pointer")?;
    }
    match converted {
        Converted::Entry(entry) => Ok(Pending::Done(entry)),
        Converted::Table(mut table) => {
            let pointer = d.read_property(101, "table_pointer")?;
            table.total_rows = d.read_property(102, "total_rows")?;
            // the ART of each index, which only lookups and writes need: C++ doesn't read them at
            // load either, and the rows are all that `pintail` keeps keys unique from
            d.read_property_with_default::<Vec<g::BlockPointer>>(103, "index_pointers")?;
            table.indexes = d.read_property_with_default(104, "index_storage_infos")?;
            table.next_row_id = d
                .read_optional_property(105, "next_row_id")?
                .unwrap_or(table.total_rows);
            Ok(Pending::Table(table, pointer))
        }
    }
}

/// An entry of a checkpoint or a log. Where the rows of a table are is for the caller to find out.
pub(super) enum Converted {
    Entry(StoredEntry),
    Table(Box<StoredTable>),
}

/// What says that `entry` lost its set operation, and what to do about it.
fn lost_sides(kind: &str, name: &str) -> String {
    format!(
        "The text of {kind} \"{name}\" is lost: PintailDB 0.2.3 or earlier saved it without the queries of its UNION, \
         INTERSECT or EXCEPT. Create it again with CREATE OR REPLACE, or drop it."
    )
}

/// What a `CreateInfo` says, in the terms of the engine. With `stand_ins`, a view or macro whose set operation lost its
/// sides ([`convert::has_no_sides`]) is one that says so when it is used, so that the rest of the file can be read.
pub(super) fn convert_entry(info: g::CreateInfo, stand_ins: bool) -> Result<Converted> {
    let entry_type = info.type_;
    let comment = info.comment.clone();
    // `CreateInfo::comment`, a VARCHAR or NULL
    let text = |value: Option<pintaildb_common::value::Value>| -> Result<Option<String>> {
        value.filter(|v| !v.is_null()).map(|v| v.try_to_string()).transpose()
    };
    let entry_comment = text(comment.clone())?;
    // the path of a schema is its name and an empty name for the entry (`SchemaCatalogEntry::GetInfo`)
    if let g::CreateInfoKind::CreateSchemaInfo(stored) = &info.kind {
        if !stored.options.is_empty() {
            return Err(not_ported("schema options"));
        }
        let path = info.qualified_name.map(|name| name.path).unwrap_or_default();
        return match path.as_slice() {
            [] => Ok(Converted::Entry(StoredEntry::Schema(vec![info.schema]))),
            [name] | [name, _] => Ok(Converted::Entry(StoredEntry::Schema(vec![name.clone()]))),
            // `CheckpointReader::ReadSchema`: [catalog, schema path..., ""] of a nested one
            [_, schemas @ .., _] => Ok(Converted::Entry(StoredEntry::Schema(schemas.to_vec()))),
        };
    }
    let schema = schema_of(&info)?;
    let type_dependencies: Vec<(String, Vec<String>)> = info
        .dependencies
        .iter()
        .flat_map(|list| list.set.iter())
        .filter(|dependency| dependency.entry.type_ == g::enums::catalog_type::TYPE_ENTRY)
        .map(|dependency| {
            let entry = &dependency.entry;
            // before v2.0.0 there is only the name of the schema. Older versions always wrote the one of the table, whatever
            // the type's was: one that is another is the type's
            let other = !entry.schema.is_empty() && schema_key(&[&entry.schema]) != schema_key(&[&schema]);
            let path = if entry.schema_path.is_empty() && other {
                vec![entry.schema.clone()]
            } else {
                entry.schema_path.clone()
            };
            (entry.name.clone(), path)
        })
        .collect();
    // (a type of a version before v2.0.0 names the schema. That of a table was not always the right one)
    let uses = info.dependencies.iter().flat_map(|list| list.set.iter());
    let uses = uses.filter(|dependency| dependency.entry.type_ == g::enums::catalog_type::TYPE_ENTRY);
    let uses: Vec<UsedType> = uses
        .map(|dependency| match dependency.entry.schema_path.as_slice() {
            [] => UsedType::named(&dependency.entry.schema, &dependency.entry.name),
            path => UsedType::named(&schema_key(path), &dependency.entry.name),
        })
        .collect();
    let uses = (!uses.is_empty()).then_some(uses);
    let unclear = info
        .tags
        .iter()
        .filter_map(|(tag, _)| tag.strip_prefix(super::writer::UNCLEAR_TYPE_TAG));
    let unclear_types: Vec<String> = unclear.map(str::to_string).collect();
    Ok(Converted::Entry(match info.kind {
        g::CreateInfoKind::CreateSchemaInfo(_) => unreachable!("returned above"),
        g::CreateInfoKind::CreateTableInfo(stored) => {
            let name = stored.table.clone();
            let mut column_comments = Vec::new();
            for column in &stored.columns.columns {
                if let Some(comment) = text(column.comment.clone())? {
                    column_comments.push((column.name.clone(), comment));
                }
            }
            let (definition, columns) = table_definition(&schema, stored)?;
            return Ok(Converted::Table(Box::new(StoredTable {
                schema,
                name,
                definition,
                columns,
                total_rows: 0,
                row_groups: Vec::new(),
                column_statistics: Vec::new(),
                next_row_id: 0,
                table_pointer: MetaBlockPointer::new(INVALID_BLOCK, 0),
                table_blocks: Vec::new(),
                skipped_rows: Vec::new(),
                indexes: Vec::new(),
                comment: entry_comment,
                column_comments,
                type_dependencies,
                unclear_types,
            })));
        }
        g::CreateInfoKind::CreateIndexInfo(stored) => {
            let comment = comment.filter(|value| !value.is_null());
            let comment = comment.map(|value| value.try_to_string()).transpose()?;
            StoredEntry::Index(Box::new(convert::create_index(&schema, stored)?), comment, None)
        }
        g::CreateInfoKind::CreateViewInfo(stored) => {
            // (versions before v0.10 stored the names as the aliases)
            let names = match stored.names.is_empty() {
                true => stored.aliases.clone(),
                false => stored.names,
            };
            // `CreateViewInfo`: by name, or (before v1.5.0) in the order of the names. The names are those of the query;
            // here a comment has the name that the view shows (`ViewCatalogEntry::ResolveColumnName`)
            let shown = |at: usize| stored.aliases.get(at).unwrap_or(&names[at]).clone();
            let mut column_comments = Vec::new();
            for (name, comment) in stored.column_comments_map {
                if let Some(comment) = text(Some(comment))? {
                    let at = names.iter().position(|n| n.eq_ignore_ascii_case(&name));
                    column_comments.push((at.map_or(name, shown), comment));
                }
            }
            for (at, comment) in stored.column_comments.into_iter().enumerate().take(names.len()) {
                if let Some(comment) = text(Some(comment))? {
                    column_comments.push((shown(at), comment));
                }
            }
            let (query, aliases) = match convert::select_statement(stored.query) {
                Err(error) if stand_ins && convert::has_no_sides(&error) => {
                    let message = lost_sides("view", &stored.view_name);
                    (convert::error_query(&message)?, Vec::new())
                }
                query => (query?, stored.aliases),
            };
            StoredEntry::View {
                schema,
                name: stored.view_name,
                query: Box::new(query),
                aliases,
                comment: entry_comment,
                column_comments,
                secure: stored.security_type == Some(g::enums::view_security_type::SECURE_VIEW),
                columns: (!names.is_empty() && names.len() == stored.types.len()).then_some(
                    crate::catalog::ViewColumns {
                        names,
                        types: stored.types,
                    },
                ),
            }
        }
        g::CreateInfoKind::CreateMacroInfo(stored) => {
            let stand_in = stand_ins.then(|| lost_sides("macro", &stored.name));
            let mut macros = Vec::with_capacity(1 + stored.extra_functions.len());
            for function in std::iter::once(stored.function).chain(stored.extra_functions) {
                let function = function.ok_or_else(|| corrupt("a macro has no function"))?;
                macros.push(convert::macro_function(*function, stand_in.as_deref())?);
            }
            StoredEntry::Macro {
                schema,
                name: stored.name,
                table_macro: entry_type == catalog_type::TABLE_MACRO_ENTRY,
                macros,
                comment: entry_comment,
            }
        }
        g::CreateInfoKind::CreateSequenceInfo(stored) => StoredEntry::Sequence {
            schema,
            name: stored.name,
            data: StoredSequence {
                usage_count: stored.usage_count,
                counter: stored.start_value,
                last_value: stored.last_value,
                increment: stored.increment,
                min_value: stored.min_value,
                max_value: stored.max_value,
                cycle: stored.cycle,
            },
            comment: entry_comment,
        },
        g::CreateInfoKind::CreateTriggerInfo(stored) => {
            use crate::catalog::{TriggerEvent, TriggerForEach, TriggerTiming};
            let base = convert::table_ref(*stored.base_table.ok_or_else(|| corrupt("a trigger has no table"))?)?;
            let ast::TableRefKind::BaseTable { name: table, .. } = base.kind else {
                return Err(corrupt("the table of a trigger is not a table"));
            };
            let action = convert::query_node(*stored.trigger_action.ok_or_else(|| corrupt("a trigger has no body"))?)?;
            let mut written = table.qualification.clone();
            written.push(table.name.clone());
            let comment = comment.filter(|value| !value.is_null());
            let dependencies = crate::planner::statement_names::body_dependencies(
                &action,
                &[&stored.referencing_new_table, &stored.referencing_old_table],
            );
            StoredEntry::Trigger {
                schema,
                trigger: Box::new(crate::catalog::TriggerCatalogEntry {
                    name: stored.trigger_name,
                    table: table.name,
                    table_written: written,
                    timing: match stored.timing {
                        0 => TriggerTiming::Before,
                        1 => TriggerTiming::After,
                        _ => TriggerTiming::InsteadOf,
                    },
                    event: match stored.event_type {
                        0 => TriggerEvent::Insert,
                        1 => TriggerEvent::Delete,
                        _ => TriggerEvent::Update,
                    },
                    columns: stored.columns,
                    for_each: if stored.for_each == 1 {
                        TriggerForEach::Row
                    } else {
                        TriggerForEach::Statement
                    },
                    referencing_new: stored.referencing_new_table,
                    referencing_old: stored.referencing_old_table,
                    action,
                    temporary: info.temporary,
                    dependencies,
                    comment: comment.map(|value| value.try_to_string()).transpose()?,
                }),
            }
        }
        g::CreateInfoKind::CreateTypeInfo(stored) => StoredEntry::Type {
            schema,
            name: stored.name,
            ty: stored.logical_type,
            comment: entry_comment,
            uses,
        },
    }))
}
