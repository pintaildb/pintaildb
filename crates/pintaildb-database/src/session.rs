//! What a connection holds that no other one sees: its open transaction and its temporary tables and views. A client
//! that shows them reads them from a [`SessionWatch`], also while a streamed query has the connection.

use crate::{ClientContext, TableDescriptionColumn};
use pintaildb_core::catalog::{TEMP_SCHEMA, TableOrView};
use std::sync::{Arc, Mutex, PoisonError};

/// An open transaction (`BEGIN`), as a client shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenTransaction {
    /// a statement failed in it: all it takes now is ROLLBACK, and COMMIT rolls back too
    pub aborted: bool,
    /// it wrote to a database
    pub changed: bool,
}

/// A temporary table or view of a connection.
#[derive(Debug, Clone)]
pub struct TemporaryEntry {
    pub name: String,
    /// its columns; none for a view, whose query isn't bound to tell them
    pub columns: Vec<TableDescriptionColumn>,
    /// a table's row count; `None` for a view
    pub rows: Option<u64>,
}

/// What a connection held when it was read.
#[derive(Debug, Clone, Default)]
pub struct SessionState {
    pub transaction: Option<OpenTransaction>,
    /// its temporary tables and views, by name
    pub temporary: Vec<TemporaryEntry>,
}

/// Where a connection leaves its [`SessionState`], for other threads to read ([`ClientContext::watch_session`]).
#[derive(Debug, Clone, Default)]
pub struct SessionWatch(Arc<Mutex<SessionState>>);

impl SessionWatch {
    /// The state when the last statement of the streamed call that runs began, if it is a query (which changes none of
    /// this), or else when the last streamed call ended.
    pub fn state(&self) -> SessionState {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub(crate) fn publish(&self, state: SessionState) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = state;
    }
}

impl ClientContext {
    /// The transaction that BEGIN opened, if there is one.
    pub fn open_transaction(&self) -> Option<OpenTransaction> {
        self.transaction.as_ref().map(|transaction| OpenTransaction {
            aborted: transaction.invalidated,
            changed: transaction.modified.is_some(),
        })
    }

    /// The database and the schema that names without them are looked up in first (`current_database()`,
    /// `current_schema()`).
    pub fn current_names(&self) -> (String, String) {
        let database = self.routed_from.clone().unwrap_or_else(|| self.db.name.clone());
        (database, self.default_schema_setting())
    }

    /// What the connection holds now.
    pub fn session_state(&self) -> SessionState {
        // a transaction has its own copy of the temporary objects, which the databases it touched share
        let schema = self
            .transaction
            .as_ref()
            .and_then(|transaction| transaction.forks.first())
            .and_then(|(_, fork)| fork.catalog.get_schema(TEMP_SCHEMA))
            .unwrap_or_else(|| self.temp.clone());
        let temporary = schema.tables_and_views().into_iter().map(|entry| match entry {
            TableOrView::Table(table) => TemporaryEntry {
                name: table.name.clone(),
                columns: table
                    .logical_columns()
                    .iter()
                    .map(|column| TableDescriptionColumn {
                        name: column.name.to_string(),
                        ty: column.ty.clone(),
                        has_default: column
                            .definition
                            .is_some_and(|definition| definition.default_value.is_some()),
                    })
                    .collect(),
                rows: Some(table.row_count() as u64),
            },
            TableOrView::View(view) => TemporaryEntry {
                name: view.name.clone(),
                columns: Vec::new(),
                rows: None,
            },
        });
        SessionState {
            transaction: self.open_transaction(),
            temporary: temporary.collect(),
        }
    }

    /// A watch on what the connection holds, kept up to date by the streamed calls ([`Self::query_stream`]).
    pub fn watch_session(&mut self) -> SessionWatch {
        let watch = self.session_watch.get_or_insert_default().clone();
        watch.publish(self.session_state());
        watch
    }

    /// Tells the watch, if there is one, what the connection holds now.
    pub(crate) fn publish_session(&self) {
        if let Some(watch) = &self.session_watch {
            watch.publish(self.session_state());
        }
    }
}
