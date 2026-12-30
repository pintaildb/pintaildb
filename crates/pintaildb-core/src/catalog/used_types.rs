//! Which user types a table uses, and what `DROP TYPE` does with the tables that use the type.
//!
//! A table remembers the types that its columns named when they were bound. That a column looks like a type says nothing:
//! two types can have the same values, and a column can have them without naming a type. A type remembers the types it was
//! made of in the same way.

use super::{Catalog, SchemaCatalogEntry, TEMP_SCHEMA, TableCatalogEntry, TableOrView, key, schema_key};
use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::{Error, ErrorKind, Result};
use std::sync::Arc;

/// A user type that a column of a table names, or that another type was made of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsedType {
    pub name: String,
    /// the key of its schema
    pub schema: String,
    known: Known,
}

/// What is known of the use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Known {
    /// the column names this type
    Column,
    /// a column of the table does, but a file did not say which of several
    Table,
    /// a file did not say which type of that name the table uses, or the column may be gone
    Maybe,
}

/// Whether `ty` is `target`, or has it in it.
fn has_type(ty: &LogicalType, target: &LogicalType) -> bool {
    ty == target
        || ty.child_type().is_some_and(|child| has_type(child, target))
        || ty.struct_children().iter().any(|(_, child)| has_type(child, target))
}

impl UsedType {
    pub fn named(schema: &str, name: &str) -> Self {
        Self {
            name: key(name),
            schema: key(schema),
            known: Known::Column,
        }
    }

    fn is(&self, schema: &str, name: &str) -> bool {
        self.schema == schema && self.name == name
    }

    /// Of the uses `before` an ALTER that took a column away or gave it another type, `kept` are those of the columns
    /// that stay: which may be none of a type where it was not known whose it is.
    pub fn after_alter(before: &[(String, Self)], kept: &mut [(String, Self)]) {
        let count = |uses: &[(String, Self)], of: &Self| uses.iter().filter(|(_, used)| used == of).count();
        let lost: Vec<usize> = (0..kept.len())
            .filter(|&at| {
                let (column, used) = &kept[at];
                used.known == Known::Table && (column.is_empty() || count(kept, used) < count(before, used))
            })
            .collect();
        for at in lost {
            kept[at].1.known = Known::Maybe;
        }
    }
}

impl Catalog {
    /// What `table` uses of the types that a file or a log lists by name and by the path of their schema. Older versions
    /// wrote no path: then it is the type of that name that a column has, if that is only one and in the schema of the
    /// table. One of another schema may have been made after the type that the table uses was dropped. Where no column has
    /// a type of that name (a CHECK or a DEFAULT may name it), it may be any of them.
    ///
    /// `unclear` are the names of which such a file had said no more (`unclear_types`): they stay so, whatever types
    /// there are now.
    pub fn attach_used_types(&self, table: &TableCatalogEntry, listed: &[(String, Vec<String>)], unclear: &[String]) {
        let mut found: Vec<(String, UsedType)> = Vec::new();
        let listed = listed.iter().map(|(name, path)| (name, path.as_slice(), false));
        for (name, path, unclear) in listed.chain(unclear.iter().map(|name| (name, &[][..], true))) {
            let has_it = |schema: &Arc<SchemaCatalogEntry>| Some((schema.key(), schema.get_type(name)?));
            let columns = |ty: &LogicalType| -> Vec<String> {
                let of_type = table.columns.iter().filter(|column| has_type(&column.ty, ty));
                of_type.map(|column| column.name.clone()).collect()
            };
            let at_path = (!path.is_empty())
                .then(|| self.get_schema(&schema_key(path)))
                .flatten()
                .as_ref()
                .and_then(has_it);
            let path_found = at_path.is_some();
            let candidates: Vec<(String, Vec<String>)> = match at_path {
                Some((schema, ty)) => vec![(schema, columns(&ty))],
                None => {
                    let schemas = self.schemas().into_iter().filter(|schema| schema.key() != TEMP_SCHEMA);
                    let named = schemas.filter_map(|schema| has_it(&schema));
                    let mut named: Vec<_> = named.map(|(schema, ty)| (schema, columns(&ty))).collect();
                    if named.iter().any(|(_, columns)| !columns.is_empty()) {
                        named.retain(|(_, columns)| !columns.is_empty());
                    }
                    named
                }
            };
            let own = key(&table.schema);
            let sure = path_found
                || !unclear
                    && matches!(candidates.as_slice(), [(schema, columns)] if *schema == own && !columns.is_empty());
            for (schema, mut columns) in candidates {
                let known = match columns.len() {
                    _ if !sure => Known::Maybe,
                    1 => Known::Column,
                    _ => Known::Table,
                };
                if columns.is_empty() {
                    columns.push(String::new());
                }
                let used = UsedType {
                    known,
                    ..UsedType::named(&schema, name)
                };
                found.extend(columns.into_iter().map(|column| (column, used.clone())));
            }
        }
        *table.type_dependencies.lock() = found;
    }

    /// The type that `name` of `holder` was made of, by the types that are there now. An older file did not list them:
    /// there it may be an ENUM that is somewhere inside it. One that is as a whole the values of an ENUM says nothing.
    fn types_in(&self, holder: &SchemaCatalogEntry, name: &str) -> Vec<UsedType> {
        if let Some(uses) = holder.types_in(name) {
            return uses;
        }
        let Some(ty) = holder.get_type(name) else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for schema in self.schemas() {
            for (other, candidate) in schema.type_entries() {
                if candidate.id() == LogicalTypeId::Enum && ty != candidate && has_type(&ty, &candidate) {
                    let known = Known::Maybe;
                    found.push(UsedType {
                        known,
                        ..UsedType::named(&schema.key(), &other)
                    });
                }
            }
        }
        found
    }

    /// The names of the types that a table of `uses` may use, each once.
    pub(crate) fn unclear_types(&self, uses: &[(String, UsedType)]) -> Vec<String> {
        let mut found: Vec<String> = Vec::new();
        for (_, used) in uses.iter().filter(|(_, used)| used.known == Known::Maybe) {
            let holder = self.get_schema(&used.schema);
            if !found.contains(&used.name) && holder.is_some_and(|holder| holder.get_type(&used.name).is_some()) {
                found.push(used.name.clone());
            }
        }
        found
    }

    /// The types of `uses` that a file lists, each once with its schema. One that is only maybe used is not listed: with
    /// a schema it would be certain once the file is read, and without one the C++ baseline doesn't open the file.
    pub(crate) fn stored_types(&self, uses: &[(String, UsedType)]) -> Vec<(Arc<SchemaCatalogEntry>, String)> {
        let mut found: Vec<(Arc<SchemaCatalogEntry>, String)> = Vec::new();
        for (_, used) in uses.iter().filter(|(_, used)| used.known != Known::Maybe) {
            let holder = self.get_schema(&used.schema).filter(|holder| {
                let listed = |(schema, name): &(Arc<SchemaCatalogEntry>, String)| {
                    schema.key() == used.schema && *name == used.name
                };
                used.schema != TEMP_SCHEMA && holder.get_type(&used.name).is_some() && !found.iter().any(listed)
            });
            found.extend(holder.map(|holder| (holder, used.name.clone())));
        }
        found
    }

    /// `DROP TYPE` of `name` in `holder`: the types and tables that use it stop it, or go with it under CASCADE, and so
    /// on for what uses those types. One that may use it stops it in both cases. Temporary entries are not of the
    /// database, and stop only temporary types.
    pub fn drop_type_checked(&self, holder: &SchemaCatalogEntry, name: &str, cascade: bool) -> Result<bool> {
        if holder.get_type(name).is_none() {
            return Ok(false);
        }
        let temporary = holder.key() == TEMP_SCHEMA;
        let mut schemas = self.schemas();
        schemas.retain(|schema| (schema.key() == TEMP_SCHEMA) == temporary);
        let types: Vec<_> = schemas
            .iter()
            .flat_map(|of| {
                let entries = of.type_entries().into_iter();
                entries.map(move |(name, _)| (of, key(&name), self.types_in(of, &name)))
            })
            .collect();
        let refused = |name: &str, why: String| {
            let message = format!("Cannot drop entry \"{name}\" because the file does not tell {why}");
            Err(Error::new(ErrorKind::Dependency, message))
        };
        let has_table = |schema: &str, name: &str| {
            schemas
                .iter()
                .flat_map(|of| of.tables_and_views())
                .any(|entry| match entry {
                    TableOrView::Table(table) => {
                        let uses = table.type_dependencies.lock();
                        uses.iter().any(|(_, used)| used.is(schema, name))
                    }
                    TableOrView::View(_) => false,
                })
        };
        // the types that would go, each after the one it uses
        let mut going = vec![(holder.key(), key(name))];
        let mut lines = String::new();
        let mut at = 0;
        while let Some((schema, lower)) = going.get(at).cloned() {
            for (of, user, uses) in &types {
                let Some(used) = uses.iter().find(|used| used.is(&schema, &lower)) else {
                    continue;
                };
                if going.contains(&(of.key(), user.clone())) {
                    continue;
                }
                // (a type does without the one it was made of, so without a table there is nothing to ask about)
                if used.known == Known::Maybe && !has_table(&of.key(), user) {
                    continue;
                }
                if used.known == Known::Maybe {
                    let why = format!(
                        "whether type \"{user}\" uses it.\nDrop type \"{user}\", and the tables that use it, first."
                    );
                    return refused(&lower, why);
                }
                lines += &format!("type \"{user}\" depends on type \"{lower}\".\n");
                going.push((of.key(), user.clone()));
            }
            at += 1;
        }
        let mut users: Vec<(Arc<SchemaCatalogEntry>, String)> = Vec::new();
        for (schema, lower) in &going {
            for of in &schemas {
                for entry in of.tables_and_views() {
                    let TableOrView::Table(table) = entry else { continue };
                    let uses = table.type_dependencies.lock();
                    let mut uses = uses.iter().filter(|(_, used)| used.is(schema, lower)).peekable();
                    if uses.peek().is_none() {
                        continue;
                    }
                    let mut in_a_column = false;
                    if uses.all(|(column, used)| {
                        in_a_column |= !column.is_empty();
                        used.known == Known::Maybe
                    }) {
                        let first = match in_a_column {
                            true => "Give the columns of the table another type, or drop the table, first.",
                            false => "Drop the table first.",
                        };
                        let why = format!("which type of that name table \"{}\" uses.\n{first}", table.name);
                        return refused(lower, why);
                    }
                    let is = |(schema, name): &(Arc<SchemaCatalogEntry>, String)| {
                        schema.key() == of.key() && *name == table.name
                    };
                    if !users.iter().any(is) {
                        lines += &format!("table \"{}\" depends on type \"{lower}\".\n", table.name);
                        users.push((of.clone(), table.name.clone()));
                    }
                }
            }
        }
        if !lines.is_empty() && !cascade {
            return Err(Error::new(
                ErrorKind::Dependency,
                format!(
                    "Cannot drop entry \"{name}\" because there are entries that depend on it.\n{lines}\
                     Use DROP...CASCADE to drop all dependents."
                ),
            ));
        }
        for (of, table) in &users {
            of.drop_entry(table, "Table")?;
        }
        for (schema, lower) in going.iter().rev() {
            if let Some(of) = self.get_schema(schema) {
                of.drop_type(lower);
            }
        }
        Ok(true)
    }
}

/// The positions of types, by schema, name and the types they were made of, in an order in which each comes after those,
/// except where a type was replaced by one that was made of what it is in.
pub(crate) fn used_first(types: &[(&String, &String, Option<&Vec<UsedType>>)]) -> Vec<usize> {
    let mut order: Vec<usize> = Vec::with_capacity(types.len());
    let mut left: Vec<usize> = (0..types.len()).collect();
    while !left.is_empty() {
        let waits = |at: usize| {
            let uses = types[at].2.into_iter().flatten();
            uses.into_iter().any(|used| {
                let of = |&other: &usize| other != at && used.is(types[other].0, types[other].1);
                left.iter().any(of)
            })
        };
        let (later, now): (Vec<usize>, Vec<usize>) = left.iter().copied().partition(|&at| waits(at));
        // (in a circle there is no order)
        let now = if now.is_empty() { later.clone() } else { now };
        left = later;
        left.retain(|at| !now.contains(at));
        order.extend(now);
    }
    order
}

/// A type with its schema and name, and the types it was made of, of those that come before it.
type OrderedType = (
    Arc<SchemaCatalogEntry>,
    String,
    LogicalType,
    Vec<(Arc<SchemaCatalogEntry>, String)>,
);

/// The types of `schemas`, each after those that it was made of.
pub(crate) fn types_after_used(schemas: &[Arc<SchemaCatalogEntry>]) -> Vec<OrderedType> {
    let mut types = Vec::new();
    for schema in schemas {
        for (name, ty) in schema.type_entries() {
            types.push((
                schema,
                schema.key(),
                key(&name),
                name.clone(),
                ty,
                schema.types_in(&name),
            ));
        }
    }
    let keys: Vec<_> = types
        .iter()
        .map(|(_, schema, lower, .., uses)| (schema, lower, uses.as_ref()))
        .collect();
    let mut found: Vec<OrderedType> = Vec::with_capacity(types.len());
    for at in used_first(&keys) {
        let (schema, .., name, ty, uses) = &types[at];
        let before = |used: &UsedType| {
            let of = |(of, name, ..): &&OrderedType| used.is(&of.key(), &key(name));
            found.iter().find(of).map(|(of, name, ..)| (of.clone(), name.clone()))
        };
        let uses = uses.iter().flatten().filter_map(before).collect();
        found.push(((*schema).clone(), name.clone(), ty.clone(), uses));
    }
    found
}
