//! The kernel: one connection, on a thread of its own, that runs the notebook's SQL.
//!
//! Every cell runs on the same connection, so what one cell sets up (`SET`, `USE`, temporary tables, a transaction)
//! the next one sees. A run hands its rows over as they are made ([`Connection::query_stream`]) through a channel of
//! a few chunks, so a result of millions of rows is never all in memory: the page reads the first rows, and later
//! rows as it scrolls ([`Kernel::page`]).
//!
//! The connection stays inside a query until its rows have all been read, so before the next run takes it, the
//! kernel reads the rest of the open result and keeps it: in memory up to [`Limits::memory`] for all kept results
//! together, then in a file of the result's own. Every cell's result can so be scrolled to its end after other cells
//! ran. A result that would write more than [`Limits::disk`] keeps the rows it has and is cut there (its query
//! stops); the page is told how many rows it kept.

use arrow_ipc::reader::StreamReader;
use arrow_ipc::writer::StreamWriter;
use pintaildb::arrow::array::{Array, RecordBatch, RecordBatchOptions, UInt64Array};
use pintaildb::arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use pintaildb::{
    Connection, Database, Error, ErrorKind, InterruptHandle, LogicalTypeId, SessionState, SessionWatch, StreamItem,
};
use pintaildb_common::types::TimeTz;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{BufReader, BufWriter};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How many chunks the query may run ahead of the reader.
const AHEAD: usize = 4;
/// The most rows one page may ask for.
pub const MAX_PAGE_ROWS: usize = 100_000;

/// How much the kernel keeps of results that other runs moved on from.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// bytes of rows held in memory, all kept results together; past it, a result's rows go to its file
    pub memory: usize,
    /// bytes one kept result may write to its file; past it, the result is cut
    pub disk: usize,
    /// bytes all kept results' files may hold together
    pub disk_total: usize,
    /// results kept; past it, the one read longest ago is dropped
    pub results: usize,
    /// how long the next run waits for the rest of a result to be read; past it, the result is cut, so a slow
    /// query never holds the notebook up for long
    pub time: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            memory: 256 << 20,
            disk: 1 << 30,
            disk_total: 4 << 30,
            results: 64,
            time: Duration::from_secs(5),
        }
    }
}

/// What the kernel thread sends a reader: the columns, then rows a batch at a time, then how the query ended.
enum Item {
    Columns(SchemaRef),
    Batch(RecordBatch),
    End(Result<(), Error>),
}

enum Job {
    Run {
        sql: String,
        /// where the items of the run go
        items: SyncSender<Item>,
    },
    /// go on with this connection in place of the one there is; says when that one is closed
    Connect(Box<Connection>, SyncSender<()>),
}

/// A result whose rows have not all been read, its query still on the connection.
struct Cursor {
    id: u64,
    /// the page's name for the run it is the result of, to stop it by
    run: Option<String>,
    schema: SchemaRef,
    items: Receiver<Item>,
    /// an item read ahead to see whether the rows had ended, to give out first
    pending: Option<Item>,
    /// rows given to the page so far
    given: u64,
}

/// How the rows of a kept result end.
enum Ending {
    Done,
    /// the query failed after the rows kept
    Failed(Error),
    /// the result was cut after this many rows (given before it was kept, and kept)
    Cut(u64),
}

/// The rest of a result, read off the connection when another run needed it.
struct Kept {
    schema: SchemaRef,
    /// rows in memory, given out first
    batches: VecDeque<RecordBatch>,
    /// bytes of `batches`
    memory: usize,
    /// the rows after `batches`, when the memory ran out
    spill: Option<Spill>,
    end: Ending,
    /// from the start of the run to its last row, or the cut
    elapsed: Duration,
    /// when it was last read, to drop the one read longest ago first
    used: u64,
    /// the rows of the result, from its first: all of them when it ends `Done`, else those before the end
    rows: u64,
}

/// Rows of a kept result written to a file of its own, as an Arrow IPC stream: written while it is kept, read as the
/// page asks for them. The file is removed with it.
struct Spill {
    path: PathBuf,
    /// bytes written
    bytes: usize,
    writer: Option<StreamWriter<BufWriter<File>>>,
    reader: Option<StreamReader<BufReader<File>>>,
}

impl Drop for Spill {
    fn drop(&mut self) {
        self.writer = None;
        self.reader = None;
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The results the page may still read.
#[derive(Default)]
struct Results {
    /// the result whose query the connection is inside, unless a page of it is being read
    live: Option<Cursor>,
    /// that result's id, also while a page of it is being read
    live_id: Option<u64>,
    /// the results kept, by id, except those being read
    kept: HashMap<u64, Kept>,
    /// results out of the table now: a page being read, or being kept. A page of one waits for it to come back.
    out: HashSet<u64>,
    /// results closed while out, dropped when they come back
    closed: HashSet<u64>,
    /// bytes of rows in memory of every kept result, those out included
    memory: usize,
    /// bytes in files of every kept result, those out included
    disk: usize,
    /// counts reads, for `Kept::used`
    clock: u64,
    /// the id of the latest run
    latest: u64,
}

impl Results {
    /// Lets go of `kept`'s memory and file.
    fn release(&mut self, kept: &Kept) {
        self.memory -= kept.memory;
        self.disk -= kept.spill.as_ref().map_or(0, |s| s.bytes);
    }

    /// Puts `kept` back, or drops it if it was closed while out; then drops the results read longest ago past
    /// `most`.
    fn put_back(&mut self, id: u64, mut kept: Kept, most: usize) {
        if self.closed.remove(&id) {
            self.release(&kept);
            return;
        }
        self.clock += 1;
        kept.used = self.clock;
        self.kept.insert(id, kept);
        while self.kept.len() > most {
            let Some(oldest) = self.kept.iter().min_by_key(|(_, k)| k.used).map(|(id, _)| *id) else {
                break;
            };
            if let Some(dropped) = self.kept.remove(&oldest) {
                self.release(&dropped);
            }
        }
    }
}

/// How long a full page waits to see whether its rows were the last: a result that ends exactly at a page's end is
/// then done at once, not after one more request for no rows.
const END_WAIT: Duration = Duration::from_millis(10);

/// The most stops kept for runs that haven't asked for their turn.
const MAX_STOPPED: usize = 256;

/// Some rows of a result.
pub struct Page {
    /// the id to ask for the next page with; the same for every page of one run
    pub id: u64,
    pub schema: SchemaRef,
    pub batches: Vec<RecordBatch>,
    /// whether these are the last rows
    pub done: bool,
    /// from the start of the run to this page
    pub elapsed: Duration,
}

/// Why a run or a page failed.
pub enum Failure {
    /// the SQL failed: the engine's error
    Sql(Error),
    /// the result was closed or never existed
    Gone,
    /// the result was cut after this many rows when another run took the connection: it was larger than the kernel
    /// keeps
    Cut(u64),
    /// the kernel thread has stopped
    Stopped,
}

/// Whose turn it is on the connection: runs go one at a time, in the order they came.
#[derive(Default)]
struct Turns {
    busy: bool,
    /// the server is stopping: no run gets a turn any more
    closing: bool,
    /// the session is being restarted: no run gets a turn until it has
    restarting: bool,
    /// how often it was: a run that has waited since before the last one doesn't get its turn
    restarts: u64,
    /// the run on the connection now, by the page's name for it
    current: Option<String>,
    /// the run on the connection is keeping the result before it, and hasn't sent its query yet
    keeping: bool,
    /// runs waiting for their turn
    waiting: HashSet<String>,
    /// runs stopped before their query: waiting, not asked for yet (the stop came first, or came between two
    /// statements of a run that runs several, such as a run cell's), or keeping the result before them
    stopped: HashSet<String>,
}

pub struct Kernel {
    jobs: Mutex<std::sync::mpsc::Sender<Job>>,
    /// of the connection the kernel thread has now
    interrupt: Mutex<InterruptHandle>,
    /// what that connection holds: its transaction and temporary tables
    session: Mutex<SessionWatch>,
    turns: Mutex<Turns>,
    /// rings when a turn ends or a waiting run is stopped
    turn_ended: Condvar,
    results: Mutex<Results>,
    /// rings when a result comes back from being read or kept
    returned: Condvar,
    /// when each run whose query is on the connection started, for the elapsed time of its pages
    started: Mutex<HashMap<u64, Instant>>,
    limits: Limits,
    /// where kept results' files go; made when the first is written, removed with the kernel
    spill_dir: PathBuf,
    /// the kernel thread, which owns the connection
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Kernel {
    /// Connects to `database` and starts the kernel thread.
    pub fn start(database: &Database) -> pintaildb::Result<Self> {
        Self::start_with(database, Limits::default())
    }

    /// [`Kernel::start`], keeping results within `limits`.
    pub fn start_with(database: &Database, limits: Limits) -> pintaildb::Result<Self> {
        let mut connection = database.connect()?;
        let session = connection.watch_session();
        let interrupt = connection.interrupt_handle();
        let (jobs, receiver) = std::sync::mpsc::channel::<Job>();
        let thread = std::thread::Builder::new()
            .name("pintail-notebook-kernel".into())
            .spawn(move || serve_jobs(connection, receiver))
            .map_err(|e| Error::new(ErrorKind::Io, format!("cannot start the kernel thread: {e}")))?;
        static KERNELS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let number = KERNELS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let spill_dir = std::env::temp_dir().join(format!("pintaildb-notebook-{}-{number}", std::process::id()));
        Ok(Kernel {
            jobs: Mutex::new(jobs),
            interrupt: Mutex::new(interrupt),
            session: Mutex::new(session),
            turns: Mutex::new(Turns::default()),
            turn_ended: Condvar::new(),
            results: Mutex::new(Results::default()),
            returned: Condvar::new(),
            started: Mutex::new(HashMap::new()),
            limits,
            spill_dir,
            thread: Some(thread),
        })
    }

    /// Runs `sql` (one or more statements; the last one's rows are the result) and returns its first `rows` rows.
    /// Keeps the rest of the result before it. Blocks until those rows are there or the query ends.
    pub fn run(&self, sql: &str, rows: usize) -> Result<Page, Failure> {
        self.run_as(sql, rows, None)
    }

    /// [`Kernel::run`] for the run the page calls `run`, which [`Kernel::cancel`] can then stop by that name, while
    /// it waits for its turn too. The time of its pages counts from when it asked, its wait included.
    pub fn run_as(&self, sql: &str, rows: usize, run: Option<&str>) -> Result<Page, Failure> {
        let started = Instant::now();
        let _turn = self.take_turn(run)?;
        // the connection is still inside the last run's query while its result is open: read the rest of it first
        lock(&self.turns).keeping = true;
        self.keep_live();
        let stopped = {
            let mut turns = lock(&self.turns);
            turns.keeping = false;
            run.is_some_and(|run| turns.stopped.remove(run))
        };
        if stopped {
            // the stop interrupted the kept query, or comes too late to: this run's query is not to see it
            lock(&self.interrupt).clear();
            return Err(Failure::Sql(Error::new(ErrorKind::Interrupt, "Interrupted!")));
        }
        let id = {
            let mut results = lock(&self.results);
            results.latest += 1;
            results.latest
        };
        let (sender, items) = sync_channel(AHEAD);
        lock(&self.jobs)
            .send(Job::Run {
                sql: sql.to_string(),
                items: sender,
            })
            .map_err(|_| Failure::Stopped)?;
        let schema = match items.recv() {
            Ok(Item::Columns(schema)) => schema,
            Ok(Item::End(Err(error))) => return Err(Failure::Sql(error)),
            Ok(Item::End(Ok(()))) => Arc::new(Schema::empty()),
            Ok(Item::Batch(_)) | Err(_) => return Err(Failure::Stopped),
        };
        let cursor = Cursor {
            id,
            run: run.map(str::to_string),
            schema,
            items,
            pending: None,
            given: 0,
        };
        lock(&self.started).insert(id, started);
        {
            let mut results = lock(&self.results);
            results.live_id = Some(id);
            results.out.insert(id);
        }
        self.read_live(cursor, rows)
    }

    /// Reads the rest of result `id`, when it is the open one, into a kept result, as the next run would ([`Limits`]),
    /// and says how many rows the result has: all of them (`true`), or as many as the limits let it keep (`false`).
    /// `None` when there is no such result.
    pub fn keep_rest(&self, id: u64) -> Option<(u64, bool)> {
        // the turn, as a run takes it: no run opens a result meanwhile, which would be kept in place of this one
        let _turn = self.take_turn(None).ok()?;
        if lock(&self.results).live_id == Some(id) {
            lock(&self.turns).keeping = true;
            self.keep_live();
            lock(&self.turns).keeping = false;
        }
        let results = lock(&self.results);
        let kept = results.kept.get(&id)?;
        Some((kept.rows, matches!(kept.end, Ending::Done)))
    }

    /// The next `rows` rows of result `id`: the open one, or one kept.
    pub fn page(&self, id: u64, rows: usize) -> Result<Page, Failure> {
        enum Taken {
            Live(Cursor),
            Kept(Box<Kept>),
        }
        let taken = {
            let mut results = lock(&self.results);
            while results.out.contains(&id) {
                results = self.returned.wait(results).unwrap_or_else(|p| p.into_inner());
            }
            let taken = if results.live_id == Some(id) {
                match results.live.take() {
                    Some(cursor) => Taken::Live(cursor),
                    None => return Err(Failure::Gone),
                }
            } else {
                match results.kept.remove(&id) {
                    Some(kept) => Taken::Kept(Box::new(kept)),
                    None => return Err(Failure::Gone),
                }
            };
            results.out.insert(id);
            taken
        };
        match taken {
            Taken::Live(cursor) => self.read_live(cursor, rows),
            Taken::Kept(kept) => self.read_kept(id, *kept, rows),
        }
    }

    /// Closes result `id`, open or kept; the query behind an open one stops.
    pub fn close(&self, id: u64) {
        // what is dropped goes after the lock: an open result's query stops, a kept one's file is removed
        let mut live = None;
        let mut kept = None;
        {
            let mut results = lock(&self.results);
            if results.out.contains(&id) {
                // being read or kept: dropped when it comes back
                results.closed.insert(id);
                return;
            }
            if results.live_id == Some(id) {
                results.live_id = None;
                lock(&self.started).remove(&id);
                live = results.live.take();
            } else {
                kept = results.kept.remove(&id);
                if let Some(kept) = &kept {
                    results.release(kept);
                }
            }
        }
        drop((live, kept));
    }

    /// What the connection holds, as the run that has it left it: its open transaction and its temporary tables. Never
    /// waits for a query, nor closes a result.
    pub fn session(&self) -> SessionState {
        lock(&self.session).state()
    }

    /// Whether a run or a restart has the connection.
    pub(crate) fn busy(&self) -> bool {
        lock(&self.turns).busy
    }

    /// Stops the query that is running, with an `INTERRUPT` error.
    pub fn cancel(&self) {
        lock(&self.interrupt).interrupt();
    }

    /// Stops the run the page calls `run`: the query, if it is that run's (running, or still giving rows); its
    /// turn, if it is waiting for one, or when it asks for one, if it hasn't yet. Any other run goes on. The rows of
    /// a result already kept stay.
    pub fn cancel_run(&self, run: &str) {
        let mut turns = lock(&self.turns);
        if turns.current.as_deref() == Some(run) {
            if turns.keeping {
                // its query isn't sent yet: the stop also cuts the result being kept, which it waits for
                turns.stopped.insert(run.to_string());
            }
            lock(&self.interrupt).interrupt();
        } else if turns.waiting.contains(run) {
            turns.stopped.insert(run.to_string());
            self.turn_ended.notify_all();
        } else if lock(&self.results)
            .live
            .as_ref()
            .is_some_and(|c| c.run.as_deref() == Some(run))
        {
            // its first page was read, and it is still making rows: closing the result ends the query
            lock(&self.interrupt).interrupt();
        } else {
            // not here yet, or between two of its statements: its next turn is refused. A stop that comes after
            // its run has ended is never read; the few such are let go now and then.
            if turns.stopped.len() >= MAX_STOPPED {
                turns.stopped.clear();
            }
            turns.stopped.insert(run.to_string());
        }
    }

    /// Closes the open result, whichever it is; its query stops.
    pub fn close_open(&self) {
        let live = {
            let mut results = lock(&self.results);
            match results.live_id {
                Some(id) if results.out.contains(&id) => {
                    results.closed.insert(id);
                    None
                }
                Some(id) => {
                    results.live_id = None;
                    lock(&self.started).remove(&id);
                    results.live.take()
                }
                None => None,
            }
        };
        drop(live);
    }

    /// Stops the query that is running and closes every result; the runs waiting for a turn, and any later ones,
    /// fail.
    pub fn stop(&self) {
        lock(&self.turns).closing = true;
        self.turn_ended.notify_all();
        self.cancel();
        self.close_all();
    }

    /// Starts the session again on a new connection to `database`, with `setup` run on it first: what the runs so far
    /// set up is gone (settings, temporary tables and views, an open transaction, which is rolled back). The query
    /// that is running stops, every result closes, and the runs waiting for a turn fail as if stopped. When the new
    /// connection can't be made, everything stays as it was.
    pub fn restart(&self, database: &Database, setup: Option<&str>) -> Result<(), Failure> {
        // how often to stop the query again: a stop that comes before its query starts may be lost
        const AGAIN: Duration = Duration::from_millis(50);
        let mut connection = database.connect().map_err(Failure::Sql)?;
        if let Some(setup) = setup {
            connection.query(setup).map_err(Failure::Sql)?;
        }
        let interrupt = connection.interrupt_handle();
        let session = connection.watch_session();
        let mut turns = lock(&self.turns);
        while turns.restarting && !turns.closing {
            turns = self.turn_ended.wait(turns).unwrap_or_else(|p| p.into_inner());
        }
        if turns.closing {
            return Err(Failure::Stopped);
        }
        turns.restarting = true;
        turns.restarts += 1;
        // a run of several statements doesn't go on in the new session with those left
        if let Some(run) = turns.current.clone() {
            turns.stopped.insert(run);
        }
        self.turn_ended.notify_all();
        while turns.busy {
            self.cancel();
            turns = self
                .turn_ended
                .wait_timeout(turns, AGAIN)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        turns.busy = true;
        drop(turns);
        // from here to its end the turn is the restart's
        let _turn = Turn { kernel: self };
        self.close_all();
        let (closed, done) = sync_channel(1);
        // fails only when the kernel thread is gone, which drops `closed` too: the wait below then ends
        let _ = lock(&self.jobs).send(Job::Connect(Box::new(connection), closed));
        let ended = loop {
            // a page being read may still hold the old query
            self.cancel();
            match done.recv_timeout(AGAIN) {
                Ok(()) => {
                    *lock(&self.interrupt) = interrupt;
                    *lock(&self.session) = session;
                    break Ok(());
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break Err(Failure::Stopped),
            }
        };
        lock(&self.turns).restarting = false;
        ended
    }

    /// Closes every result, the open one and those kept.
    fn close_all(&self) {
        self.close_open();
        let kept: Vec<Kept> = {
            let mut results = lock(&self.results);
            let out: Vec<u64> = results.out.iter().copied().collect();
            results.closed.extend(out);
            let kept: Vec<Kept> = results.kept.drain().map(|(_, k)| k).collect();
            for k in &kept {
                results.release(k);
            }
            kept
        };
        drop(kept);
    }

    /// How many bytes of kept results are in memory and in files now.
    pub fn kept_bytes(&self) -> (usize, usize) {
        let results = lock(&self.results);
        (results.memory, results.disk)
    }

    /// Waits for the connection; fails with an `INTERRUPT` error when `run` is stopped while it waits.
    fn take_turn(&self, run: Option<&str>) -> Result<Turn<'_>, Failure> {
        let mut turns = lock(&self.turns);
        if let Some(run) = run {
            turns.waiting.insert(run.to_string());
        }
        let restarts = turns.restarts;
        loop {
            if turns.restarts != restarts {
                if let Some(run) = run {
                    turns.waiting.remove(run);
                }
                return Err(Failure::Sql(Error::new(
                    ErrorKind::Interrupt,
                    "The session was restarted",
                )));
            }
            if turns.closing {
                if let Some(run) = run {
                    turns.waiting.remove(run);
                }
                return Err(Failure::Stopped);
            }
            if let Some(run) = run
                && turns.stopped.remove(run)
            {
                turns.waiting.remove(run);
                return Err(Failure::Sql(Error::new(ErrorKind::Interrupt, "Interrupted!")));
            }
            if !turns.busy && !turns.restarting {
                break;
            }
            turns = self.turn_ended.wait(turns).unwrap_or_else(|p| p.into_inner());
        }
        if let Some(run) = run {
            turns.waiting.remove(run);
        }
        turns.busy = true;
        turns.current = run.map(str::to_string);
        Ok(Turn { kernel: self })
    }

    /// Reads the rest of the open result, if there is one, so the connection is free, and keeps it for the page.
    /// Called with the turn held, so no other run can open a result meanwhile.
    fn keep_live(&self) {
        let cursor = {
            let mut results = lock(&self.results);
            loop {
                match results.live_id {
                    None => return,
                    // a page of it is being read: it comes back when that's done
                    Some(id) if results.out.contains(&id) => {
                        results = self.returned.wait(results).unwrap_or_else(|p| p.into_inner());
                    }
                    Some(_) => break,
                }
            }
            results.live_id = None;
            let Some(cursor) = results.live.take() else {
                return;
            };
            results.out.insert(cursor.id);
            cursor
        };
        let id = cursor.id;
        let kept = self.keep(cursor);
        let mut results = lock(&self.results);
        results.out.remove(&id);
        results.put_back(id, kept, self.limits.results);
        self.returned.notify_all();
    }

    /// Reads every row left of `cursor` into a [`Kept`], to its end, an error, or the limits.
    fn keep(&self, mut cursor: Cursor) -> Kept {
        let started = lock(&self.started).remove(&cursor.id);
        let mut kept = Kept {
            schema: cursor.schema.clone(),
            batches: VecDeque::new(),
            memory: 0,
            spill: None,
            end: Ending::Done,
            elapsed: Duration::ZERO,
            used: 0,
            rows: 0,
        };
        let given = cursor.given;
        let mut rows = given;
        let deadline = Instant::now() + self.limits.time;
        loop {
            let item = match cursor.pending.take() {
                Some(item) => Ok(item),
                None => match cursor
                    .items
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                {
                    Ok(item) => Ok(item),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        kept.end = Ending::Cut(rows);
                        break;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(()),
                },
            };
            match item {
                Ok(Item::Batch(batch)) => {
                    let count = batch.num_rows() as u64;
                    if !self.hold(cursor.id, &mut kept, batch) {
                        kept.end = Ending::Cut(rows);
                        break;
                    }
                    rows += count;
                }
                Ok(Item::End(Ok(()))) => break,
                // stopped while kept
                Ok(Item::End(Err(error))) if error.kind == ErrorKind::Interrupt => {
                    kept.end = Ending::Cut(rows);
                    break;
                }
                Ok(Item::End(Err(error))) => {
                    kept.end = Ending::Failed(error);
                    break;
                }
                Ok(Item::Columns(_)) | Err(_) => {
                    kept.end = Ending::Failed(Error::new(ErrorKind::Internal, "the kernel thread stopped"));
                    break;
                }
            }
        }
        kept.elapsed = started.map(|s| s.elapsed()).unwrap_or_default();
        kept.rows = rows;
        // a cut result's query stops here, as the kernel thread finds no one to send its rows to
        drop(cursor);
        if let Some(spill) = &mut kept.spill
            && let Some(mut writer) = spill.writer.take()
            && writer.finish().is_err()
        {
            // the file's rows can't be read back: the result ends where the memory did
            let rows_in_memory = given + kept.batches.iter().map(|b| b.num_rows() as u64).sum::<u64>();
            let mut results = lock(&self.results);
            results.disk -= spill.bytes;
            drop(results);
            kept.spill = None;
            kept.end = Ending::Cut(rows_in_memory);
            kept.rows = rows_in_memory;
        }
        kept
    }

    /// Keeps `batch` of result `id` in memory, or in its file once the memory is used up; false when the limits
    /// leave no room for it.
    fn hold(&self, id: u64, kept: &mut Kept, batch: RecordBatch) -> bool {
        let size = batch.get_array_memory_size();
        {
            let mut results = lock(&self.results);
            if kept.spill.is_none() && results.memory + size <= self.limits.memory {
                results.memory += size;
                kept.memory += size;
                kept.batches.push_back(batch);
                return true;
            }
            let written = kept.spill.as_ref().map_or(0, |s| s.bytes);
            if written + size > self.limits.disk || results.disk + size > self.limits.disk_total {
                return false;
            }
        }
        if kept.spill.is_none() {
            let path = self.spill_dir.join(format!("{id}.arrows"));
            let writer = std::fs::create_dir_all(&self.spill_dir)
                .and_then(|()| File::create(&path))
                .ok()
                .and_then(|file| StreamWriter::try_new(BufWriter::new(file), &kept.schema).ok());
            let Some(writer) = writer else {
                let _ = std::fs::remove_file(&path);
                return false;
            };
            kept.spill = Some(Spill {
                path,
                bytes: 0,
                writer: Some(writer),
                reader: None,
            });
        }
        let Some(spill) = kept.spill.as_mut() else {
            return false;
        };
        let Some(writer) = spill.writer.as_mut() else {
            return false;
        };
        if writer.write(&batch).is_err() {
            return false;
        }
        spill.bytes += size;
        lock(&self.results).disk += size;
        true
    }

    /// Reads up to `rows` rows of the open result; keeps it open if the result goes on.
    fn read_live(&self, mut cursor: Cursor, rows: usize) -> Result<Page, Failure> {
        let id = cursor.id;
        let schema = cursor.schema.clone();
        let read = Self::pull(&mut cursor, rows);
        let done = !matches!(read, Ok((_, false)));
        let elapsed = {
            let mut started = lock(&self.started);
            let elapsed = started.get(&id).map(Instant::elapsed).unwrap_or_default();
            if done {
                started.remove(&id);
            }
            elapsed
        };
        let dropped = {
            let mut results = lock(&self.results);
            results.out.remove(&id);
            let closed = results.closed.remove(&id);
            let dropped = if done || closed {
                if results.live_id == Some(id) {
                    results.live_id = None;
                }
                Some(cursor)
            } else {
                results.live = Some(cursor);
                None
            };
            self.returned.notify_all();
            dropped
        };
        if dropped.is_some() {
            lock(&self.started).remove(&id);
        }
        // a closed result's query stops as its cursor goes
        drop(dropped);
        let (batches, done) = read?;
        Ok(Page {
            id,
            schema,
            batches,
            done,
            elapsed,
        })
    }

    /// Up to `rows` rows off `cursor`, and whether they were the last.
    fn pull(cursor: &mut Cursor, rows: usize) -> Result<(Vec<RecordBatch>, bool), Failure> {
        let rows = rows.clamp(1, MAX_PAGE_ROWS);
        let mut batches = Vec::new();
        let mut read = 0;
        while read < rows {
            let item = match cursor.pending.take() {
                Some(item) => Ok(item),
                None => cursor.items.recv(),
            };
            match item {
                Ok(Item::Batch(batch)) => {
                    read += batch.num_rows();
                    batches.push(batch);
                }
                Ok(Item::End(Ok(()))) => {
                    cursor.given += read as u64;
                    return Ok((batches, true));
                }
                Ok(Item::End(Err(error))) => return Err(Failure::Sql(error)),
                Ok(Item::Columns(_)) | Err(_) => return Err(Failure::Stopped),
            }
        }
        cursor.given += read as u64;
        match cursor.items.recv_timeout(END_WAIT) {
            Ok(Item::End(Ok(()))) => return Ok((batches, true)),
            Ok(item) => cursor.pending = Some(item),
            // still running, or gone: the next page says which
            Err(_) => {}
        }
        Ok((batches, false))
    }

    /// Reads up to `rows` rows of the kept result `id`, taken out of the table; puts it back if rows are left.
    fn read_kept(&self, id: u64, mut kept: Kept, rows: usize) -> Result<Page, Failure> {
        let rows = rows.clamp(1, MAX_PAGE_ROWS);
        let mut batches = Vec::new();
        let mut read = 0;
        let mut freed = 0;
        let mut unspilled = 0;
        while read < rows {
            match Self::next_kept(&mut kept, &mut freed, &mut unspilled) {
                Some(batch) => {
                    read += batch.num_rows();
                    batches.push(batch);
                }
                None => break,
            }
        }
        // look one batch ahead, so a result that ends at a page's end is done with that page
        let mut reloaded = 0;
        if kept.batches.is_empty()
            && kept.spill.is_some()
            && let Some(batch) = Self::next_kept(&mut kept, &mut freed, &mut unspilled)
        {
            reloaded = batch.get_array_memory_size();
            kept.memory += reloaded;
            kept.batches.push_front(batch);
        }
        let empty = kept.batches.is_empty() && kept.spill.is_none();
        let outcome = match (&kept.end, empty) {
            (Ending::Done, true) => Ok(true),
            (_, false) => Ok(false),
            // the rows end in an error or the cut: give the rows first, and the end with the next page
            (_, true) if !batches.is_empty() => Ok(false),
            (Ending::Failed(error), true) => Err(Failure::Sql(error.clone())),
            (Ending::Cut(rows), true) => Err(Failure::Cut(*rows)),
        };
        let finished = !matches!(outcome, Ok(false));
        let schema = kept.schema.clone();
        let elapsed = kept.elapsed;
        {
            let mut results = lock(&self.results);
            results.memory = results.memory + reloaded - freed;
            results.disk -= unspilled;
            results.out.remove(&id);
            if finished {
                results.closed.remove(&id);
                results.release(&kept);
            } else {
                results.put_back(id, kept, self.limits.results);
            }
            self.returned.notify_all();
        }
        let done = outcome?;
        Ok(Page {
            id,
            schema,
            batches,
            done,
            elapsed,
        })
    }

    /// The next batch of a kept result: from memory, then from its file. Counts the memory it frees in `freed`, and
    /// the file's bytes in `unspilled` once it has been read to its end and removed.
    fn next_kept(kept: &mut Kept, freed: &mut usize, unspilled: &mut usize) -> Option<RecordBatch> {
        if let Some(batch) = kept.batches.pop_front() {
            let size = batch.get_array_memory_size();
            kept.memory -= size;
            *freed += size;
            return Some(batch);
        }
        let spill = kept.spill.as_mut()?;
        if spill.reader.is_none() {
            let reader = File::open(&spill.path)
                .ok()
                .and_then(|file| StreamReader::try_new(BufReader::new(file), None).ok());
            match reader {
                Some(reader) => spill.reader = Some(reader),
                None => {
                    Self::lose_spill(kept, unspilled);
                    return None;
                }
            }
        }
        match spill.reader.as_mut().and_then(Iterator::next) {
            Some(Ok(batch)) => Some(batch),
            Some(Err(error)) => {
                Self::lose_spill(kept, unspilled);
                kept.end = Ending::Failed(Error::new(ErrorKind::Io, format!("cannot read the kept rows: {error}")));
                None
            }
            None => {
                if let Some(spill) = kept.spill.take() {
                    *unspilled += spill.bytes;
                }
                None
            }
        }
    }

    fn lose_spill(kept: &mut Kept, unspilled: &mut usize) {
        if let Some(spill) = kept.spill.take() {
            *unspilled += spill.bytes;
        }
        if matches!(kept.end, Ending::Done) {
            kept.end = Ending::Failed(Error::new(ErrorKind::Io, "cannot read the kept rows back"));
        }
    }
}

impl Drop for Kernel {
    /// Waits for the kernel thread, so the connection is closed, and the database file with it if it was the last,
    /// once the kernel is gone. Removes the kept results' files.
    fn drop(&mut self) {
        self.stop();
        // the thread ends when there is nothing left to send it jobs
        *lock(&self.jobs) = std::sync::mpsc::channel().0;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_dir_all(&self.spill_dir);
    }
}

/// A run's turn on the connection; the next run's comes when it ends.
struct Turn<'a> {
    kernel: &'a Kernel,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut turns = lock(&self.kernel.turns);
        turns.busy = false;
        turns.current = None;
        self.kernel.turn_ended.notify_all();
    }
}

/// The kernel thread: runs each job's SQL and sends its items, until the server drops the job sender.
fn serve_jobs(mut connection: Connection, jobs: Receiver<Job>) {
    for job in jobs {
        let (sql, items) = match job {
            Job::Run { sql, items } => (sql, items),
            Job::Connect(new, closed) => {
                // the old one closes here, and what it hadn't committed is rolled back
                connection = *new;
                let _ = closed.send(());
                continue;
            }
        };
        // the schema the rows are made in, and the one the page gets
        let mut columns: Option<(SchemaRef, SchemaRef, Vec<pintaildb::LogicalType>)> = None;
        let result = connection.query_stream(&sql, |item| {
            match item {
                StreamItem::Columns { names, types } => {
                    let made = Arc::new(pintaildb::arrow_schema_of(&names, &types));
                    let schema = Arc::new(typed_schema(&made, &types));
                    send(&items, Item::Columns(schema.clone()))?;
                    columns = Some((made, schema, types));
                }
                StreamItem::Chunk(mut chunk) => {
                    let Some((made, schema, types)) = &columns else {
                        return Err(Error::new(ErrorKind::Internal, "rows came before their columns"));
                    };
                    let batch = if types.iter().any(|ty| ty.id() == LogicalTypeId::TimeTz) {
                        let batch = pintaildb::chunk_batch(&mut chunk, made, types)?;
                        with_offsets(batch, &chunk, schema, types)?
                    } else {
                        pintaildb::chunk_batch(&mut chunk, schema, types)?
                    };
                    send(&items, Item::Batch(batch))?;
                }
            }
            Ok(())
        });
        // the reader may be gone (the result was closed), and then nobody waits for the end
        let _ = items.send(Item::End(result));
    }
}

fn send(items: &SyncSender<Item>, item: Item) -> pintaildb::Result<()> {
    // an error here stops the query: the reader closed the result
    items
        .send(item)
        .map_err(|_| Error::new(ErrorKind::Interrupt, "the result was closed"))
}

/// The Arrow schema of the columns, each field carrying its PintailDB type as `pintaildb.type`, for the grid's
/// column heads (Arrow has no VARCHAR or HUGEINT of its own). A TIMETZ column goes as its 64 bits (UInt64): Arrow's
/// TIME has no offset, so the export keeps only the time of day, and the page decodes both from the bits.
fn typed_schema(made: &Schema, types: &[pintaildb::LogicalType]) -> Schema {
    let fields: Vec<Field> = made
        .fields()
        .iter()
        .zip(types)
        .map(|(field, ty)| {
            let mut metadata = field.metadata().clone();
            metadata.insert("pintaildb.type".to_string(), ty.to_string());
            let field = field.as_ref().clone().with_metadata(metadata);
            if ty.id() == LogicalTypeId::TimeTz {
                field.with_data_type(DataType::UInt64)
            } else {
                field
            }
        })
        .collect();
    Schema::new(fields)
}

/// `batch` with its TIMETZ columns as the bits of `chunk` (flat after `chunk_batch`), in `schema`.
fn with_offsets(
    batch: RecordBatch,
    chunk: &pintaildb::DataChunk,
    schema: &SchemaRef,
    types: &[pintaildb::LogicalType],
) -> pintaildb::Result<RecordBatch> {
    let rows = batch.num_rows();
    let mut arrays = batch.columns().to_vec();
    for (index, ty) in types.iter().enumerate() {
        if ty.id() == LogicalTypeId::TimeTz {
            let bits: Vec<u64> = chunk.column(index).data::<TimeTz>()[..rows]
                .iter()
                .map(|t| t.0)
                .collect();
            let nulls = arrays[index].logical_nulls();
            arrays[index] = Arc::new(UInt64Array::new(bits.into(), nulls));
        }
    }
    RecordBatch::try_new_with_options(
        schema.clone(),
        arrays,
        &RecordBatchOptions::new().with_row_count(Some(rows)),
    )
    .map_err(|e| Error::new(ErrorKind::Conversion, e.to_string()))
}

/// A lock that a panicked holder doesn't make unusable: what it guards stays consistent between statements.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pintaildb::arrow::array::Int64Array;

    fn kernel(limits: Limits) -> (Database, Kernel) {
        let database = Database::open_in_memory().unwrap();
        let kernel = Kernel::start_with(&database, limits).unwrap();
        (database, kernel)
    }

    fn values(page: &Page) -> Vec<i64> {
        page.batches
            .iter()
            .flat_map(|b| {
                let column = b.column(0).as_any().downcast_ref::<Int64Array>().unwrap();
                column.values().to_vec()
            })
            .collect()
    }

    fn ok(result: Result<Page, Failure>) -> Page {
        match result {
            Ok(page) => page,
            Err(Failure::Sql(e)) => panic!("{}", e.message),
            Err(Failure::Gone) => panic!("gone"),
            Err(Failure::Cut(rows)) => panic!("cut after {rows}"),
            Err(Failure::Stopped) => panic!("stopped"),
        }
    }

    /// Reads result `id` from `next` to its end, checking every row is the one after the last; the rows read.
    fn read_to_end(kernel: &Kernel, id: u64, mut next: i64) -> Result<i64, Failure> {
        loop {
            let page = kernel.page(id, 7000)?;
            for value in values(&page) {
                assert_eq!(value, next);
                next += 1;
            }
            if page.done {
                return Ok(next);
            }
        }
    }

    #[test]
    fn a_result_is_kept_in_memory_when_another_runs() {
        let (_db, kernel) = kernel(Limits::default());
        let first = ok(kernel.run("SELECT range FROM range(100000)", 10));
        assert!(!first.done);
        let read = values(&first).len() as i64;
        let second = ok(kernel.run("SELECT range FROM range(50000)", 10));
        // the newer one is open, the older one kept: both read on, in either order
        assert_eq!(
            read_to_end(&kernel, second.id, values(&second).len() as i64).ok(),
            Some(50000)
        );
        assert!(kernel.kept_bytes().0 > 0);
        assert_eq!(read_to_end(&kernel, first.id, read).ok(), Some(100000));
        assert_eq!(kernel.kept_bytes(), (0, 0));
        assert!(matches!(kernel.page(first.id, 10), Err(Failure::Gone)));
    }

    #[test]
    fn a_restart_forgets_the_session_and_keeps_the_database() {
        let (db, kernel) = kernel(Limits::default());
        ok(kernel.run("CREATE TABLE kept AS SELECT 1::BIGINT AS a", 10));
        ok(kernel.run("CREATE TEMP TABLE gone AS SELECT 1::BIGINT AS a", 10));
        ok(kernel.run("BEGIN", 10));
        ok(kernel.run("INSERT INTO kept VALUES (2)", 10));
        let kept = ok(kernel.run("SELECT range FROM range(100000)", 10));
        let open = ok(kernel.run("SELECT range FROM range(100000)", 10));
        assert!(kernel.restart(&db, Some("SET VARIABLE v = 7::BIGINT")).is_ok());
        assert_eq!(kernel.kept_bytes(), (0, 0));
        for id in [kept.id, open.id] {
            assert!(matches!(kernel.page(id, 10), Err(Failure::Gone)));
        }
        assert!(matches!(kernel.run("FROM gone", 10), Err(Failure::Sql(_))));
        // the INSERT wasn't committed; the setup ran; results go on being numbered
        let now = ok(kernel.run("SELECT count(*) + getvariable('v') FROM kept", 10));
        assert_eq!(values(&now), [8]);
        assert!(now.id > open.id);
        // a session that can't be made leaves the one there is
        ok(kernel.run("SET VARIABLE v = 1::BIGINT", 10));
        assert!(kernel.restart(&db, Some("no SQL")).is_err());
        assert_eq!(values(&ok(kernel.run("SELECT getvariable('v')", 10))), [1]);
    }

    #[test]
    fn the_session_is_told_while_a_result_is_open() {
        let (db, kernel) = kernel(Limits::default());
        assert!(kernel.session().transaction.is_none() && kernel.session().temporary.is_empty());
        // the query after them still has the connection
        let page = ok(kernel.run(
            "CREATE TABLE a (x BIGINT); BEGIN; CREATE TEMP TABLE t AS SELECT 1 AS x, 'b' AS y; \
             SELECT range FROM range(1000000)",
            10,
        ));
        assert!(!page.done);
        let session = kernel.session();
        assert!(session.transaction.is_some_and(|t| !t.aborted));
        assert_eq!(session.temporary.len(), 1);
        assert_eq!(
            (session.temporary[0].name.as_str(), session.temporary[0].rows),
            ("t", Some(1))
        );
        let columns = session.temporary[0]
            .columns
            .iter()
            .map(|c| (c.name.as_str(), c.ty.to_string()));
        assert_eq!(
            columns.collect::<Vec<_>>(),
            [("x", "INTEGER".to_string()), ("y", "VARCHAR".to_string())]
        );
        ok(kernel.run("INSERT INTO a VALUES (1)", 10));
        assert!(kernel.session().transaction.is_some_and(|t| t.changed && !t.aborted));
        // a statement that fails leaves only the rollback
        assert!(kernel.run("SELECT 'x'::INTEGER", 10).is_err());
        assert!(kernel.session().transaction.is_some_and(|t| t.aborted));
        ok(kernel.run("ROLLBACK", 10));
        // and takes the temporary table made in it along
        assert!(kernel.session().transaction.is_none() && kernel.session().temporary.is_empty());
        ok(kernel.run("CREATE TEMP VIEW v AS SELECT 1; BEGIN", 10));
        assert!(kernel.session().transaction.is_some_and(|t| !t.changed));
        assert!(
            kernel
                .session()
                .temporary
                .iter()
                .any(|t| t.name == "v" && t.rows.is_none())
        );
        assert!(kernel.restart(&db, None).is_ok());
        assert!(kernel.session().transaction.is_none() && kernel.session().temporary.is_empty());
    }

    #[test]
    fn a_restart_stops_what_runs_and_what_waits() {
        const LONG: &str = "SELECT count(*) FROM range(100000000000) a, range(1000) b";
        let (db, kernel) = kernel(Limits::default());
        std::thread::scope(|scope| {
            let running = scope.spawn(|| kernel.run_as(LONG, 10, Some("a")));
            // its number comes after it looked whether it was stopped: a restart before that ends it at once, and the
            // mark that keeps the rest of the run from going on is gone with it
            while lock(&kernel.results).latest == 0 {
                std::thread::yield_now();
            }
            let waiting = scope.spawn(|| kernel.run_as("SELECT 1::BIGINT", 10, Some("b")));
            while !lock(&kernel.turns).waiting.contains("b") {
                std::thread::yield_now();
            }
            // two at once: one after the other
            let other = scope.spawn(|| kernel.restart(&db, None));
            assert!(kernel.restart(&db, None).is_ok());
            assert!(other.join().unwrap().is_ok());
            for stopped in [running, waiting] {
                assert!(matches!(
                    stopped.join().unwrap(),
                    Err(Failure::Sql(e)) if e.kind == ErrorKind::Interrupt
                ));
            }
        });
        // the rest of a run of several statements doesn't go on, any other run does
        assert!(matches!(kernel.run_as("SELECT 1", 10, Some("a")), Err(Failure::Sql(_))));
        assert_eq!(values(&ok(kernel.run_as("SELECT 5::BIGINT", 10, Some("c")))), [5]);
        kernel.stop();
        assert!(matches!(kernel.restart(&db, None), Err(Failure::Stopped)));
    }

    #[test]
    fn rows_past_the_memory_go_to_a_file() {
        let limits = Limits {
            memory: 64 << 10,
            ..Limits::default()
        };
        let (_db, kernel) = kernel(limits);
        let first = ok(kernel.run("SELECT range FROM range(500000)", 10));
        let read = values(&first).len() as i64;
        ok(kernel.run("SELECT 1", 10));
        let (memory, disk) = kernel.kept_bytes();
        assert!(memory <= 64 << 10, "{memory}");
        assert!(disk > 0);
        assert!(std::fs::read_dir(&kernel.spill_dir).unwrap().count() == 1);
        assert_eq!(read_to_end(&kernel, first.id, read).ok(), Some(500000));
        assert_eq!(kernel.kept_bytes(), (0, 0));
        // read to its end, its file is gone
        assert_eq!(std::fs::read_dir(&kernel.spill_dir).unwrap().count(), 0);
    }

    #[test]
    fn a_result_past_the_limits_is_cut_and_says_how_many_rows_it_kept() {
        let limits = Limits {
            memory: 64 << 10,
            disk: 256 << 10,
            ..Limits::default()
        };
        let (_db, kernel) = kernel(limits);
        // endless: only the limits end it
        let first = ok(kernel.run("SELECT range FROM range(1000000000000)", 10));
        let read = values(&first).len() as i64;
        let started = Instant::now();
        assert_eq!(values(&ok(kernel.run("SELECT 2::BIGINT", 10))), vec![2]);
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        match read_to_end(&kernel, first.id, read) {
            Err(Failure::Cut(rows)) => assert!(rows > read as u64),
            _ => panic!("not cut"),
        }
        assert_eq!(kernel.kept_bytes(), (0, 0));
    }

    #[test]
    fn a_slow_result_is_cut_after_the_time_limit() {
        let limits = Limits {
            time: Duration::from_millis(100),
            ..Limits::default()
        };
        let (_db, kernel) = kernel(limits);
        // endless, and within the memory and the disk for longer than the time limit
        let streaming = ok(kernel.run("SELECT range FROM range(1000000000000)", 10));
        let read = values(&streaming).len() as i64;
        let started = Instant::now();
        ok(kernel.run("SELECT 3", 10));
        assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
        assert!(matches!(read_to_end(&kernel, streaming.id, read), Err(Failure::Cut(_))));
    }

    #[test]
    fn the_result_read_longest_ago_goes_first() {
        let limits = Limits {
            results: 2,
            ..Limits::default()
        };
        let (_db, kernel) = kernel(limits);
        let ids: Vec<u64> = (0..3)
            .map(|_| ok(kernel.run("SELECT range FROM range(100000)", 10)).id)
            .collect();
        ok(kernel.run("SELECT 1", 10));
        assert!(matches!(kernel.page(ids[0], 10), Err(Failure::Gone)));
        assert!(kernel.page(ids[1], 10).is_ok());
        assert!(kernel.page(ids[2], 10).is_ok());
    }

    #[test]
    fn closing_a_kept_result_lets_go_of_its_rows() {
        let limits = Limits {
            memory: 64 << 10,
            ..Limits::default()
        };
        let (_db, kernel) = kernel(limits);
        let first = ok(kernel.run("SELECT range FROM range(500000)", 10));
        ok(kernel.run("SELECT 1", 10));
        assert_ne!(kernel.kept_bytes(), (0, 0));
        kernel.close(first.id);
        assert_eq!(kernel.kept_bytes(), (0, 0));
        assert_eq!(std::fs::read_dir(&kernel.spill_dir).unwrap().count(), 0);
        assert!(matches!(kernel.page(first.id, 10), Err(Failure::Gone)));
    }

    #[test]
    fn a_stop_while_the_result_before_is_kept_stops_the_run() {
        let limits = Limits {
            memory: 1 << 30,
            disk: 1 << 30,
            time: Duration::from_secs(30),
            ..Limits::default()
        };
        let (_db, kernel) = kernel(limits);
        let kernel = Arc::new(kernel);
        let first = ok(kernel.run("SELECT range FROM range(1000000000000)", 10));
        let stopper = kernel.clone();
        let stop = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            stopper.cancel_run("next");
        });
        let started = Instant::now();
        let next = kernel.run_as("SELECT 4", 10, Some("next"));
        stop.join().unwrap();
        assert!(matches!(next, Err(Failure::Sql(ref e)) if e.kind == ErrorKind::Interrupt));
        assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
        // the kept rows stay, cut; and the next run is not stopped
        assert!(matches!(
            read_to_end(&kernel, first.id, values(&first).len() as i64),
            Err(Failure::Cut(_))
        ));
        assert!(ok(kernel.run("SELECT 5", 10)).done);
    }
}
