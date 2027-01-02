//! Ported in spirit from cpp-baseline/src/transaction/{duck_transaction,duck_transaction_manager,
//! commit_state,cleanup_state}.cpp and storage/table/row_version_manager.cpp @ rust-port-baseline.
//!
//! C++ keeps versions in the rows and in the catalog sets, with an undo buffer to get back. Here
//! tables change by being rewritten, so a transaction gets a copy of the catalog of its own, a
//! [`Fork`], whose tables share their buffers with those of the database. Everything that binds or
//! runs a statement only has to be given that catalog: what it sees is what the fork saw when it
//! started, and rolling back is dropping it. A commit brings what changed to the database.
//!
//! What conflicts is found when it happens, as in C++, by the ids of the rows: what a transaction
//! changed is in [`RowVersions`], shared by the table and its forks. Without any fork that's empty.

use super::TEMP_SCHEMA;
use super::row_ids::{MAX_ROW_ID, RowIds};
use super::{
    Catalog, CatalogSnapshot, ForeignKey, IndexCatalogEntry, IsBuiltIn, ReferencedTable, SchemaCatalogEntry,
    SchemaEntries, SequenceCatalogEntry, TableCatalogEntry, TableConstraint, TableOrView, TriggerCatalogEntry, key,
    table_dependents,
};
use crate::execution::constraints;
use crate::storage::appended::{self, AppendedPart, AppendedTable};
use crate::storage::block_manager::BlockReader;
use crate::storage::writer::WrittenGroup;
use parking_lot::{Mutex, RwLock};
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;
use pintaildb_common::vector::DataChunk;
use pintaildb_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
use pintaildb_parser::ast::sql_quoted_identifier;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

/// Commits and starts of transactions are in one order. Across databases too, which does no harm.
static CLOCK: AtomicU64 = AtomicU64::new(1);

/// The next moment. Each is unique, which also makes it an id for a transaction.
pub fn tick() -> u64 {
    CLOCK.fetch_add(1, Ordering::SeqCst)
}

/// What is known of the rows of a table while forks of it are around.
#[derive(Debug, Default)]
pub struct RowVersions {
    forks: usize,
    /// The rows that an open transaction changed, which one, and whether it was an update.
    owners: HashMap<u64, (u64, bool)>,
    /// When rows were last changed: a transaction that started before that can't change them.
    changed: HashMap<u64, u64>,
    /// Whether an update was committed that a transaction doesn't see. A checkpoint would fold it
    /// into the rows, where a delete is one that it leaves for later.
    unseen_update: bool,
}

/// What a table of a fork came from.
#[derive(Debug)]
pub struct TableOrigin {
    table: Arc<TableCatalogEntry>,
    /// Of the table of the database, to tell whether others changed it.
    version: u64,
    changes: u64,
    moved: u64,
    rows: usize,
    /// The id after those of its rows.
    next_id: u64,
    transaction: u64,
    start: u64,
    /// The rows that this transaction deleted or updated, by id.
    claimed: Mutex<HashSet<u64>>,
    updated_columns: Mutex<BTreeSet<usize>>,
    /// What the table had when the transaction started.
    indexes: Vec<Arc<IndexCatalogEntry>>,
}

/// The table of the database that an entry has its rows from, and how often they had changed, and a checkpoint had moved
/// them, by then.
#[derive(Debug, Clone)]
pub(crate) struct RowsFrom {
    table: Arc<TableCatalogEntry>,
    changes: u64,
    moved: u64,
}

fn conflict(update: bool) -> Error {
    Error::new(
        ErrorKind::Transaction,
        if update {
            "Conflict on update!"
        } else {
            "Conflict on tuple deletion!"
        },
    )
}

impl TableCatalogEntry {
    /// Whether rows of this table have to keep track of who they are.
    fn tracks_rows(&self) -> bool {
        self.origin.is_some() || self.versions.lock().forks > 0
    }

    /// Before rows change: fails if another transaction got to them first (`CheckForConflicts`).
    /// A statement outside of a transaction has nothing to hold on to, as it commits right away.
    pub fn claim_rows(&self, positions: impl IntoIterator<Item = usize>, count: usize, update: bool) -> Result<()> {
        if !self.tracks_rows() {
            return Ok(());
        }
        let ids = self.row_ids(count);
        let mut versions = self.versions.lock();
        let (transaction, start) = self.origin.as_ref().map_or((0, u64::MAX), |o| (o.transaction, o.start));
        let mut claimed = Vec::new();
        for position in positions {
            let id = ids.id(position);
            if id >= MAX_ROW_ID {
                continue;
            }
            let taken = versions.owners.get(&id).is_some_and(|(owner, _)| *owner != transaction);
            if taken || versions.changed.get(&id).is_some_and(|at| *at > start) {
                return Err(conflict(update));
            }
            claimed.push(id);
        }
        if let Some(origin) = &self.origin {
            for id in &claimed {
                versions.owners.insert(*id, (transaction, update));
            }
            origin.claimed.lock().extend(claimed);
        }
        Ok(())
    }

    /// Rows that changed in place. A transaction brings them along when it commits.
    pub fn rows_updated(&self, positions: impl IntoIterator<Item = usize>, columns: &[usize], count: usize) {
        if let Some(origin) = &self.origin {
            origin.updated_columns.lock().extend(columns);
            return;
        }
        let ids = self.row_ids(count);
        // rows that only an open transaction has are new to the log, whatever happened to them
        let committed = |position| Some(ids.id(position)).filter(|id| *id < MAX_ROW_ID);
        let changed: Vec<u64> = positions.into_iter().filter_map(committed).collect();
        if changed.is_empty() {
            return;
        }
        {
            let mut log = self.log.lock();
            changed.iter().for_each(|id| log.updated.insert(*id));
            log.updated_columns.extend(columns);
        }
        if self.tracks_rows() {
            let now = tick();
            let mut versions = self.versions.lock();
            versions.unseen_update = true;
            versions.changed.extend(changed.into_iter().map(|id| (id, now)));
        }
    }

    /// The rows at the positions in `removed`, of `count`, in order, went away. What is added at the
    /// end gets its id when something asks for it.
    pub fn rows_moved(&self, removed: &[usize], count: usize) {
        self.unloaded_deletes.store(false, std::sync::atomic::Ordering::Relaxed);
        let ids = self.row_ids(count);
        let group_rows = self.row_group_size();
        self.statistics.lock().rows_removed(removed, group_rows);
        {
            let rewrites = self.rewrite_count();
            let mut trees = self.index_trees.lock();
            trees.retain(|_, tree| tree.rewrites == rewrites && tree.rows_gone(&ids, removed));
        }
        if self.origin.is_none() && self.tracks_rows() {
            let now = tick();
            let mut versions = self.versions.lock();
            versions
                .changed
                .extend(removed.iter().map(|position| (ids.id(*position), now)));
        }
        let mut left = (*ids).clone();
        left.remove(removed);
        *self.row_ids.lock() = Arc::new(left);
    }

    /// Whether this is the table of a transaction that changed it (`HasUncommittedChanges`): deleted or
    /// updated rows, or added some.
    pub fn has_uncommitted_changes(&self) -> bool {
        let Some(origin) = &self.origin else {
            return false;
        };
        if !origin.claimed.lock().is_empty() || !origin.updated_columns.lock().is_empty() {
            return true;
        }
        let rows = self.row_count();
        rows != origin.rows || self.row_ids(rows).first_from(MAX_ROW_ID) < rows
    }

    /// Whether a transaction other than the one of this table has updated rows it hasn't committed.
    pub fn has_outstanding_updates(&self) -> bool {
        let transaction = self.origin.as_ref().map_or(0, |origin| origin.transaction);
        let versions = self.versions.lock();
        // one that is committed is still in the rows' versions in C++ while older transactions run
        versions.unseen_update
            || versions
                .owners
                .values()
                .any(|(owner, update)| *owner != transaction && *update)
    }

    /// Where the rows start that the transaction of this table added, at most `first_new_row`.
    pub fn first_local_row(&self, first_new_row: usize, count: usize) -> usize {
        if self.origin.is_none() {
            return first_new_row;
        }
        first_new_row.min(self.row_ids(count).first_from(MAX_ROW_ID))
    }

    /// The rows of the table of the database that this transaction deleted.
    pub(crate) fn deleted_committed_rows(&self) -> Result<Option<ColumnDataCollection>> {
        let Some(origin) = &self.origin else {
            return Ok(None);
        };
        let claimed = origin.claimed.lock();
        if claimed.is_empty() {
            return Ok(None);
        }
        let own = self.row_ids(self.row_count());
        let present: HashSet<u64> = (0..self.row_count()).map(|position| own.id(position)).collect();
        let rows = origin.table.rows()?;
        let ids = origin.table.row_ids(rows.len());
        let types = origin.table.types();
        let mut deleted = ColumnDataCollection::new(types.clone());
        for (index, chunk) in rows.chunks().enumerate() {
            let mut output = DataChunk::new(&types);
            for row in 0..chunk.len() {
                let id = ids.id(index * STANDARD_VECTOR_SIZE + row);
                if claimed.contains(&id) && !present.contains(&id) {
                    let values: Vec<Value> = (0..types.len()).map(|c| chunk.column(c).get_value(row)).collect();
                    output.append_row(&values)?;
                }
            }
            if !output.is_empty() {
                deleted.append(&output);
            }
        }
        Ok((!deleted.is_empty()).then_some(deleted))
    }

    /// The entry whose rows and log state this one has: the table of the database for a copy of it whose rows are
    /// still those, this one if it isn't a copy, `None` for a copy whose rows changed.
    pub(crate) fn durable_base(self: &Arc<Self>) -> Option<Arc<Self>> {
        match &self.origin {
            Some(_) => self.same_as_origin(self.row_count()).cloned(),
            None => Some(self.clone()),
        }
    }

    /// The table of the database, as long as this copy has the same rows in the same places.
    pub(crate) fn same_as_origin(&self, rows: usize) -> Option<&Arc<Self>> {
        let origin = self.origin.as_ref()?;
        let same = rows == origin.rows
            && self.statistics.lock().version == 0
            && origin.table.statistics.lock().version == origin.version;
        same.then_some(&origin.table)
    }

    /// The table of the database where others changed its rows since this copy was made and this transaction did not:
    /// what an ALTER rewrites, which reads the latest committed rows (`DataTable`'s constructors over its parent's row
    /// groups) so as not to drop what was committed since.
    pub(crate) fn latest_committed(&self) -> Option<&Arc<Self>> {
        let origin = self.origin.as_ref()?;
        let theirs_only = self.statistics.lock().version == 0
            && origin.claimed.lock().is_empty()
            && origin.table.statistics.lock().version != origin.version;
        theirs_only.then_some(&origin.table)
    }

    /// Where an entry that an ALTER makes of this one has its rows from: `latest` if it took those of the table of the
    /// database as they are now.
    pub(crate) fn rows_from(&self, latest: bool) -> Option<RowsFrom> {
        let Some(origin) = &self.origin else {
            return self.rows_from.clone();
        };
        let (changes, moved) = if latest {
            let statistics = origin.table.statistics.lock();
            (statistics.changes(), statistics.moved)
        } else {
            (origin.changes, origin.moved)
        };
        Some(RowsFrom {
            table: origin.table.clone(),
            changes,
            moved,
        })
    }

    /// The table of the database that this one of a transaction came from, if it isn't one that the transaction made.
    fn table_of_database(&self) -> Option<&Arc<Self>> {
        let origin = self.origin.as_ref().map(|origin| &origin.table);
        origin.or(self.rows_from.as_ref().map(|from| &from.table))
    }

    /// Whether rows that the table had at `start` are gone: deleted, or with another key and so another id.
    fn lost_rows_since(&self, start: u64) -> bool {
        let changed: Vec<u64> = {
            let versions = self.versions.lock();
            let since = versions.changed.iter().filter(|(_, at)| **at > start);
            since.map(|(id, _)| *id).collect()
        };
        if changed.is_empty() {
            return false;
        }
        let ids = self.row_ids(self.row_count());
        changed.iter().any(|id| ids.position(*id).is_none())
    }

    /// Where the columns of `of` at `columns` are in this table, by their names.
    fn same_columns(&self, of: &Self, columns: &[usize]) -> Option<Vec<usize>> {
        let position = |column: &usize| {
            let name = &of.columns[*column].name;
            self.columns.iter().position(|c| c.name.eq_ignore_ascii_case(name))
        };
        columns.iter().map(position).collect()
    }

    /// Whether the columns at `columns` are as in `before`, the same table as it was: what a foreign key to them needs.
    fn keeps_columns(&self, before: &Self, columns: &[usize]) -> bool {
        columns.iter().all(|column| {
            let was = &before.columns[*column];
            let now = self.columns.get(*column);
            now.is_some_and(|now| now.name.eq_ignore_ascii_case(&was.name) && now.ty == was.ty)
        })
    }

    /// The keys of the table this one is a fork of, when they are those of this table too.
    pub(crate) fn inherited_keys(&self, rows: usize) -> Option<Vec<super::UniqueKeys>> {
        let origin = self.origin.as_ref()?;
        if rows != origin.rows
            || !origin.claimed.lock().is_empty()
            || origin.table.statistics.lock().version != origin.version
            || self.indexes.read().len() != origin.table.indexes.read().len()
        {
            return None;
        }
        origin.table.unique_keys.lock().clone()
    }

    /// A copy for `schema`, whose rows are shared until either changes them.
    fn copy_for(&self, schema: &Arc<SchemaCatalogEntry>, origin: Option<TableOrigin>) -> Arc<Self> {
        let constraints = self
            .constraints
            .iter()
            .map(|constraint| match constraint {
                TableConstraint::ForeignKey(foreign) => TableConstraint::ForeignKey(ForeignKey {
                    referenced: foreign.referenced.as_ref().map(|parent| ReferencedTable {
                        schema: Arc::downgrade(schema),
                        name: parent.name.clone(),
                    }),
                    ..foreign.clone()
                }),
                other => other.clone(),
            })
            .collect();
        let (source, rows) = self.copied_parts();
        let mut table = Self::new(
            self.schema.clone(),
            self.name.clone(),
            self.columns.clone(),
            rows,
            constraints,
        );
        table.generated.clone_from(&self.generated);
        *table.comment.lock() = self.comment.lock().clone();
        *table.type_dependencies.lock() = self.type_dependencies.lock().clone();
        table.lineage = self.lineage;
        table.from_query.store(
            self.from_query.load(std::sync::atomic::Ordering::Relaxed),
            std::sync::atomic::Ordering::Relaxed,
        );
        *table.source.write() = source;
        table.row_group_rows.store(self.row_group_size(), Ordering::Relaxed);
        if origin.is_none() {
            table.set_ahead(schema);
        } else {
            // a transaction writes large inserts ahead as the table itself does
            table.ahead.write().clone_from(&self.ahead.read());
        }
        table.set_checkpointed_columns(self.checkpointed(), self.checkpointed_columns());
        {
            // what is known of the rows stays known, other than how often they changed
            let theirs = self.statistics.lock();
            let mut own = table.statistics.lock();
            if !theirs.unreported {
                own.columns.clone_from(&theirs.columns);
                own.covered = theirs.covered;
                own.nested_left.clone_from(&theirs.nested_left);
                own.updated.clone_from(&theirs.updated);
                own.updated_columns.clone_from(&theirs.updated_columns);
                // zones are of row groups of a size: of another, they are of other rows
                if table.row_group_size() == self.row_group_size() {
                    own.zones.clone_from(&theirs.zones);
                }
            }
        }
        let ids = self.row_ids(self.row_count());
        *table.row_ids.lock() = Arc::new(match &origin {
            Some(_) => ids.for_transaction(),
            // the log takes rows for new by their ids being after those it has, also where the last of these are gone
            None => ids.committed(ids.next_committed().max(self.log.lock().logged.next())),
        });
        if origin.is_none() {
            // what has the rows gets the ids too, from which later changes take them
            let mut source = table.source.write();
            if let Some(uncommitted) = source
                .as_ref()
                .filter(|source| appended::has_uncommitted_groups(source))
            {
                // row groups that the transaction wrote are where the ids of their rows say
                let committed = appended::with_committed_ids(uncommitted, (**table.row_ids.lock()).clone());
                *table.row_ids.lock() = Arc::new(committed.row_ids());
                *source = Some(committed);
            } else if let Some(theirs) = source.as_ref().filter(|source| source.row_ids().next() >= MAX_ROW_ID) {
                let mut own = (**table.row_ids.lock()).clone();
                own.truncate(theirs.row_count());
                *source = Some(appended::with_committed_ids(theirs, own));
            }
        }
        *table.indexes.write() = self.indexes.read().clone();
        if origin.is_some() {
            table.versions = self.versions.clone();
        } else {
            // the entry a commit puts in the database: what the log knows of it, and the ALTERs it says since
            let theirs = self.log.lock();
            *table.log.lock() = super::TableLog {
                logged: theirs.logged.clone(),
                replayed: theirs.replayed.clone(),
                updated: theirs.updated.clone(),
                updated_columns: theirs.updated_columns.clone(),
            };
            table.alters.lock().clone_from(&self.alters.lock());
        }
        table.origin = origin;
        if table.origin.is_none() {
            table.debug_check_committed_ids();
        }
        Arc::new(table)
    }

    /// After a commit, a table of the database: the ids of its rows, and of those that come next, are none of a
    /// transaction's, also in what has the rows, from which later changes take them.
    fn debug_check_committed_ids(&self) {
        debug_assert!(self.row_ids(self.row_count()).next() < MAX_ROW_ID, "{}", self.name);
        debug_assert!(
            self.source().is_none_or(|source| source.row_ids().next() < MAX_ROW_ID),
            "{}",
            self.name
        );
    }
}

impl SchemaCatalogEntry {
    /// Who references what, after the tables changed.
    fn link_foreign_keys(&self) {
        let tables = self.tables.read();
        for entry in tables.values() {
            if let TableOrView::Table(table) = entry {
                table.referenced_by.lock().clear();
            }
        }
        for entry in tables.values() {
            if let TableOrView::Table(table) = entry {
                Self::register_foreign_keys(&tables, table);
            }
        }
    }
}

/// An entry of a catalog that differs from what it was.
#[derive(Debug)]
struct ChangedEntry {
    key: String,
    schema: String,
    name: String,
    created: bool,
    /// it is gone
    dropped: bool,
    /// of an index, the key of its table
    table: Option<String>,
}

/// A schema as it was when the transaction started, as it is in the transaction, and as it is now.
type SharedSchema<'a> = (
    &'a SchemaEntries,
    Option<Arc<SchemaCatalogEntry>>,
    Option<Arc<SchemaCatalogEntry>>,
);

/// The sequences of a schema by their names.
type Sequences = BTreeMap<String, Arc<SequenceCatalogEntry>>;

/// Whether `schema` has the very entries of `saved`: what almost every commit finds, which then has nothing to check.
/// Without a look at the names, as this is done for all sequences at every commit.
fn has_sequences(schema: &Option<Arc<SchemaCatalogEntry>>, saved: &Sequences) -> bool {
    let Some(schema) = schema else {
        return saved.is_empty();
    };
    let now = schema.sequences.read();
    now.len() == saved.len() && now.values().zip(saved.values()).all(|(a, b)| Arc::ptr_eq(a, b))
}

/// The sequences of `list`, whose entries an ALTER may have replaced, by what stays ([`SequenceCatalogEntry::identity`]).
fn by_identity(list: &Sequences) -> HashMap<usize, &Arc<SequenceCatalogEntry>> {
    list.values().map(|sequence| (sequence.identity(), sequence)).collect()
}

/// Whether `new` is what `old` is, changed rows aside.
fn same_table_entry(old: &TableOrView, new: &TableOrView) -> bool {
    match (old, new) {
        (TableOrView::View(old), TableOrView::View(new)) => Arc::ptr_eq(old, new),
        (TableOrView::Table(old), TableOrView::Table(new)) => {
            Arc::ptr_eq(old, new) || new.origin.as_ref().is_some_and(|o| Arc::ptr_eq(&o.table, old))
        }
        _ => false,
    }
}

/// A table of `tables` that wasn't in `saved` as it is, with a foreign key to one of `saved` that `others` no longer have
/// so: the two, and what became of the second. Both sides started from `saved`.
fn lost_parent<'a>(
    saved: &'a BTreeMap<String, TableOrView>,
    tables: &'a BTreeMap<String, TableOrView>,
    others: &BTreeMap<String, TableOrView>,
) -> Option<(&'a str, &'a str, &'static str)> {
    for (name, entry) in tables {
        let TableOrView::Table(child) = entry else { continue };
        if saved.get(name).is_some_and(|old| same_table_entry(old, entry)) {
            continue;
        }
        for constraint in &child.constraints {
            // (one that references itself goes as a whole)
            let TableConstraint::ForeignKey(ForeignKey {
                referenced: Some(parent),
                referenced_columns,
                ..
            }) = constraint
            else {
                continue;
            };
            // (one that isn't among them is as new as its child)
            let parent = key(&parent.name);
            let Some(old) = saved.get(&parent) else { continue };
            let TableOrView::Table(before) = old else { continue };
            let same = |entry: &TableOrView| matches!(entry, TableOrView::Table(t) if t.lineage == before.lineage);
            let kept = others.get(&parent).is_some_and(|now| match now {
                _ if same_table_entry(old, now) => true,
                TableOrView::Table(table) => same(now) && table.keeps_columns(before, referenced_columns),
                TableOrView::View(_) => false,
            });
            if !kept {
                // one that was renamed is there under another name
                let how = if others.values().any(same) {
                    "altered"
                } else {
                    "dropped"
                };
                return Some((&child.name, &before.name, how));
            }
        }
    }
    None
}

fn map_changes<V>(
    prefix: &str,
    schema: &str,
    old: &BTreeMap<String, V>,
    new: &BTreeMap<String, V>,
    same: impl Fn(&V, &V) -> bool,
    found: &mut Vec<ChangedEntry>,
) {
    for (name, value) in new {
        if !old.get(name).is_some_and(|other| same(other, value)) {
            found.push(ChangedEntry {
                key: format!("{prefix}{name}"),
                schema: schema.to_string(),
                name: name.clone(),
                created: !old.contains_key(name),
                dropped: false,
                table: None,
            });
        }
    }
    for name in old.keys().filter(|name| !new.contains_key(*name)) {
        found.push(ChangedEntry {
            key: format!("{prefix}{name}"),
            schema: schema.to_string(),
            name: name.clone(),
            created: false,
            dropped: true,
            table: None,
        });
    }
}

fn changed_entries(base: &[SchemaEntries], catalog: &Catalog) -> Vec<ChangedEntry> {
    let mut found = Vec::new();
    let schemas = catalog.schemas.read();
    for saved in base {
        let name = saved.schema.key();
        let Some(schema) = schemas.get(&name) else {
            found.push(ChangedEntry {
                key: format!("schema {name}"),
                schema: name.clone(),
                name,
                created: false,
                dropped: true,
                table: None,
            });
            continue;
        };
        let tables = schema.tables.read();
        map_changes(
            &format!("{name}."),
            &name,
            &saved.tables,
            &tables,
            same_table_entry,
            &mut found,
        );
        for entry in tables.values() {
            if let TableOrView::Table(table) = entry
                && let Some(origin) = &table.origin
            {
                let same = |a: &Arc<IndexCatalogEntry>, b: &Arc<IndexCatalogEntry>| a.name == b.name;
                let (own, before) = (table.indexes.read(), &origin.indexes);
                for (list, other, created) in [(&*own, before, true), (before, &*own, false)] {
                    for index in list.iter().filter(|index| !other.iter().any(|o| same(o, index))) {
                        found.push(ChangedEntry {
                            key: format!("index {name}.{}", key(&index.name)),
                            schema: name.clone(),
                            name: index.name.clone(),
                            created,
                            dropped: !created,
                            table: Some(format!("{name}.{}", key(&table.name))),
                        });
                    }
                }
            }
        }
        let sequences = schema.sequences.read();
        map_changes(
            &format!("{name}."),
            &name,
            &saved.sequences,
            &sequences,
            // who owns one is not part of it: `check_owners`
            |a, b| a.is_stored_as(b),
            &mut found,
        );
        for (index, prefix) in ["macro", "table macro"].iter().enumerate() {
            let macros = schema.macros[index].read();
            let prefix = format!("{prefix} {name}.");
            map_changes(&prefix, &name, &saved.macros[index], &macros, Arc::ptr_eq, &mut found);
        }
        let types = schema.types.read();
        map_changes(
            &format!("type {name}."),
            &name,
            &saved.types,
            &types,
            |a, b| a == b,
            &mut found,
        );
        let triggers = schema.triggers.read();
        map_changes(
            &format!("trigger {name}."),
            &name,
            &saved.triggers,
            &triggers,
            Arc::ptr_eq,
            &mut found,
        );
    }
    for name in schemas.keys() {
        if !base.iter().any(|saved| saved.schema.key() == *name) {
            found.push(ChangedEntry {
                key: format!("schema {name}"),
                schema: name.clone(),
                name: name.clone(),
                created: true,
                dropped: false,
                table: None,
            });
        }
    }
    found
}

/// Who changed which entries of a catalog (`CatalogSet`'s versions, as far as conflicts go).
#[derive(Debug, Default)]
pub struct CatalogVersions {
    forks: usize,
    /// what each of them holds, for the blocks it reads
    readers: Vec<Weak<BlockReader>>,
    /// Those of them that wrote what keeps a checkpoint from running.
    writers: usize,
    owners: HashMap<String, u64>,
    changed: HashMap<String, u64>,
    /// Those of `owners` and `changed` that are gone (`DataTableVersion::DROPPED`, where the others are `ALTERED`).
    dropped: HashSet<String>,
    /// Of the indexes among `owners`, the keys of their tables.
    index_tables: HashMap<String, String>,
}

impl CatalogVersions {
    /// Records `entries` as dropped or not.
    fn note_dropped(&mut self, entries: &[ChangedEntry]) {
        for entry in entries {
            if entry.dropped {
                self.dropped.insert(entry.key.clone());
            } else {
                self.dropped.remove(&entry.key);
            }
        }
    }

    fn claim(&mut self, entries: &[ChangedEntry], transaction: u64, start: u64) -> Result<()> {
        for entry in entries {
            let taken = self.owners.get(&entry.key).is_some_and(|owner| *owner != transaction);
            if taken || self.changed.get(&entry.key).is_some_and(|at| *at > start) {
                let what = if entry.created { "create" } else { "alter" };
                return Err(Error::new(
                    ErrorKind::Transaction,
                    format!("Catalog write-write conflict on {what} with \"{}\"", entry.name),
                ));
            }
        }
        if transaction != 0 {
            for entry in entries {
                self.owners.insert(entry.key.clone(), transaction);
                if let Some(table) = &entry.table {
                    self.index_tables.insert(entry.key.clone(), table.clone());
                }
            }
        }
        self.note_dropped(entries);
        Ok(())
    }
}

impl Catalog {
    /// Whether a transaction has changes that a checkpoint wouldn't have.
    pub fn has_writers(&self) -> bool {
        let tables = self.schemas().into_iter().flat_map(|schema| schema.tables_and_views());
        self.versions.lock().writers > 0
            || tables
                .into_iter()
                .any(|entry| matches!(entry, TableOrView::Table(table) if table.versions.lock().unseen_update))
    }

    /// `DataTable::TableModification` of the table `schema.name` for transaction `transaction`, which started at
    /// `start`: "altered" or "dropped" where another transaction changed its entry and holds it, or committed that
    /// after `start` (`IsMainTable`). A statement outside of a transaction is transaction 0, from now.
    pub fn table_conflict(&self, schema: &str, name: &str, transaction: u64, start: u64) -> Option<&'static str> {
        let entry = format!("{}.{}", key(schema), key(name));
        let versions = self.versions.lock();
        let held = versions.owners.get(&entry).is_some_and(|owner| *owner != transaction);
        let committed = versions.changed.get(&entry).is_some_and(|at| *at > start);
        (held || committed).then(|| {
            if versions.dropped.contains(&entry) {
                "dropped"
            } else {
                "altered"
            }
        })
    }

    /// Whether a transaction other than `transaction` holds an index of the table `schema.name` that it created or
    /// dropped: an entry that depends on the table (`DependencyManager::AlterObject`).
    pub fn pending_index(&self, schema: &str, name: &str, transaction: u64) -> bool {
        let table = format!("{}.{}", key(schema), key(name));
        let versions = self.versions.lock();
        versions
            .index_tables
            .iter()
            .any(|(index, of)| *of == table && versions.owners.get(index).is_some_and(|owner| *owner != transaction))
    }

    /// The transactions and streamed results that read the tables as they were when they started.
    pub(crate) fn block_readers(&self) -> Vec<Weak<BlockReader>> {
        self.versions.lock().readers.clone()
    }

    /// Whether what changes here can conflict with a transaction.
    pub fn has_forks(&self) -> bool {
        self.versions.lock().forks > 0
    }

    /// For a statement outside of a transaction: what changed since `before` is free to change.
    pub fn claim_changes(&self, before: &CatalogSnapshot) -> Result<()> {
        let entries = changed_entries(&before.entries, self);
        let mut versions = self.versions.lock();
        versions.claim(&entries, 0, u64::MAX)?;
        let now = tick();
        for entry in entries {
            versions.changed.insert(entry.key, now);
        }
        Ok(())
    }

    /// What a transaction sees from now on. Whoever calls this keeps writers out.
    pub fn fork(self: &Arc<Self>) -> Fork {
        let start = tick();
        let transaction = start;
        let mut catalog = Catalog::new(&self.name);
        catalog.row_group_rows = self.row_group_rows.clone();
        catalog.rejects_pairs = self.rejects_pairs.clone();
        catalog.skipped_rows = Mutex::new(self.skipped_rows.lock().clone());
        catalog.unverified = Mutex::new(self.unverified.lock().clone());
        catalog.forked = true;
        // the schemas it makes write ahead as those of the database
        catalog.ahead = self.ahead.clone();
        let catalog = Arc::new(catalog);
        *catalog.database_list.write() = self.database_list.read().clone();
        let schemas = self.schema_map();
        let mut forked = BTreeMap::new();
        let mut base = Vec::with_capacity(schemas.len());
        let mut tables = Vec::new();
        for (name, schema) in &schemas {
            let copy = Arc::new(schema.empty_like().in_transaction(true));
            let saved = schema.tables.read().clone();
            let mut copies = BTreeMap::new();
            for (table_name, entry) in &saved {
                copies.insert(
                    table_name.clone(),
                    match entry {
                        TableOrView::View(view) => TableOrView::View(view.clone()),
                        TableOrView::Table(table) => {
                            let copy = table.fork_for(&copy, transaction, start);
                            tables.push(copy.clone());
                            TableOrView::Table(copy)
                        }
                    },
                );
            }
            *copy.tables.write() = copies;
            let sequences = schema.sequences.read().clone();
            let macros = [schema.macros[0].read().clone(), schema.macros[1].read().clone()];
            let types = schema.types.read().clone();
            let triggers = schema.triggers.read().clone();
            copy.triggers.write().clone_from(&triggers);
            copy.sequences.write().clone_from(&sequences);
            copy.macros[0].write().clone_from(&macros[0]);
            copy.macros[1].write().clone_from(&macros[1]);
            copy.types.write().clone_from(&types);
            copy.link_foreign_keys();
            base.push(SchemaEntries {
                schema: schema.clone(),
                tables: saved,
                sequences,
                macros,
                types,
                triggers,
            });
            forked.insert(name.clone(), copy);
        }
        *catalog.schemas.write() = forked;
        let reader = Arc::new(BlockReader);
        {
            let mut versions = self.versions.lock();
            versions.forks += 1;
            versions.readers.retain(|reader| reader.strong_count() > 0);
            versions.readers.push(Arc::downgrade(&reader));
        }
        Fork {
            catalog,
            database: self.clone(),
            base,
            tables,
            transaction,
            start,
            dirty: false,
            stops_checkpoints: false,
            held: Mutex::default(),
            shares_temp: false,
            _reader: reader,
        }
    }
}

impl TableCatalogEntry {
    fn fork_for(self: &Arc<Self>, schema: &Arc<SchemaCatalogEntry>, transaction: u64, start: u64) -> Arc<Self> {
        let rows = self.row_count();
        self.versions.lock().forks += 1;
        let (version, changes, moved) = {
            let statistics = self.statistics.lock();
            (statistics.version, statistics.changes(), statistics.moved)
        };
        let origin = TableOrigin {
            table: self.clone(),
            version,
            changes,
            moved,
            rows,
            next_id: self.row_ids(rows).next(),
            transaction,
            start,
            claimed: Mutex::default(),
            updated_columns: Mutex::default(),
            indexes: self.indexes.read().clone(),
        };
        self.copy_for(schema, Some(origin))
    }
}

/// What a commit does to a table of the database.
enum TableChange {
    /// Rows at the end, by themselves or ahead of keys that are known.
    Append(Vec<Added>),
    Replace(ColumnDataCollection, Arc<RowIds>),
    /// The rows are still in a file, but for the columns in memory that the source has.
    ReplaceSource(Arc<dyn super::TableSource>, Arc<RowIds>),
}

/// Rows that a transaction added.
enum Added {
    Rows(DataChunk),
    /// a row group in blocks
    Written(Arc<WrittenGroup>),
}

struct PreparedTable {
    fork: Arc<TableCatalogEntry>,
    change: Option<TableChange>,
}

/// A transaction's view of a database.
#[derive(Debug)]
pub struct Fork {
    pub catalog: Arc<Catalog>,
    database: Arc<Catalog>,
    base: Vec<SchemaEntries>,
    /// All tables that it started with.
    tables: Vec<Arc<TableCatalogEntry>>,
    transaction: u64,
    start: u64,
    /// Whether a statement that writes ran here.
    pub dirty: bool,
    /// Whether one of them was more than an INSERT or a DELETE.
    stops_checkpoints: bool,
    /// The entries it changed.
    held: Mutex<HashSet<String>>,
    /// Its temporary schema is that of another fork of the transaction, which commits it
    /// (`MetaTransaction`: the temporary objects are the connection's, whatever database a
    /// statement runs in).
    shares_temp: bool,
    /// Its tables read blocks that a checkpoint may free. The last field: it goes after them.
    _reader: Arc<BlockReader>,
}

impl Fork {
    /// A statement that writes runs here. Rows added and deleted go along with a checkpoint, unlike
    /// what else can be written (`DuckTransaction::ModifyDatabase`).
    pub fn mark_dirty(&mut self, stops_checkpoints: bool) {
        self.dirty = true;
        if stops_checkpoints && !std::mem::replace(&mut self.stops_checkpoints, true) {
            self.database.versions.lock().writers += 1;
        }
    }

    /// The tables it started with: those of the database, and its copies of them.
    pub fn copies(&self) -> impl Iterator<Item = (&Arc<TableCatalogEntry>, &Arc<TableCatalogEntry>)> {
        self.tables
            .iter()
            .filter_map(|copy| copy.origin.as_ref().map(|origin| (&origin.table, copy)))
    }

    pub fn is_of(&self, database: &Arc<Catalog>) -> bool {
        Arc::ptr_eq(&self.database, database)
    }

    /// [`Catalog::pending_index`] for this transaction.
    pub fn pending_index(&self, schema: &str, name: &str) -> bool {
        self.database.pending_index(schema, name, self.transaction)
    }

    /// [`Catalog::table_conflict`] for this transaction.
    pub fn table_conflict(&self, schema: &str, name: &str) -> Option<&'static str> {
        self.database.table_conflict(schema, name, self.transaction, self.start)
    }

    /// The temporary schema of this fork, which another fork of the transaction can share.
    pub fn temp_schema(&self) -> Option<Arc<SchemaCatalogEntry>> {
        self.catalog.schemas.read().get(TEMP_SCHEMA).cloned()
    }

    /// Takes the temporary schema of `owner`, another fork of the transaction: what a statement
    /// created there is seen here, and only `owner` commits it.
    pub fn share_temp(&mut self, owner: &Fork) {
        let Some(temp) = owner.temp_schema() else { return };
        self.catalog.schemas.write().insert(TEMP_SCHEMA.to_string(), temp);
        self.base.retain(|saved| saved.schema.key() != TEMP_SCHEMA);
        self.tables.retain(|table| key(&table.schema) != TEMP_SCHEMA);
        self.shares_temp = true;
    }

    /// `changed_entries` of this fork, without the temporary ones of a shared schema.
    fn changed_entries(&self) -> Vec<ChangedEntry> {
        let mut entries = changed_entries(&self.base, &self.catalog);
        if self.shares_temp {
            entries.retain(|entry| entry.schema != TEMP_SCHEMA);
        }
        entries
    }

    /// After a statement that can change the catalog: fails if another transaction got there first.
    pub fn claim_changes(&self) -> Result<()> {
        let entries = self.changed_entries();
        self.database
            .versions
            .lock()
            .claim(&entries, self.transaction, self.start)?;
        self.held.lock().extend(entries.into_iter().map(|entry| entry.key));
        Ok(())
    }

    /// Before a commit, and before the lock that it takes: the rows of large inserts that are still in memory go to
    /// blocks, as the others of them did.
    pub fn write_rest_ahead(&self) -> Result<()> {
        for schema in self.catalog.schemas.read().values() {
            for entry in schema.tables.read().values() {
                if let TableOrView::Table(table) = entry {
                    table.write_rest_ahead()?;
                }
            }
        }
        Ok(())
    }

    /// The rows that the transaction added to `table`, of which it changed no others: those from the table's file stay
    /// there, and those added are after them, in memory or in blocks.
    fn added_rows(table: &TableCatalogEntry, origin: &TableOrigin) -> Result<Vec<Added>> {
        fn add_rows(added: &mut Vec<Added>, rows: &ColumnDataCollection, mut row: usize, before: usize) {
            for chunk in rows.chunks() {
                let count = chunk.len();
                let skip = before.saturating_sub(row);
                row += count;
                if skip >= count {
                    continue;
                }
                let mut part = chunk.clone();
                if skip > 0 {
                    let kept = (skip as u32..count as u32).collect();
                    part.slice(&pintaildb_common::vector::SelectionVector::from_vec(kept), count - skip);
                }
                added.push(Added::Rows(part));
            }
        }
        // what checks the rows against others needs them all in memory
        let in_blocks = table.appends_after_source() && origin.table.appends_after_source();
        let types = table.types();
        let mut added = Vec::new();
        let mut row = 0;
        let (source, storage) = table.copied_parts();
        for part in source.iter().flat_map(AppendedTable::parts_of) {
            let first = row;
            row += part.rows();
            if row <= origin.rows {
                continue;
            }
            match &part {
                AppendedPart::Written(group) if first >= origin.rows => {
                    check_written(&part)?;
                    if in_blocks {
                        added.push(Added::Written(group.clone()));
                    } else {
                        let rows = appended::read_written(group, &types, table.row_group_size())?;
                        add_rows(&mut added, &rows, first, origin.rows);
                    }
                }
                AppendedPart::Memory(rows) => add_rows(&mut added, rows, first, origin.rows),
                // some of them are gone again, or changed
                _ => {
                    added.clear();
                    add_rows(&mut added, &*table.rows()?, 0, origin.rows);
                    return Ok(added);
                }
            }
        }
        add_rows(&mut added, &storage, row, origin.rows);
        Ok(added)
    }

    /// The change to `table`, whose rows were `origin.table`'s, if it has one.
    fn prepare_table(table: &Arc<TableCatalogEntry>, origin: &TableOrigin) -> Result<Option<TableChange>> {
        let forked_version = table.statistics.lock().version;
        let same_indexes = {
            let (own, before) = (table.indexes.read(), &origin.indexes);
            own.len() == before.len() && own.iter().zip(before.iter()).all(|(a, b)| Arc::ptr_eq(a, b))
        };
        if forked_version == 0 && same_indexes {
            return Ok(None);
        }
        let theirs_changed = origin.table.statistics.lock().version != origin.version;
        let claimed = origin.claimed.lock();
        check_new_indexes(table, origin, &claimed, theirs_changed)?;
        if claimed.is_empty() {
            let added = Self::added_rows(table, origin)?;
            if theirs_changed && !table.keys().is_empty() {
                check_appended(table, origin, &added)?;
            }
            return Ok(Some(TableChange::Append(added)));
        }
        if let (false, Some(source)) = (theirs_changed, table.source()) {
            let ids = table.row_ids(table.row_count());
            let source = appended::ready_to_commit(&source)?;
            AppendedTable::parts_of(&source).iter().try_for_each(check_written)?;
            return Ok(Some(TableChange::ReplaceSource(source, ids)));
        }
        let rows = table.rows()?.clone();
        let ids = table.row_ids(rows.len());
        if !theirs_changed {
            return Ok(Some(TableChange::Replace(rows, ids)));
        }
        let merged = merge(table, origin, &claimed, &rows, &ids)?;
        constraints::check_all_keys(table, &merged.0).map_err(failed_commit)?;
        Ok(Some(TableChange::Replace(merged.0, Arc::new(merged.1))))
    }

    /// `DuckTransactionManager::CommitTransaction`. Whoever calls this keeps everyone else out.
    /// `is_built_in` tells functions from macros in the expressions of tables.
    pub fn commit(&self, is_built_in: IsBuiltIn) -> Result<()> {
        let entries = self.changed_entries();
        let changed: HashSet<&str> = entries.iter().map(|entry| entry.key.as_str()).collect();
        self.check_drops(&entries)?;
        self.check_referenced_tables(&entries)?;
        self.check_dependencies(is_built_in)?;
        let owners = self.check_owners()?;
        // the DEFERRED keys among the rows as the transaction leaves them, also of the tables it
        // created or altered; `prepare_table` checks the rows of others with them
        for table in self.catalog.deferred_tables() {
            constraints::check_deferred_keys(&table, &*table.rows()?, |_| true).map_err(failed_commit)?;
            // committed, those keys are like any other
            *table.local_keys_from.lock() = None;
        }
        // first what can fail, for a commit to do all or nothing. This before the rest, as it can read tables into memory
        self.check_foreign_keys(&changed)?;
        let mut prepared = Vec::new();
        for table in &self.tables {
            let Some(origin) = &table.origin else { continue };
            let schema = key(&table.schema);
            let entry_key = format!("{schema}.{}", key(&table.name));
            if changed.contains(entry_key.as_str()) {
                continue;
            }
            let change = Self::prepare_table(table, origin)?;
            if change.is_none() {
                continue;
            }
            // (`LocalStorage::Commit` appends with `DataTable::AppendLock`, which says so of an append)
            let appending = matches!(change, Some(TableChange::Append(_)));
            let conflict = |how: &str| {
                if appending {
                    Error::new(
                        ErrorKind::Transaction,
                        format!(
                            "Failed to commit: Transaction conflict: attempting to insert into table \"{}\" but it has \
                             been {how} by a different transaction",
                            table.name
                        ),
                    )
                } else {
                    gone_table(&table.name, how)
                }
            };
            let live = self.database.get_schema(&schema);
            let current = live.and_then(|schema| schema.tables.read().get(&key(&table.name)).cloned());
            match current {
                // `CommitState`: another transaction can hold the table altered or dropped, not yet committed
                Some(TableOrView::Table(current)) if Arc::ptr_eq(&current, &origin.table) => {
                    if let Some(how) = self.table_conflict(&table.schema, &table.name) {
                        return Err(conflict(how));
                    }
                }
                // an ALTER gives a new entry of the same table: one that rewrote its columns made it a new `DataTable`,
                // which the append finds (`AppendLock`); a COMMENT or RENAME shares it, which the commit finds
                Some(TableOrView::Table(current)) if current.lineage == origin.table.lineage => {
                    let rewritten = current.columns.len() != origin.table.columns.len()
                        || current
                            .columns
                            .iter()
                            .zip(&origin.table.columns)
                            .any(|(a, b)| a.ty != b.ty);
                    return Err(if rewritten {
                        conflict("altered")
                    } else {
                        gone_table(&table.name, "altered")
                    });
                }
                _ => return Err(gone_table(&table.name, "dropped")),
            }
            prepared.push(PreparedTable {
                fork: table.clone(),
                change,
            });
        }
        // An entry takes its rows along, in the place of those that the database has. That can't be where others changed
        // these since. And where a checkpoint freed the blocks the rows are in, those go with this transaction.
        for schema in self.catalog.schemas.read().values() {
            for entry in schema.tables.read().values() {
                let TableOrView::Table(table) = entry else { continue };
                if table.origin.is_none() {
                    table.ready_to_commit()?;
                    if table.is_made_in_transaction()
                        && let Some(source) = table.source()
                    {
                        AppendedTable::parts_of(&source).iter().try_for_each(check_written)?;
                    }
                }
                let Some(from) = &table.rows_from else { continue };
                let (changed, moves) = {
                    let live = from.table.statistics.lock();
                    (live.changes() != from.changes, live.moved - from.moved)
                };
                if changed {
                    return Err(Error::new(
                        ErrorKind::Transaction,
                        format!(
                            "Failed to commit: Transaction conflict: table \"{}\" was altered after another transaction \
                             changed its rows",
                            from.table.name
                        ),
                    ));
                }
                if moves > 0 {
                    table.leave_file()?;
                }
            }
        }
        for PreparedTable { fork, change } in &prepared {
            let origin = fork.origin.as_ref().expect("only tables of the database get here");
            origin.load_for(change.as_ref().expect("only changes get here"))?;
        }
        // from here on nothing fails: what is applied is seen by all, and the next commit would save it
        let now = tick();
        self.apply_entries(&entries, now);
        for (schema, sequence) in owners {
            if let Some(schema) = self.database.get_schema(&schema) {
                schema.take_owner(&sequence);
            }
        }
        for PreparedTable { fork, change } in prepared {
            let origin = fork.origin.as_ref().expect("only tables of the database get here");
            origin.apply(&fork, change.expect("only changes get here"), now)?;
        }
        Ok(())
    }

    /// The foreign keys between rows of this transaction and those that others committed since it started. Its statements
    /// checked them against what it sees, and so did those of the others. `changed` are the entries it changed.
    fn check_foreign_keys(&self, changed: &HashSet<&str>) -> Result<()> {
        for (schema_name, schema) in self.catalog.schemas.read().iter() {
            if self.shares_temp && schema_name == TEMP_SCHEMA {
                continue;
            }
            let Some(live) = self.database.get_schema(schema_name) else {
                continue;
            };
            let tables = schema.tables.read();
            for (name, entry) in tables.iter() {
                let TableOrView::Table(table) = entry else { continue };
                let written = match &table.origin {
                    Some(_) => table.statistics.lock().version != 0,
                    None => changed.contains(format!("{schema_name}.{name}").as_str()),
                };
                if written {
                    self.check_new_references(table, &tables, &live)?;
                    self.check_deleted_keys(table, &tables)?;
                }
            }
        }
        Ok(())
    }

    /// That the rows this transaction added to `table`, one of `tables`, still find what they reference. `live` is the
    /// schema as the database has it.
    fn check_new_references(
        &self,
        table: &Arc<TableCatalogEntry>,
        tables: &BTreeMap<String, TableOrView>,
        live: &SchemaCatalogEntry,
    ) -> Result<()> {
        for constraint in &table.constraints {
            let TableConstraint::ForeignKey(foreign) = constraint else {
                continue;
            };
            let parent_name = foreign.referenced.as_ref().map_or(&table.name, |parent| &parent.name);
            let Some(TableOrView::Table(parent)) = tables.get(&key(parent_name)) else {
                continue;
            };
            // one that this transaction made has no rows of others
            let Some(before) = parent.table_of_database() else {
                continue;
            };
            let Some(TableOrView::Table(current)) = live.get_entry(&before.name) else {
                return Err(gone_table(&before.name, "dropped"));
            };
            if Arc::ptr_eq(&current, before) && !before.lost_rows_since(self.start) {
                continue;
            }
            let Some(columns) = current.same_columns(parent, &foreign.referenced_columns) else {
                return Err(gone_table(&before.name, "altered"));
            };
            // an update of what a row references gives it a new id
            let ids = table.row_ids(table.row_count());
            let own = |position: usize| table.origin.is_none() || ids.id(position) >= MAX_ROW_ID;
            let mut missing = constraints::keys_where(&*table.rows()?, &foreign.columns, own)?;
            constraints::remove_keys_of(&mut missing, &*current.rows()?, &columns, |_| true)?;
            let parent_ids = parent.row_ids(parent.row_count());
            constraints::remove_keys_of(
                &mut missing,
                &*parent.rows()?,
                &foreign.referenced_columns,
                |position| parent.origin.is_none() || parent_ids.id(position) >= MAX_ROW_ID,
            )?;
            constraints::check_none_missing(
                &missing,
                &*table.rows()?,
                &foreign.columns,
                parent,
                &foreign.referenced_columns,
                own,
            )?;
        }
        Ok(())
    }

    /// That nothing others added since references a row of `table`, one of `tables`, that this transaction took away.
    fn check_deleted_keys(&self, table: &Arc<TableCatalogEntry>, tables: &BTreeMap<String, TableOrView>) -> Result<()> {
        let Some(before) = table.table_of_database() else {
            return Ok(());
        };
        // by id, or `None` where an ALTER gave the rows others
        let gone: Option<HashSet<u64>> = table.origin.as_ref().map(|origin| {
            let left = table.row_ids(table.row_count());
            let claimed = origin.claimed.lock();
            claimed
                .iter()
                .filter(|id| left.position(**id).is_none())
                .copied()
                .collect()
        });
        if gone.as_ref().is_some_and(HashSet::is_empty) {
            return Ok(());
        }
        let mut children: Vec<_> = before.referenced_by.lock().iter().filter_map(Weak::upgrade).collect();
        // (a table with two foreign keys is there twice)
        children.sort_by_key(Arc::as_ptr);
        children.dedup_by(|a, b| Arc::ptr_eq(a, b));
        children.push(before.clone());
        for child in &children {
            let to_itself = Arc::ptr_eq(child, before);
            let copy = self.tables.iter().find_map(|copy| {
                let origin = copy.origin.as_ref()?;
                Arc::ptr_eq(&origin.table, child).then_some((copy, origin))
            });
            let mut claimed = HashSet::new();
            if let Some((copy, origin)) = copy {
                // one that it altered or dropped can't have changed since: `commit` finds that
                let kept = matches!(tables.get(&key(&copy.name)), Some(TableOrView::Table(t)) if Arc::ptr_eq(t, copy));
                if !kept || child.statistics.lock().version == origin.version {
                    continue;
                }
                claimed.clone_from(&origin.claimed.lock());
            }
            for constraint in &child.constraints {
                let TableConstraint::ForeignKey(foreign) = constraint else {
                    continue;
                };
                let references = match &foreign.referenced {
                    Some(parent) => !to_itself && parent.name.eq_ignore_ascii_case(&before.name),
                    None => to_itself,
                };
                if !references {
                    continue;
                }
                let Some(columns) = table.same_columns(before, &foreign.referenced_columns) else {
                    continue;
                };
                let before_ids = before.row_ids(before.row_count());
                let was_deleted =
                    |position: usize| gone.as_ref().is_none_or(|gone| gone.contains(&before_ids.id(position)));
                let mut missing = constraints::keys_where(&*before.rows()?, &foreign.referenced_columns, was_deleted)?;
                constraints::remove_keys_of(&mut missing, &*table.rows()?, &columns, |_| true)?;
                let child_ids = child.row_ids(child.row_count());
                constraints::check_none_missing(
                    &missing,
                    &*child.rows()?,
                    &foreign.columns,
                    before,
                    &foreign.referenced_columns,
                    |position| !claimed.contains(&child_ids.id(position)),
                )?;
            }
        }
        Ok(())
    }

    /// `CleanupDependencies`: a schema that this transaction dropped got an entry from another one.
    fn check_drops(&self, changes: &[ChangedEntry]) -> Result<()> {
        let own = self.catalog.schemas.read();
        let live = self.database.schema_map();
        for saved in &self.base {
            let name = saved.schema.key();
            if own.contains_key(&name) {
                if !live.contains_key(&name) && changes.iter().any(|entry| entry.schema == name) {
                    return Err(Error::new(
                        ErrorKind::Transaction,
                        format!(
                            "Failed to commit: Schema \"{}\" was dropped by another transaction",
                            saved.schema.name
                        ),
                    ));
                }
                continue;
            }
            let Some(schema) = live.get(&name) else { continue };
            if schema
                .tables
                .read()
                .keys()
                .any(|table| !saved.tables.contains_key(table))
            {
                return Err(Error::new(
                    ErrorKind::Transaction,
                    format!(
                        "Failed to commit: Could not commit DROP of \"{}\" because a dependency was created after \
                         the transaction started",
                        saved.schema.name
                    ),
                ));
            }
        }
        Ok(())
    }

    /// The schemas that the database had when the transaction started, still has and shares with others, each with what
    /// it was, is in the transaction (nothing if dropped), and is now.
    fn shared_schemas(&self) -> Vec<SharedSchema<'_>> {
        let own = self.catalog.schemas.read();
        let live = self.database.schema_map();
        let shared = self.base.iter().map(|saved| (saved, saved.schema.key()));
        shared
            .filter(|(_, name)| name != TEMP_SCHEMA)
            .map(|(saved, name)| (saved, own.get(&name).cloned(), live.get(&name).cloned()))
            .collect()
    }

    /// `DependencyManager::VerifyCommitDrop` and its like for new entries: a table that this transaction made uses
    /// sequences and macros that are still there, and nothing that others made since uses one that it dropped.
    fn check_dependencies(&self, is_built_in: IsBuiltIn) -> Result<()> {
        let schemas = self.shared_schemas();
        // the tables that only one side has, of the transaction or of the others
        let new_tables = |own: bool| -> Vec<(Arc<SchemaCatalogEntry>, Arc<TableCatalogEntry>)> {
            let mut found = Vec::new();
            let all = if own {
                self.catalog.schemas()
            } else {
                self.database.schemas()
            };
            for schema in all.into_iter().filter(|schema| schema.key() != TEMP_SCHEMA) {
                let name = schema.key();
                let saved = self.base.iter().find(|saved| saved.schema.key() == name);
                for (key, entry) in schema.tables.read().iter() {
                    let old = saved.and_then(|saved| saved.tables.get(key));
                    if let TableOrView::Table(table) = entry
                        && !old.is_some_and(|old| same_table_entry(old, entry))
                    {
                        found.push((schema.clone(), table.clone()));
                    }
                }
            }
            found
        };
        let (mut own_tables, mut live_tables) = (None, None);
        for (saved, own, live) in &schemas {
            let schema = saved.schema.ident();
            let identities = |schema: &Option<Arc<SchemaCatalogEntry>>| -> HashSet<usize> {
                let schema = schema.as_ref();
                schema.map_or_else(HashSet::new, |schema| {
                    let sequences = schema.sequences.read();
                    sequences.values().map(|sequence| sequence.identity()).collect()
                })
            };
            let changed = !has_sequences(own, &saved.sequences) || !has_sequences(live, &saved.sequences);
            let (own_ids, live_ids) = match changed {
                true => (identities(own), identities(live)),
                false => Default::default(),
            };
            for (key, sequence) in saved.sequences.iter().filter(|_| changed) {
                let id = sequence.identity();
                let (in_own, in_live) = (own_ids.contains(&id), live_ids.contains(&id));
                if in_own && !in_live {
                    let tables = own_tables.get_or_insert_with(|| new_tables(true));
                    if tables.iter().any(|(_, table)| table.uses_sequence(sequence)) {
                        let again = live
                            .as_ref()
                            .is_some_and(|live| live.sequences.read().contains_key(key));
                        return Err(gone_subject(&sequence.name, again));
                    }
                } else if in_live && !in_own {
                    let tables = live_tables.get_or_insert_with(|| new_tables(false));
                    if tables.iter().any(|(_, table)| table.uses_sequence(sequence)) {
                        return Err(kept_from_drop(&sequence.name));
                    }
                }
            }
            for (key, entry) in &saved.macros[0] {
                let of = |schema: &Option<Arc<SchemaCatalogEntry>>| {
                    schema
                        .as_ref()
                        .and_then(|schema| schema.macros[0].read().get(key).cloned())
                };
                // (another one of the same name does as well, as tables look a macro up by its name)
                let (in_own, in_live) = (of(own).is_some(), of(live).is_some());
                if in_own == in_live {
                    continue;
                }
                let tables = if in_own {
                    own_tables.get_or_insert_with(|| new_tables(true))
                } else {
                    live_tables.get_or_insert_with(|| new_tables(false))
                };
                // (as the side of the tables finds the macro. One that may be meant counts, as only the commit fails)
                let catalog = if in_own { &self.catalog } else { &self.database };
                let called = !tables.is_empty()
                    && table_dependents(catalog, &schema, &entry.name, is_built_in)
                        .iter()
                        .any(|user| {
                            let is_user = |(of, table): &(Arc<SchemaCatalogEntry>, Arc<TableCatalogEntry>)| {
                                Arc::ptr_eq(of, &user.schema) && table.name == user.table
                            };
                            tables.iter().any(is_user)
                        });
                if called {
                    return Err(if in_own {
                        gone_subject(&entry.name, false)
                    } else {
                        kept_from_drop(&entry.name)
                    });
                }
            }
        }
        self.check_triggers(&schemas)
    }

    /// That what the triggers of one side read is still there on the other, the columns of `UPDATE OF` too.
    fn check_triggers(&self, schemas: &[SharedSchema<'_>]) -> Result<()> {
        let table_in = |schema: &Option<Arc<SchemaCatalogEntry>>, name: &str| {
            let schema = schema.as_ref()?;
            schema.tables.read().get(&key(name)).cloned()
        };
        for (saved, own, live) in schemas {
            for (side, other, own_side) in [(own, live, true), (live, own, false)] {
                let Some(side) = side else { continue };
                let triggers = side.triggers.read().clone();
                let is_new = |name: &String, trigger: &Arc<TriggerCatalogEntry>| {
                    !saved.triggers.get(name).is_some_and(|old| Arc::ptr_eq(old, trigger))
                };
                for (_, trigger) in triggers.iter().filter(|(name, trigger)| is_new(name, trigger)) {
                    let gone = |name: &str| {
                        if own_side {
                            gone_subject(name, false)
                        } else {
                            kept_from_drop(name)
                        }
                    };
                    // (a table that only one side has is new there, so nothing was taken from it)
                    let table_before = saved.tables.get(&key(&trigger.table));
                    if let Some(before) = table_before {
                        match table_in(other, &trigger.table) {
                            None => return Err(gone(&trigger.table)),
                            Some(TableOrView::Table(table))
                                if !same_table_entry(before, &TableOrView::Table(table.clone())) =>
                            {
                                if let Some(column) = trigger.columns.iter().find(|c| table.column_index(c).is_none()) {
                                    return Err(gone(column));
                                }
                            }
                            Some(_) => {}
                        }
                    }
                    for (schema, name) in &trigger.dependencies {
                        let of = schemas.iter().find(|(of, _, _)| {
                            if schema.is_empty() {
                                of.schema.key() == saved.schema.key()
                            } else {
                                of.schema.key().eq_ignore_ascii_case(schema)
                            }
                        });
                        let Some((of, own, live)) = of else { continue };
                        let other = if own_side { live } else { own };
                        if of.tables.contains_key(&key(name)) && table_in(other, name).is_none() {
                            return Err(gone(name));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Who owns which sequence isn't written anywhere and conflicts with nothing until the commit, where the rules of
    /// `ALTER SEQUENCE ... OWNED BY` are checked with what others committed. Gives the sequences whose owner this
    /// transaction changed, or others did since it started, with the owner they have after the commit, and their schemas.
    fn check_owners(&self) -> Result<Vec<(String, Arc<SequenceCatalogEntry>)>> {
        let mut changed = Vec::new();
        for (saved, own, live) in self.shared_schemas() {
            if has_sequences(&own, &saved.sequences) && has_sequences(&live, &saved.sequences) {
                continue;
            }
            let own_sequences = own.as_ref().map(|own| own.sequences.read().clone()).unwrap_or_default();
            let live_sequences = live
                .as_ref()
                .map(|live| live.sequences.read().clone())
                .unwrap_or_default();
            let (saved_by_id, own_by_id, live_by_id) = (
                by_identity(&saved.sequences),
                by_identity(&own_sequences),
                by_identity(&live_sequences),
            );
            let same_as = |list: &HashMap<usize, &Arc<SequenceCatalogEntry>>, sequence: &SequenceCatalogEntry| {
                list.get(&sequence.identity()).copied().cloned()
            };
            let table_of = |schema: &Option<Arc<SchemaCatalogEntry>>, lineage: u64| {
                let schema = schema.as_ref();
                schema.is_some_and(|schema| {
                    let tables = schema.tables.read();
                    tables
                        .values()
                        .any(|entry| matches!(entry, TableOrView::Table(table) if table.lineage == lineage))
                })
            };
            for sequence in own_sequences.values() {
                let before = same_as(&saved_by_id, sequence);
                let current = same_as(&live_by_id, sequence);
                if let Some(before) = before.as_ref().filter(|before| before.owner == sequence.owner) {
                    // what the transaction did change, such as the comment, replaces the whole entry: the owner that
                    // others gave it meanwhile stays
                    if let Some(current) = current.filter(|current| current.owner != before.owner) {
                        changed.push((saved.schema.key(), current));
                    }
                    continue;
                }
                let Some((kind, owner)) = &sequence.owner else { continue };
                if let Some(before) = &before {
                    let Some(current) = &current else {
                        let again = live_sequences.contains_key(&key(&sequence.name));
                        return Err(gone_subject(&sequence.name, again));
                    };
                    if let Some((_, by)) = current.owner.as_ref().filter(|_| current.owner != before.owner) {
                        return Err(owner_conflict(format!(
                            "{} is already owned by {}",
                            sql_quoted_identifier(&sequence.name),
                            sql_quoted_identifier(by)
                        )));
                    }
                }
                let owner_key = key(owner);
                if *kind == "sequence" {
                    let Some(owning) = own_sequences.get(&owner_key) else {
                        continue;
                    };
                    let now = same_as(&live_by_id, owning);
                    if now.is_none() && same_as(&saved_by_id, owning).is_some() {
                        return Err(gone_subject(owner, live_sequences.contains_key(&owner_key)));
                    }
                    if let Some((_, by)) = now.as_ref().and_then(|now| now.owner.as_ref()) {
                        return Err(owner_conflict(format!(
                            "{} can not become the owner, it is already owned by {}",
                            sql_quoted_identifier(owner),
                            sql_quoted_identifier(by)
                        )));
                    }
                } else {
                    let tables = own.as_ref().map(|own| own.tables.read().get(&owner_key).cloned());
                    if let Some(Some(TableOrView::Table(table))) = tables {
                        let known = saved
                            .tables
                            .values()
                            .any(|entry| matches!(entry, TableOrView::Table(t) if t.lineage == table.lineage));
                        if known && !table_of(&live, table.lineage) {
                            let again = live
                                .as_ref()
                                .is_some_and(|live| live.tables.read().contains_key(&owner_key));
                            return Err(gone_subject(owner, again));
                        }
                    }
                }
                let owned = live_sequences
                    .values()
                    .find(|s| s.is_owned_by("sequence", &sequence.name));
                if let Some(owned) = owned {
                    return Err(owner_conflict(format!(
                        "{} already owns {}. Cannot have circular dependencies",
                        sql_quoted_identifier(&sequence.name),
                        sql_quoted_identifier(&owned.name)
                    )));
                }
                changed.push((saved.schema.key(), sequence.clone()));
            }
            // what others gave to a table or sequence that this transaction dropped
            for sequence in live_sequences.values() {
                let Some((kind, owner)) = &sequence.owner else { continue };
                let before = same_as(&saved_by_id, sequence);
                if before.is_some_and(|before| before.owner == sequence.owner) {
                    continue;
                }
                let owner_key = key(owner);
                let dropped = if *kind == "sequence" {
                    let owning = live_sequences.get(&owner_key);
                    owning.is_some_and(|owning| {
                        same_as(&saved_by_id, owning).is_some() && same_as(&own_by_id, owning).is_none()
                    })
                } else {
                    matches!(saved.tables.get(&owner_key), Some(TableOrView::Table(table))
                        if table_of(&live, table.lineage) && !table_of(&own, table.lineage))
                };
                if dropped {
                    return Err(kept_from_drop(owner));
                }
            }
        }
        Ok(changed)
    }

    /// `AlterFKInfo` between transactions: a table that a new foreign key refers to is still there, whichever of the two
    /// another transaction committed.
    fn check_referenced_tables(&self, changes: &[ChangedEntry]) -> Result<()> {
        // each looks at all tables: only a commit that adds something can add a foreign key, and only one that takes or
        // changes something can take the table of another
        let adds = changes.iter().any(|entry| !entry.dropped);
        let takes = changes.iter().any(|entry| !entry.created);
        if !adds && !takes {
            return Ok(());
        }
        let own = self.catalog.schemas.read();
        let live = self.database.schema_map();
        // (the temporary tables are those of one session, and a foreign key stays in its schema)
        for saved in self.base.iter().filter(|saved| saved.schema.key() != TEMP_SCHEMA) {
            let name = saved.schema.key();
            let (Some(own), Some(live)) = (own.get(&name), live.get(&name)) else {
                continue;
            };
            let (own, live) = (own.tables.read(), live.tables.read());
            let message = if adds && let Some((child, parent, how)) = lost_parent(&saved.tables, &own, &live) {
                format!(
                    "Failed to commit: The foreign key of table \"{child}\" refers to table \"{parent}\", but another \
                     transaction has {how} this table"
                )
            } else if takes && let Some((child, parent, how)) = lost_parent(&saved.tables, &live, &own) {
                let action = if how == "dropped" { "DROP" } else { "ALTER" };
                format!(
                    "Failed to commit: Could not commit {action} of table \"{parent}\" because another transaction has \
                     committed table \"{child}\", which has a foreign key to it"
                )
            } else {
                continue;
            };
            return Err(Error::new(ErrorKind::Transaction, message));
        }
        Ok(())
    }

    /// What was created, dropped or altered goes to the database.
    fn apply_entries(&self, entries: &[ChangedEntry], now: u64) {
        if entries.is_empty() {
            return;
        }
        let own = self.catalog.schemas.read();
        let mut schemas = self.database.schemas.write();
        for saved in &self.base {
            let name = saved.schema.key();
            if !own.contains_key(&name) {
                schemas.remove(&name);
            }
        }
        for (name, schema) in own.iter() {
            if self.shares_temp && name == TEMP_SCHEMA {
                continue;
            }
            let saved = self.base.iter().find(|saved| saved.schema.key() == *name);
            // one that another transaction dropped has nothing of this one: `check_drops`
            if saved.is_some() && !schemas.contains_key(name) {
                continue;
            }
            let live = match self.database.session_temp().filter(|_| name == TEMP_SCHEMA) {
                Some(temp) => temp,
                None => schemas
                    .entry(name.clone())
                    .or_insert_with(|| Arc::new(schema.empty_like()))
                    .clone(),
            };
            {
                let new = schema.tables.read();
                let mut tables = live.tables.write();
                let old = saved.map(|saved| &saved.tables);
                tables.retain(|name, _| new.contains_key(name) || !old.is_some_and(|old| old.contains_key(name)));
                for (table_name, entry) in new.iter() {
                    if old
                        .and_then(|old| old.get(table_name))
                        .is_some_and(|old| same_table_entry(old, entry))
                    {
                        continue;
                    }
                    let entry = match entry {
                        TableOrView::View(view) => TableOrView::View(view.clone()),
                        TableOrView::Table(table) => TableOrView::Table(table.copy_for(&live, None)),
                    };
                    tables.insert(table_name.clone(), entry);
                }
            }
            copy_changes(
                &schema.sequences,
                &live.sequences,
                saved.map(|saved| &saved.sequences),
                |a, b| a.is_stored_as(b),
            );
            for index in [0, 1] {
                copy_changes(
                    &schema.macros[index],
                    &live.macros[index],
                    saved.map(|saved| &saved.macros[index]),
                    Arc::ptr_eq,
                );
            }
            copy_changes(&schema.types, &live.types, saved.map(|saved| &saved.types), |a, b| {
                a == b
            });
            copy_changes(
                &schema.triggers,
                &live.triggers,
                saved.map(|saved| &saved.triggers),
                Arc::ptr_eq,
            );
            live.link_foreign_keys();
        }
        let mut versions = self.database.versions.lock();
        versions.note_dropped(entries);
        for entry in entries {
            versions.changed.insert(entry.key.clone(), now);
        }
    }
}

/// `to` gets what `from` has that `old` didn't, and loses what `from` no longer has.
fn copy_changes<V: Clone>(
    from: &RwLock<BTreeMap<String, V>>,
    to: &RwLock<BTreeMap<String, V>>,
    old: Option<&BTreeMap<String, V>>,
    same: impl Fn(&V, &V) -> bool,
) {
    let from = from.read();
    let mut to = to.write();
    if let Some(old) = old {
        for name in old.keys().filter(|name| !from.contains_key(*name)) {
            to.remove(name);
        }
    }
    for (name, value) in from.iter() {
        if !old.and_then(|old| old.get(name)).is_some_and(|old| same(old, value)) {
            to.insert(name.clone(), value.clone());
        }
    }
}

/// `DependencyManager::VerifyExistence`.
fn gone_subject(name: &str, created_again: bool) -> Error {
    let how = if created_again {
        "was dropped and re-created by another transaction"
    } else {
        "has been deleted"
    };
    let name = sql_quoted_identifier(name);
    owner_conflict(format!("Could not commit creation of dependency, subject {name} {how}"))
}

/// `DependencyManager::VerifyCommitDrop`.
fn kept_from_drop(name: &str) -> Error {
    owner_conflict(format!(
        "Could not commit DROP of {} because a dependency was created after the transaction started",
        sql_quoted_identifier(name)
    ))
}

fn owner_conflict(message: String) -> Error {
    Error::new(ErrorKind::Transaction, format!("Failed to commit: {message}"))
}

/// `CommitState`.
fn gone_table(table: &str, how: &str) -> Error {
    Error::new(
        ErrorKind::Transaction,
        format!(
            "Failed to commit: Attempting to modify table \"{table}\" but another transaction has {how} this table"
        ),
    )
}

pub fn failed_commit(error: Error) -> Error {
    if error.kind == ErrorKind::Constraint {
        Error::new(ErrorKind::Transaction, format!("Failed to commit: {}", error.message))
    } else {
        error
    }
}

/// `part`, if it is a row group in blocks, has all of them in the file: only then can a log say where it is.
fn check_written(part: &AppendedPart) -> Result<()> {
    match part {
        AppendedPart::Written(group) if !group.is_in_file() => Err(Error::new(
            ErrorKind::Internal,
            "Failed to commit: a row group of the transaction is in a block that was not written",
        )),
        _ => Ok(()),
    }
}

/// Rows added to a table that others added to as well: the keys only held among the older rows.
fn check_appended(table: &Arc<TableCatalogEntry>, origin: &TableOrigin, added: &[Added]) -> Result<()> {
    let mut rows = origin.table.rows()?.clone();
    for part in added {
        match part {
            Added::Rows(chunk) => rows.append(chunk),
            Added::Written(_) => unreachable!("of a table with a key they are in memory"),
        }
    }
    constraints::check_all_keys(table, &rows).map_err(failed_commit)
}

/// The indexes that others created since: the statements of this transaction didn't know them, so that its rows can have
/// keys that repeat, or that can't be computed.
fn check_new_indexes(
    table: &TableCatalogEntry,
    origin: &TableOrigin,
    claimed: &HashSet<u64>,
    theirs_changed: bool,
) -> Result<()> {
    let new: Vec<_> = {
        let indexes = origin.table.indexes.read();
        let known = |index: &Arc<IndexCatalogEntry>| origin.indexes.iter().any(|before| Arc::ptr_eq(before, index));
        indexes.iter().filter(|index| !known(index)).cloned().collect()
    };
    if new.is_empty() {
        return Ok(());
    }
    let rows = table.rows()?;
    let merged = if theirs_changed {
        let ids = table.row_ids(rows.len());
        Some(merge(table, origin, claimed, &rows, &ids)?.0)
    } else {
        None
    };
    let rows = merged.as_ref().unwrap_or(&rows);
    new.iter()
        .try_for_each(|index| constraints::check_index(table, index, rows))
        .map_err(failed_commit)
}

/// The rows of the database as they are now, with what this transaction did to them, and their ids.
fn merge(
    table: &TableCatalogEntry,
    origin: &TableOrigin,
    claimed: &HashSet<u64>,
    rows: &ColumnDataCollection,
    ids: &RowIds,
) -> Result<(ColumnDataCollection, RowIds)> {
    let mut own: HashMap<u64, usize> = HashMap::new();
    let mut local = Vec::new();
    for position in 0..rows.len() {
        let id = ids.id(position);
        if id >= MAX_ROW_ID {
            local.push(position);
        } else if claimed.contains(&id) {
            own.insert(id, position);
        } else if id >= origin.next_id {
            // not one the table had, nor marked as added: going on would lose it
            return Err(Error::new(
                ErrorKind::Transaction,
                format!(
                    "Failed to commit: row {id} of table \"{}\" is neither one it had nor one the transaction added",
                    table.name
                ),
            ));
        }
    }
    let value_row = |position: usize| -> Vec<Value> {
        let chunk = rows.chunk(position / STANDARD_VECTOR_SIZE);
        let row = position % STANDARD_VECTOR_SIZE;
        (0..chunk.column_count())
            .map(|c| chunk.column(c).get_value(row))
            .collect()
    };
    let current = origin.table.rows()?;
    let list = origin.table.row_ids(current.len());
    let types: Vec<LogicalType> = table.types();
    let mut merged = ColumnDataCollection::new(types.clone());
    let mut merged_ids = Vec::with_capacity(current.len() + local.len());
    for (index, chunk) in current.chunks().enumerate() {
        let first = index * STANDARD_VECTOR_SIZE;
        let chunk_ids: Vec<u64> = (0..chunk.len()).map(|row| list.id(first + row)).collect();
        if !chunk_ids.iter().any(|id| claimed.contains(id)) {
            merged.append(chunk);
            merged_ids.extend_from_slice(&chunk_ids);
            continue;
        }
        let mut output = DataChunk::new(&types);
        for (row, &id) in chunk_ids.iter().enumerate() {
            if !claimed.contains(&id) {
                let values: Vec<Value> = (0..types.len()).map(|c| chunk.column(c).get_value(row)).collect();
                output.append_row(&values)?;
                merged_ids.push(id);
            } else if let Some(position) = own.get(&id) {
                output.append_row(&value_row(*position))?;
                merged_ids.push(id);
            }
        }
        merged.append(&output);
    }
    for (index, position) in local.into_iter().enumerate() {
        let mut single = DataChunk::new(&types);
        single.append_row(&value_row(position))?;
        merged.append(&single);
        merged_ids.push(MAX_ROW_ID + index as u64);
    }
    let next = list.next();
    Ok((merged, RowIds::of_list(&merged_ids, next)))
}

impl TableOrigin {
    /// Reads the rows of the table that [`Self::apply`] needs in memory, for that not to fail: there may be no memory for
    /// their blocks, or the disk may not give them.
    fn load_for(&self, change: &TableChange) -> Result<()> {
        let needed = match change {
            TableChange::Append(_) => !self.table.appends_after_source(),
            TableChange::Replace(..) => true,
            TableChange::ReplaceSource(..) => false,
        };
        if needed {
            drop(self.table.rows()?);
        }
        Ok(())
    }

    /// Installs what was prepared. Nothing fails here once [`Self::load_for`] has read the rows.
    fn apply(&self, fork: &TableCatalogEntry, change: TableChange, now: u64) -> Result<()> {
        let table = &self.table;
        let claimed = self.claimed.lock();
        let same_as_fork = table.statistics.lock().version == self.version;
        match change {
            TableChange::Append(added) => {
                drop(table.append_storage()?);
                for run in added.chunk_by(|a, b| matches!(a, Added::Rows(_)) == matches!(b, Added::Rows(_))) {
                    let mut written = Vec::new();
                    let mut storage = None;
                    for part in run {
                        match part {
                            Added::Written(group) => written.push(group.clone()),
                            Added::Rows(chunk) => {
                                if storage.is_none() {
                                    storage = Some(table.append_storage()?);
                                }
                                storage.as_mut().expect("just taken").append(chunk);
                            }
                        }
                    }
                    drop(storage);
                    if !written.is_empty() {
                        table.append_written(&written);
                    }
                }
            }
            TableChange::Replace(rows, ids) => {
                table.rows_rewritten();
                let next = table.row_ids(table.row_count()).next();
                // who reads the rows mustn't get ids of others
                let mut storage = table.write_storage()?;
                *storage = rows;
                table.set_row_ids(ids.committed(next));
            }
            TableChange::ReplaceSource(source, ids) => {
                table.rows_rewritten();
                let next = table.row_ids(table.row_count()).next();
                let ids = ids.committed(next);
                let numbered = appended::with_committed_ids(&source, ids.clone());
                // which sets the ids too, and the row groups that a checkpoint keeps
                table.keep_in_file(numbered);
                if !appended::has_uncommitted_groups(&source) {
                    table.set_row_ids(ids);
                }
            }
        }
        // others can have changed them too: only what this transaction did goes
        {
            let own = fork.indexes.read();
            let mut indexes = table.indexes.write();
            indexes.retain(|index| {
                own.iter().any(|o| Arc::ptr_eq(o, index)) || !self.indexes.iter().any(|b| Arc::ptr_eq(b, index))
            });
            for index in own
                .iter()
                .filter(|index| !self.indexes.iter().any(|b| Arc::ptr_eq(b, index)))
            {
                indexes.push(index.clone());
            }
        }
        *table.unique_keys.lock() = if same_as_fork {
            fork.unique_keys.lock().take()
        } else {
            None
        };
        // what it updated is still there, and what it deleted isn't
        {
            let ids = table.row_ids(table.row_count());
            let mut log = table.log.lock();
            for id in claimed.iter().filter(|id| ids.position(**id).is_some()) {
                log.updated.insert(*id);
            }
            log.updated_columns.extend(self.updated_columns.lock().iter());
        }
        let mut versions = table.versions.lock();
        // deletes a checkpoint leaves for later: what isn't there any more was one of those
        let updated = claimed
            .iter()
            .any(|id| versions.owners.get(id).is_some_and(|(_, update)| *update));
        versions.unseen_update |= versions.forks > 1 && updated;
        versions.changed.extend(claimed.iter().map(|id| (*id, now)));
        drop(versions);
        table.debug_check_committed_ids();
        Ok(())
    }
}

impl Drop for Fork {
    /// `RemoveTransaction`: what was held goes, and without forks there are no versions to keep.
    fn drop(&mut self) {
        for table in &self.tables {
            let Some(origin) = &table.origin else { continue };
            let mut versions = origin.table.versions.lock();
            for id in origin.claimed.lock().iter() {
                versions.owners.remove(id);
            }
            versions.forks -= 1;
            if versions.forks == 0 {
                versions.changed.clear();
                versions.unseen_update = false;
            }
        }
        let mut versions = self.database.versions.lock();
        for entry in self.held.lock().iter() {
            versions.owners.remove(entry);
            versions.index_tables.remove(entry);
            // (a rollback: the entry is as it was)
            if !versions.changed.contains_key(entry) {
                versions.dropped.remove(entry);
            }
        }
        versions.forks -= 1;
        versions.writers -= usize::from(self.stops_checkpoints);
        if versions.forks == 0 {
            versions.changed.clear();
            versions.dropped.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ColumnDefinition, OnCreateConflict};
    use super::*;

    /// A row that the transaction added has an id of its own, also after its table took the ids of a file. Were there one
    /// that has neither this nor one that the table had, the commit would fail rather than lose it.
    #[test]
    fn a_commit_loses_no_row_without_saying_so() {
        let catalog = Arc::new(Catalog::new("rows"));
        let schema = catalog.get_schema("main").unwrap();
        let columns = vec![ColumnDefinition::new("i".to_string(), LogicalType::BIGINT)];
        let table = schema
            .create_table("t", columns, Vec::new(), Vec::new(), OnCreateConflict::Error)
            .unwrap()
            .unwrap();
        let mut chunk = DataChunk::new(&[LogicalType::BIGINT]);
        for value in 0..4 {
            chunk.append_row(&[Value::bigint(value)]).unwrap();
        }
        table.append_storage().unwrap().append(&chunk);

        let fork = catalog.fork();
        let (_, copy) = fork.copies().find(|(_, copy)| copy.name == "t").unwrap();
        let origin = copy.origin.as_ref().unwrap();
        let claimed = HashSet::from([0]);
        copy.append_storage().unwrap().append(&chunk);
        let rows = copy.rows().unwrap().clone();

        // the ids that a file has of the four rows
        copy.set_row_ids(RowIds::of_ranges([(0, 4)], 4));
        let (merged, ids) = merge(copy, origin, &claimed, &rows, &copy.row_ids(8)).unwrap();
        assert_eq!((merged.len(), ids.len()), (8, 8));
        // had it gone on from there
        let wrong = RowIds::of_ranges([(0, 8)], 8);
        let error = merge(copy, origin, &claimed, &rows, &wrong).unwrap_err().to_string();
        assert!(error.contains("row 4 of table \"t\" is neither"), "{error}");
    }
}
