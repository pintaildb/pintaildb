//! The databases a statement reads besides its own.
//!
//! A statement has the lock of one database, the one it runs in, which is the one it writes. The others it reads as they
//! were when it first came to them, by a copy of their catalog, as a transaction does (`MetaTransaction::GetTransaction`):
//! what the optimizer knows of a table then holds for the rows that are read, whatever others commit meanwhile.
//!
//! The copy needs the other lock for a moment. Two statements that each write to one database and read the other could
//! wait for each other there, so nobody waits for it for good with a lock of its own ([`Wait`]).

use crate::DatabaseInstance;
use parking_lot::Mutex;
use pintaildb_common::{Error, ErrorKind, Result, interrupt};
use pintaildb_core::catalog::{Catalog, Fork};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How long a statement within another one waits for a database that somebody writes to.
const PATIENCE: Duration = Duration::from_secs(10);

/// What a statement does about a database that somebody writes to just then.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Wait {
    /// It has no lock, being in a transaction, and waits.
    Here,
    /// It has the lock of its own database: it gives up before anything of it ran ([`OtherDatabases::check`]), waits
    /// without a lock, and starts again.
    WithoutLocks,
    /// It is part of a statement that may have a lock and may have done something. It waits for some time and then fails.
    Shortly,
}

#[derive(Debug, Default)]
pub(crate) struct OtherDatabases {
    copies: Mutex<Vec<(Arc<DatabaseInstance>, Fork)>>,
    /// one that could not be copied, and whether the statement can start again
    busy: Mutex<Option<(Arc<DatabaseInstance>, bool)>>,
    /// that one, once the statement was not run for it
    refused: Mutex<Option<Arc<DatabaseInstance>>>,
    /// whether a plan of the statement ran: from then on it has done something, and can't start again
    began: AtomicBool,
    /// whether a statement of the connection runs
    running: AtomicBool,
    /// whether that is part of a statement of another connection
    within: AtomicBool,
}

impl OtherDatabases {
    /// A statement starts, `within` one of any connection or not. Whether it is no part of another one of this
    /// connection, so that [`Self::let_go`] follows it.
    pub(crate) fn start(&self, within: bool) -> bool {
        let first = !self.running.swap(true, Ordering::Relaxed);
        if first || !within {
            self.within.store(within, Ordering::Relaxed);
        }
        first
    }

    /// Whether the statement is part of one of another connection.
    pub(crate) fn is_within(&self) -> bool {
        self.within.load(Ordering::Relaxed)
    }

    /// The catalog of `database` as the statement of `connection` sees it.
    pub(crate) fn catalog_of(&self, database: &Arc<DatabaseInstance>, connection: u64, wait: Wait) -> Arc<Catalog> {
        let began = self.began.load(Ordering::Relaxed);
        let wait = if began && wait == Wait::WithoutLocks {
            Wait::Shortly
        } else {
            wait
        };
        let mut copies = self.copies.lock();
        if let Some((_, copy)) = copies.iter().find(|(other, _)| Arc::ptr_eq(other, database)) {
            return copy.catalog.clone();
        }
        // the statement does not run, so it need not wait for this one, nor again for each name in the busy one
        if self.busy.lock().is_some() {
            return database.catalog.clone();
        }
        let reading = match wait {
            Wait::Here => database.statements.read_while(&interrupt::check, None),
            Wait::WithoutLocks => Ok(database.statements.try_read()),
            Wait::Shortly => database.statements.read_while(&interrupt::check, Some(PATIENCE)),
        };
        let Ok(Some(_reading)) = reading else {
            // it is bound with this one, and then not run
            let again = wait == Wait::WithoutLocks;
            self.busy.lock().get_or_insert_with(|| (database.clone(), again));
            return database.catalog.clone();
        };
        let copy = Self::copy(database, connection);
        let catalog = copy.catalog.clone();
        copies.push((database.clone(), copy));
        catalog
    }

    /// With the lock of `database`, so that a DETACH of it sees who reads it.
    fn copy(database: &DatabaseInstance, connection: u64) -> Fork {
        database.transactions.lock().open.insert(connection);
        database.catalog.fork()
    }

    /// Comes before a plan of the statement runs: an error if it was bound to a database that others can change meanwhile.
    ///
    /// The statement may start again after that ([`Self::is_refused`]), as nothing of it is done. Binding only reads: rows
    /// are added, tables made, files of a COPY opened and sequences advanced by plans, of which none ran yet. What a
    /// statement does without a plan, such as making a view, never comes here, and so is never done twice.
    pub(crate) fn check(&self) -> Result<()> {
        self.refused.lock().take();
        let Some((database, again)) = self.busy.lock().take() else {
            self.began.store(true, Ordering::Relaxed);
            return Ok(());
        };
        interrupt::check()?;
        let error = format!(
            "Cannot read database \"{}\" now, as another connection is writing to it. Run the statement again.",
            database.name
        );
        if again && !self.began.load(Ordering::Relaxed) {
            *self.refused.lock() = Some(database);
        }
        Err(Error::new(ErrorKind::Transaction, error))
    }

    /// Whether [`Self::check`] kept the statement from running, and it can start again.
    pub(crate) fn is_refused(&self) -> bool {
        self.refused.lock().is_some()
    }

    /// Copies the database the statement was not run for once nobody writes to it. Whoever calls this has no lock. The
    /// copies there are stay, so that a statement starts again once for each database at most.
    pub(crate) fn wait_for_refused(&self, connection: u64) -> Result<()> {
        let Some(database) = self.refused.lock().take() else {
            return Ok(());
        };
        let Some(_reading) = database.statements.read_while(&interrupt::check, None)? else {
            return Ok(());
        };
        let copy = Self::copy(&database, connection);
        self.copies.lock().push((database.clone(), copy));
        Ok(())
    }

    /// The copies, for the transaction to keep.
    pub(crate) fn take(&self) -> Vec<(Arc<DatabaseInstance>, Fork)> {
        std::mem::take(&mut *self.copies.lock())
    }

    /// The statement has ended. Whether it read `home` as another database.
    pub(crate) fn let_go(&self, connection: u64, home: &Arc<DatabaseInstance>) -> bool {
        self.running.store(false, Ordering::Relaxed);
        self.began.store(false, Ordering::Relaxed);
        self.within.store(false, Ordering::Relaxed);
        self.busy.lock().take();
        self.refused.lock().take();
        let mut read_home = false;
        for (database, copy) in self.take() {
            drop(copy);
            database.transactions.lock().open.remove(&connection);
            read_home |= Arc::ptr_eq(&database, home);
        }
        read_home
    }
}
