//! Which user types a table uses, and what `DROP TYPE` does with the tables that use the type.
//!
//! A table remembers the types that its columns named when they were bound. That a column looks like a type says nothing:
//! two types can have the same values, and a column can have them without naming a type.

use super::{Catalog, SchemaCatalogEntry, TEMP_SCHEMA, TableCatalogEntry, TableOrView, key, schema_key};
use pintaildb_common::types::LogicalType;
use pintaildb_common::{Error, ErrorKind, Result};
use std::sync::Arc;

/// A user type that a column of a table names.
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
    pub fn attach_used_types(&self, table: &TableCatalogEntry, listed: &[(String, Vec<String>)]) {
        let mut found = Vec::new();
        for (name, path) in listed {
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
                || matches!(candidates.as_slice(), [(schema, columns)] if *schema == own && !columns.is_empty());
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

    /// `DROP TYPE` of `name` in `holder`: the tables that use it stop it, or go with it under CASCADE. One that may use
    /// it stops it in both cases. Temporary tables are not of the database, and stop only temporary types.
    pub fn drop_type_checked(&self, holder: &SchemaCatalogEntry, name: &str, cascade: bool) -> Result<bool> {
        if holder.get_type(name).is_none() {
            return Ok(false);
        }
        let (schema, lower) = (holder.key(), key(name));
        let mut users = Vec::new();
        for of in self.schemas() {
            if (of.key() == TEMP_SCHEMA) != (schema == TEMP_SCHEMA) {
                continue;
            }
            for entry in of.tables_and_views() {
                let TableOrView::Table(table) = entry else { continue };
                let uses = table.type_dependencies.lock();
                let mut uses = uses.iter().filter(|(_, used)| used.is(&schema, &lower)).peekable();
                if uses.peek().is_none() {
                    continue;
                }
                let mut in_a_column = false;
                if uses.all(|(column, used)| {
                    in_a_column |= !column.is_empty();
                    used.known == Known::Maybe
                }) {
                    let table = &table.name;
                    let first = match in_a_column {
                        true => "Give the columns of the table another type, or drop the table, first.",
                        false => "Drop the table first.",
                    };
                    return Err(Error::new(
                        ErrorKind::Dependency,
                        format!(
                            "Cannot drop entry \"{name}\" because the file does not tell which type of that name \
                             table \"{table}\" uses.\n{first}"
                        ),
                    ));
                }
                users.push((of.clone(), table.name.clone()));
            }
        }
        if !users.is_empty() && !cascade {
            let mut message = format!("Cannot drop entry \"{name}\" because there are entries that depend on it.\n");
            for (_, table) in &users {
                message += &format!("table \"{table}\" depends on type \"{name}\".\n");
            }
            message += "Use DROP...CASCADE to drop all dependents.";
            return Err(Error::new(ErrorKind::Dependency, message));
        }
        for (of, table) in &users {
            of.drop_entry(table, "Table")?;
        }
        Ok(holder.drop_type(name))
    }
}
