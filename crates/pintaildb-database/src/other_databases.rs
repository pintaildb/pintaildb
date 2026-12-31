//! The databases a statement reads besides its own.
//!
//! A statement has the lock of one database, the one it runs in, which is the one it writes. The others it reads as they
//! were when it first came to them, by a copy of their catalog, as a transaction does (`MetaTransaction::GetTransaction`):
//! what the optimizer knows of a table then holds for the rows that are read, whatever others commit meanwhile.
//!
//! The copy needs the other lock for a moment. Two statements that each write to one database and read the other could
//! wait for each other there, so nobody waits for it for good with a lock of its own ([`Wait`]).

use crate::DatabaseInstance;
use crate::statement_lock::Reading;
use parking_lot::Mutex;
use pintaildb_common::interrupt::{self, InterruptHandle};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::catalog::{Catalog, Fork};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How long a statement that can't start again waits for a database that somebody writes to, with all the statements within
/// it. It waits as long again once it got one. As it gets each database once, their number bounds the whole wait.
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
    /// whether a statement of several that has ended read the connection's own database as another one
    read_home: AtomicBool,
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
        if let Some(copy) = self.copy_of(database) {
            return copy;
        }
        // a statement that runs this one writes to it, and nobody else can
        if database.statements.is_written_above() {
            return database.catalog.clone();
        }
        // the statement does not run, so it need not wait for this one, nor again for each name in the busy one
        if self.busy.lock().is_some() {
            return database.catalog.clone();
        }
        let reading = match wait {
            Wait::Here => database.statements.read_while(&interrupt::check, None),
            // (behind those who wait to write, or many such statements could keep them waiting)
            Wait::WithoutLocks => Ok(database.statements.try_read_in_turn()),
            Wait::Shortly => Self::read_shortly(database),
        };
        let Ok(Some(_reading)) = reading else {
            // it is bound with this one, and then not run
            let again = wait == Wait::WithoutLocks;
            self.busy.lock().get_or_insert_with(|| (database.clone(), again));
            return database.catalog.clone();
        };
        let copy = Self::copy(database, connection);
        let catalog = copy.catalog.clone();
        self.copies.lock().push((database.clone(), copy));
        catalog
    }

    /// The copy of `database`, if the statement has one: from then on it finds names there too, as others can drop or make
    /// what they name.
    pub(crate) fn copy_of(&self, database: &Arc<DatabaseInstance>) -> Option<Arc<Catalog>> {
        let copies = self.copies.lock();
        let (_, copy) = copies.iter().find(|(other, _)| Arc::ptr_eq(other, database))?;
        Some(copy.catalog.clone())
    }

    /// The lock to read `database`, for which the whole statement that runs on this thread waits as long as [`PATIENCE`].
    pub(crate) fn read_shortly(database: &DatabaseInstance) -> Result<Option<Reading<'_>>> {
        // (before those who wait to write, as they may wait for a statement that runs this one)
        if let Some(reading) = database.statements.try_read() {
            return Ok(Some(reading));
        }
        let outermost = interrupt::state().handle;
        let since = outermost
            .as_ref()
            .map_or_else(Instant::now, InterruptHandle::waits_since);
        let reading = database
            .statements
            .read_while(&interrupt::check, Some(PATIENCE.saturating_sub(since.elapsed())))?;
        if let (Some(_), Some(outermost)) = (&reading, outermost) {
            outermost.waits_no_more();
        }
        Ok(reading)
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
        let error = Self::is_busy(&database);
        if again && !self.began.load(Ordering::Relaxed) {
            *self.refused.lock() = Some(database);
        }
        Err(error)
    }

    /// The error of a statement that could not read `database`.
    pub(crate) fn is_busy(database: &DatabaseInstance) -> Error {
        let name = &database.name;
        Error::new(
            ErrorKind::Transaction,
            format!(
                "Cannot read database \"{name}\" now, as another connection is writing to it. Run the statement again."
            ),
        )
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

    /// Whether a plan that ran, or runs, reads the copies.
    pub(crate) fn is_read(&self) -> bool {
        self.began.load(Ordering::Relaxed) && !self.copies.lock().is_empty()
    }

    /// The copies, for the transaction to keep.
    pub(crate) fn take(&self) -> Vec<(Arc<DatabaseInstance>, Fork)> {
        std::mem::take(&mut *self.copies.lock())
    }

    /// The statement has ended. Whether it read `home` as another database.
    pub(crate) fn let_go(&self, connection: u64, home: &Arc<DatabaseInstance>) -> bool {
        self.next(connection, home);
        self.running.store(false, Ordering::Relaxed);
        self.within.store(false, Ordering::Relaxed);
        self.read_home.swap(false, Ordering::Relaxed)
    }

    /// One of the statements that a statement consists of has ended: the next one sees what it wrote, and what others did
    /// meanwhile.
    pub(crate) fn next(&self, connection: u64, home: &Arc<DatabaseInstance>) {
        self.began.store(false, Ordering::Relaxed);
        self.busy.lock().take();
        self.refused.lock().take();
        for (database, copy) in self.take() {
            drop(copy);
            database.transactions.lock().open.remove(&connection);
            if Arc::ptr_eq(&database, home) {
                self.read_home.store(true, Ordering::Relaxed);
            }
        }
    }
}
