//! The tables of a query as they were, once others may change them while it still runs.
//!
//! A query outside of a transaction reads the tables of the database themselves, and whoever changes them waits for it
//! to end. One whose result is streamed ends when its reader wants it to, so when somebody waits for it, it takes a
//! copy of the catalog, as a transaction does when it starts ([`Fork`]), and reads on from that. Nearly all queries end
//! without, as a copy costs more than a short query does.

use crate::catalog::{Catalog, Fork, TableCatalogEntry};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

/// What a query reads in place of the tables it was planned on, from when [`Self::take`] was called.
#[derive(Debug, Default)]
pub struct QuerySnapshot(OnceLock<Copies>);

#[derive(Debug)]
struct Copies {
    /// by the address of the table it is a copy of, which the fork keeps alive
    tables: HashMap<usize, Arc<TableCatalogEntry>>,
    /// what tells others that the rows it saw are still read
    _fork: Fork,
}

fn address(table: &Arc<TableCatalogEntry>) -> usize {
    Arc::as_ptr(table) as usize
}

impl QuerySnapshot {
    /// Copies the tables of `catalog` as they are. Whoever calls this keeps writers out, and no thread of the query is
    /// in the middle of reading a table.
    pub fn take(&self, catalog: &Arc<Catalog>) {
        self.0.get_or_init(|| {
            let fork = catalog.fork();
            let tables = fork
                .copies()
                .map(|(table, copy)| (address(table), copy.clone()))
                .collect();
            Copies { tables, _fork: fork }
        });
    }
}

thread_local! {
    static PLANNING: RefCell<Option<Arc<QuerySnapshot>>> = const { RefCell::new(None) };
}

/// Runs `f`, which makes the physical plan of a query, for that query to read by `snapshot`.
pub fn planning_with<T>(snapshot: Option<Arc<QuerySnapshot>>, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<Arc<QuerySnapshot>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            PLANNING.with(|planning| *planning.borrow_mut() = previous);
        }
    }
    let _restore = Restore(PLANNING.with(|planning| planning.replace(snapshot)));
    f()
}

/// The snapshot of the query a scan is made for: of the one being planned, or, for a plan made while a query runs (a
/// correlated subquery's, for each row), of the one that runs.
fn current() -> Option<Arc<QuerySnapshot>> {
    PLANNING
        .with(|planning| planning.borrow().clone())
        .or_else(|| super::temporary::current().snapshot())
}

/// The table of a scan: that of the database, or the query's copy of it once the query has one.
#[derive(Debug)]
pub struct ScannedTable {
    table: Arc<TableCatalogEntry>,
    snapshot: Option<Arc<QuerySnapshot>>,
    copy: OnceLock<Arc<TableCatalogEntry>>,
}

impl ScannedTable {
    pub fn new(table: Arc<TableCatalogEntry>) -> Self {
        Self {
            table,
            snapshot: current(),
            copy: OnceLock::new(),
        }
    }
}

impl std::ops::Deref for ScannedTable {
    type Target = Arc<TableCatalogEntry>;

    fn deref(&self) -> &Self::Target {
        let Some(copies) = self.snapshot.as_ref().and_then(|snapshot| snapshot.0.get()) else {
            return &self.table;
        };
        // a table of another database, which the copy isn't of, stays what it is
        self.copy
            .get_or_init(|| copies.tables.get(&address(&self.table)).unwrap_or(&self.table).clone())
    }
}
