// Ported from cpp-baseline/src/catalog/catalog_search_path.cpp and
// cpp-baseline/src/catalog/catalog_entry_retriever.cpp @ rust-port-baseline
//
//! Where names without a qualification are looked up. A statement that names an attached database runs in that
//! database, but its own names still follow the connection's search path, which that database need not be on. Only
//! what is defined in a database (a view, the types and defaults of a table) looks there first.

use super::{Binder, SessionValues};
use crate::catalog::{Catalog, DEFAULT_SCHEMA, SchemaCatalogEntry, TEMP_SCHEMA, TableOrView, search_schemas};
use pintaildb_common::{Error, Result};
use pintaildb_parser::ast::QualifiedName;
use std::sync::Arc;

/// An entry found on the search path.
pub(super) struct PathEntry<T> {
    pub entry: T,
    pub schema: String,
    /// the catalog it is in and the name of that database, unless it is the binder's own
    pub other: Option<(Arc<Catalog>, String)>,
}

/// `Binder::BindSchemaOrCatalog`: `name` is a database and a schema of `database`, so `name.x` can mean either.
pub fn ambiguous_reference(database: &str, name: &str) -> Error {
    super::binder_error(format!(
        "Ambiguous reference to catalog or schema \"{name}\" - use a fully qualified path like '{}.{}'",
        pintaildb_parser::ast::sql_identifier(database),
        pintaildb_parser::ast::sql_identifier(name),
    ))
}

impl Binder<'_> {
    /// The name of the database this binder binds in, which its catalog does not know.
    pub(super) fn database(&self) -> Option<&str> {
        let session = self.session.as_ref()?;
        Some(self.view_database.as_deref().unwrap_or(&session.database))
    }

    /// Whether this is the body of a trigger that is not temporary, or what that reads.
    fn in_trigger(&self) -> bool {
        self.session.as_ref().is_some_and(|session| session.trigger_body)
    }

    /// Whether the statement came here from another database, because it names this one.
    pub(super) fn is_routed(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|session| !session.default_database.eq_ignore_ascii_case(&session.database))
    }

    /// Has `binder`, a new one for a part of what this one binds, look names up as this one does.
    pub(super) fn share_lookup(&self, binder: &mut Binder<'_>) {
        binder.session = self.session.clone();
        binder.search_schema = self.search_schema.clone();
        binder.view_database = self.view_database.clone();
        binder.macro_database = self.macro_database.clone();
        binder.in_definition = self.in_definition;
    }

    /// `Binder::BindSchemaOrCatalog`: the only part `name` is qualified by must not be both a database and a schema of
    /// the database that is searched for it. In what is defined already it means the schema.
    pub(super) fn check_ambiguous(&self, name: &QualifiedName) -> Result<()> {
        if self.in_definition || self.in_trigger() {
            return Ok(());
        }
        let ([first], Some(session)) = (name.qualification.as_slice(), &self.session) else {
            return Ok(());
        };
        if first.is_empty() || first.eq_ignore_ascii_case(DEFAULT_SCHEMA) || first.eq_ignore_ascii_case(TEMP_SCHEMA) {
            return Ok(());
        }
        let is_own = |database: &str| self.database().is_some_and(|own| own.eq_ignore_ascii_case(database));
        if !is_own(first) && (session.attached_catalog)(first).is_none() {
            return Ok(());
        }
        let mut searched: Vec<&str> = Vec::new();
        if self.search_schema.is_some() {
            searched.extend(self.database());
        } else {
            let on_path = Self::session_path(session).into_iter();
            searched.extend(
                on_path
                    .filter(|(_, schema)| schema.eq_ignore_ascii_case(first))
                    .map(|(name, _)| name),
            );
            if searched.is_empty() {
                searched.push(&session.default_database);
            }
        }
        for database in searched {
            let has_schema = match is_own(database) {
                true => self.catalog.get_schema(first).is_some(),
                false => (session.attached_catalog)(database).is_some_and(|other| other.get_schema(first).is_some()),
            };
            if has_schema {
                return Err(ambiguous_reference(database, first));
            }
        }
        Ok(())
    }

    /// The database that the body of the macro called `name` looks in last: the one the call names, unless it is the
    /// default one. A call without it, as in the body of another macro, changes nothing.
    pub(super) fn macro_database_of(&self, name: &QualifiedName) -> Option<String> {
        let Some(first) = name.qualification.iter().find(|part| !part.is_empty()) else {
            return self.macro_database.clone();
        };
        let session = self.session.as_ref()?;
        let own = self.database().filter(|own| own.eq_ignore_ascii_case(first));
        let database = match self.definition_database_of(name) {
            Some(database) => database.to_string(),
            None => match self.other_database_of(name) {
                Some((_, _, database)) => database,
                None => own?.to_string(),
            },
        };
        (!database.eq_ignore_ascii_case(&session.default_database)).then_some(database)
    }

    /// The database of the definition that is bound, if it has a schema that is all `name` is qualified by: that comes
    /// before a database of the same name.
    pub(super) fn definition_database_of(&self, name: &QualifiedName) -> Option<&str> {
        let ([first], Some(session)) = (name.qualification.as_slice(), &self.session) else {
            return None;
        };
        if first.is_empty() || first.eq_ignore_ascii_case(TEMP_SCHEMA) || first.eq_ignore_ascii_case("system") {
            return None;
        }
        let own = self.database()?;
        let is_own = |database: &str| own.eq_ignore_ascii_case(database);
        let database = match self.macro_database.as_deref().filter(|_| self.in_definition) {
            // (a schema that shares its name with no database is looked up along the path)
            Some(database) if is_own(first) || (session.attached_catalog)(first).is_some() => database,
            Some(_) => return None,
            None if self.in_trigger() || (self.in_definition && self.search_schema.is_some()) => own,
            None => return None,
        };
        let has_schema = match is_own(database) {
            true => self.catalog.get_schema(first).is_some(),
            false => (session.attached_catalog)(database)?.get_schema(first).is_some(),
        };
        has_schema.then_some(database)
    }

    /// The schemas of the connection's search path after the temporary one, as (database, schema).
    fn session_path(session: &SessionValues) -> Vec<(&str, &str)> {
        let default = session.default_database.as_str();
        let set = &session.search_databases;
        // (what runs in the database of a trigger does not have the path of the connection)
        let is_session_path = set.first().is_some_and(|(first, _)| {
            first.eq_ignore_ascii_case(default) || first.eq_ignore_ascii_case("system") || first == TEMP_SCHEMA
        });
        let set = if is_session_path { set.as_slice() } else { &[] };
        set.iter()
            .map(|(database, schema)| (database.as_str(), schema.as_str()))
            .chain([(default, DEFAULT_SCHEMA)])
            .collect()
    }

    /// `CatalogSearchPath::GetDefaultSchema`: the first schema of `database` on the search path.
    pub(super) fn default_schema_of(session: &SessionValues, database: &str) -> String {
        Self::session_path(session)
            .into_iter()
            .find(|(on_path, _)| on_path.eq_ignore_ascii_case(database))
            .map_or(DEFAULT_SCHEMA, |(_, schema)| schema)
            .to_string()
    }

    /// Whether `name` is this binder's database or an attached one.
    pub(super) fn is_database(&self, name: &str) -> bool {
        self.database().is_some_and(|own| own.eq_ignore_ascii_case(name))
            || (self.session.as_ref()).is_some_and(|session| (session.attached_catalog)(name).is_some())
    }

    /// What qualifies `name` as an entry of the system catalog, which is in no other database.
    /// One qualified by a database is found there too: tools ask for `db.sqlite_master` and
    /// `db.information_schema.tables`, which are the views of all databases. The C++ baseline has no such entry.
    pub(super) fn system_qualification<'a>(&self, name: &'a QualifiedName) -> Vec<&'a str> {
        let mut parts: Vec<&str> = (name.qualification.iter().map(String::as_str))
            .filter(|part| !part.is_empty())
            .collect();
        let is_schema =
            |part: &str| part.eq_ignore_ascii_case(DEFAULT_SCHEMA) || crate::catalog::defaults::is_default_schema(part);
        // (neither the temporary database nor the system one, whose schemas have to be named)
        let is_internal = |part: &str| part.eq_ignore_ascii_case(TEMP_SCHEMA) || part.eq_ignore_ascii_case("system");
        if let Some(first) = parts.first()
            && (parts.len() > 1 || !is_schema(first))
            && !is_internal(first)
            && self.is_database(first)
        {
            parts.remove(0);
        }
        parts
    }

    /// `CatalogEntryRetriever::GetEntry` of a name without a qualification: what `find` finds in the first schema on
    /// the search path that has it.
    /// The body of a macro of an attached database looks in that database last. The C++ baseline does not, and gives an
    /// error for a name that only that database has.
    pub(super) fn find_on_path<T>(&self, find: impl Fn(&SchemaCatalogEntry) -> Option<T>) -> Option<PathEntry<T>> {
        self.find_on_path_or_in(self.macro_database.as_deref(), find)
    }

    /// [`Self::find_on_path`], with `last` the database whose default schema comes after the search path.
    pub(super) fn find_on_path_or_in<T>(
        &self,
        last: Option<&str>,
        find: impl Fn(&SchemaCatalogEntry) -> Option<T>,
    ) -> Option<PathEntry<T>> {
        let own = |schema: &str| {
            let schema = self.catalog.get_schema(schema)?;
            Some(PathEntry {
                entry: find(&schema)?,
                schema: schema.ident(),
                other: None,
            })
        };
        // the body of a trigger does not take what the connection that fires it has for what is in its database (the C++
        // baseline does, where a temporary table comes first)
        if let Some(session) = self.session.as_ref().filter(|session| session.trigger_body)
            && self.search_schema.is_none()
            && let Some(database) = self.database()
        {
            let path = Self::session_path(session).into_iter();
            let on_path = path.filter(|(on_path, _)| on_path.eq_ignore_ascii_case(database));
            let mut schemas = on_path.map(|(_, schema)| schema).chain([DEFAULT_SCHEMA]);
            if let Some(found) = schemas.find_map(own) {
                return Some(found);
            }
        }
        // nor do temporary entries come first there: what the body finds must not depend on them
        let in_trigger = self.in_trigger();
        let temporary = || own(TEMP_SCHEMA);
        if !in_trigger && let Some(found) = temporary() {
            return Some(found);
        }
        if let Some(found) = self.search_schema.as_deref().and_then(own) {
            return Some(found);
        }
        let (Some(session), Some(own_database)) = (&self.session, self.database()) else {
            return search_schemas().iter().find_map(|schema| own(schema));
        };
        let mut path = Self::session_path(session);
        path.extend(last.map(|database| (database, DEFAULT_SCHEMA)));
        // what is defined in this database looks through all of it first
        if self.search_schema.is_some() {
            let schemas = path
                .iter()
                .filter(|(database, _)| database.eq_ignore_ascii_case(own_database))
                .map(|(_, schema)| *schema)
                .chain([DEFAULT_SCHEMA]);
            if let Some(found) = schemas.into_iter().find_map(own) {
                return Some(found);
            }
        }
        path.into_iter()
            .find_map(|(database, schema)| {
                if database.eq_ignore_ascii_case(own_database) {
                    return own(schema);
                }
                let catalog = (session.attached_catalog)(database)?;
                let schema = catalog.get_schema(schema)?;
                Some(PathEntry {
                    entry: find(&schema)?,
                    schema: schema.ident(),
                    other: Some((catalog.clone(), database.to_string())),
                })
            })
            .or_else(|| in_trigger.then(temporary).flatten())
    }

    /// An entry qualified by this binder's database alone: in the first of its schemas on the search path that has it.
    /// A temporary entry is in no database.
    pub(super) fn find_in_own_database<T>(
        &self,
        find: impl Fn(&SchemaCatalogEntry) -> Option<T>,
    ) -> Option<PathEntry<T>> {
        let path = self.session.as_ref().map(|session| Self::session_path(session));
        path.iter()
            .flatten()
            .filter(|(database, _)| self.database().is_some_and(|own| own.eq_ignore_ascii_case(database)))
            .map(|(_, schema)| *schema)
            .chain([DEFAULT_SCHEMA])
            .find_map(|schema| {
                let schema = self.catalog.get_schema(schema)?;
                Some(PathEntry {
                    entry: find(&schema)?,
                    schema: schema.ident(),
                    other: None,
                })
            })
    }

    /// `Catalog::GetCatalogEntries` of a name qualified by a schema: the database on the search path whose schema it
    /// is, or else the default one, with its catalog unless it is this binder's. `None` where the names are not the
    /// statement's own, or no database it can mean has the schema.
    pub(super) fn database_of_schema(&self, schema: &str, is_database: bool) -> Option<(Option<Arc<Catalog>>, String)> {
        let session = self.session.as_ref().filter(|_| self.search_schema.is_none())?;
        let is_own = |database: &str| self.database().is_some_and(|own| own.eq_ignore_ascii_case(database));
        let catalog_of = |database: &str| match is_own(database) {
            true => (self.catalog.get_schema(schema).is_some()).then_some(None),
            false => (session.attached_catalog)(database)
                .filter(|catalog| catalog.get_schema(schema).is_some())
                .map(Some),
        };
        let default = session.default_database.as_str();
        let on_path = Self::session_path(session)
            .into_iter()
            .filter(|(_, on_path)| on_path.eq_ignore_ascii_case(schema))
            .map(|(database, _)| database);
        for database in on_path.chain([default]).chain(self.macro_database.as_deref()) {
            if let Some(catalog) = catalog_of(database) {
                return Some((catalog, database.to_string()));
            }
        }
        // a schema that only the database the statement was sent to has: that it is not there is the default one's error
        // (unless the name is that of a database too, which it then means)
        let only_here = !is_database && self.is_routed() && self.catalog.get_schema(schema).is_some();
        only_here
            .then(|| (session.attached_catalog)(default))
            .flatten()
            .map(|catalog| (Some(catalog), default.to_string()))
    }

    /// The table or view `name` on the search path. That there is none is an error of the default database, which
    /// suggests a name of the others with their database.
    pub(super) fn table_on_path(&self, name: &str) -> Result<PathEntry<TableOrView>> {
        self.find_on_path(|schema| schema.get_entry(name))
            // a trigger that is not temporary reads no temporary table
            .filter(|found| !self.in_trigger() || found.schema != TEMP_SCHEMA)
            .ok_or_else(|| self.missing_on_path(name))
    }

    /// The table or view `name` of this binder's catalog, or without a qualification that on the search path.
    pub(super) fn entry_in_catalog(&self, name: &QualifiedName) -> Result<Result<TableOrView>> {
        if name.qualification.is_empty() {
            return Ok(self.table_on_path(&name.name).map(|found| found.entry));
        }
        self.check_ambiguous(name)?;
        if let Some((catalog, schema, _)) = self.other_database_of(name) {
            return Ok(catalog.get_entry(Some(&schema), None, &name.name));
        }
        let schema = self.schema_of(name)?;
        Ok(self.catalog.get_entry(schema.as_deref(), None, &name.name))
    }

    fn missing_on_path(&self, name: &str) -> Error {
        let search_first = self.search_schema.as_deref();
        let default = self
            .session
            .as_ref()
            .filter(|_| search_first.is_none() && self.is_routed())
            .and_then(|session| (session.attached_catalog)(&session.default_database));
        default
            .as_deref()
            .unwrap_or(self.catalog)
            .missing_table(None, search_first, name)
    }
}
