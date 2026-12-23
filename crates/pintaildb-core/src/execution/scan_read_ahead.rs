// Ported from cpp-baseline/src/parallel/scan_read_ahead.cpp, cpp-baseline/src/parallel/task_executor.cpp (the async
// scheduler's part) and cpp-baseline/src/common/serializer/async_memory_governor.cpp @ rust-port-baseline
//
//! Read-ahead of a scan (`ScanReadAhead`): the scan claims jobs ahead of decoding them, a row group of a file each,
//! and their reads run on the async threads (`async_threads`) while the scan decodes the jobs before them. How far
//! ahead is `read_ahead_depth`; in its automatic mode (-1) the bytes the jobs read ahead are bounded by a share of
//! the memory limit instead (`ManagedAsyncMemoryGovernor`), and so are the files the jobs keep open, by a share of
//! the file descriptor limit.
//!
//! C++ parks a scan task on a job whose reads are not done and runs another meanwhile; pintail's executor has no
//! tasks that block and resume, so the scan waits for them as C++ does where it cannot park (`WaitForJob`), running
//! queued reads itself meanwhile, and checking the query's interrupt and deadline as it waits.
//!
//! The executor hands a parallel scan's morsels out by index, which is the batch index of the job, so a thread
//! claims the job of its morsel ([`ScanReadAhead::acquire_job`]); C++'s threads claim the oldest job, which is that
//! of the next morsel too.

use parking_lot::{Condvar, Mutex};
use pintaildb_common::{Error, ErrorKind, Result};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use super::interrupt::{self, InterruptHandle};
use crate::logging::LogTarget;
use crate::storage::file_limits;
use crate::storage::temporary_memory_manager::{TemporaryMemoryContext, TemporaryMemoryState};

/// `DBConfig::GetSystemMaxAsyncThreads`: four per thread, at most 256.
pub fn default_async_threads(threads: usize) -> usize {
    (4 * threads.max(1)).min(256)
}

/// A task of the async threads.
type Work = Box<dyn FnOnce() + Send>;

/// A task as an executor queues it: run by whoever takes it first, a pool thread or a scan that waits; or cancelled.
struct TaskSlot {
    work: Mutex<Option<(Work, Option<Work>)>>,
    executor: Arc<ExecutorInner>,
}

impl TaskSlot {
    /// Runs the task if no one took it yet.
    fn run(&self) -> bool {
        let taken = {
            let mut work = self.work.lock();
            let taken = work.take();
            // counted as running before the slot is free, so a drain that cancels it waits for it instead
            if taken.is_some() {
                self.executor.running.fetch_add(1, Ordering::AcqRel);
            }
            taken
        };
        let Some((work, _cancel)) = taken else {
            return false;
        };
        work();
        self.executor.finished_one();
        true
    }

    /// `Task::Cancel`: the task never runs; its cancel closure runs instead.
    fn cancel(&self) {
        let Some((work, cancel)) = self.work.lock().take() else {
            return;
        };
        drop(work);
        if let Some(cancel) = cancel {
            cancel();
        }
    }
}

/// The async threads (`TaskScheduler`'s async pool): started as scans ask for them, as many as the most asked for.
struct AsyncPool {
    queue: Mutex<VecDeque<Arc<TaskSlot>>>,
    ready: Condvar,
    threads: AtomicUsize,
}

static POOL: OnceLock<Arc<AsyncPool>> = OnceLock::new();

fn pool() -> &'static Arc<AsyncPool> {
    POOL.get_or_init(|| {
        Arc::new(AsyncPool {
            queue: Mutex::new(VecDeque::new()),
            ready: Condvar::new(),
            threads: AtomicUsize::new(0),
        })
    })
}

impl AsyncPool {
    /// Starts threads until there are `count`.
    fn ensure_threads(self: &Arc<Self>, count: usize) {
        loop {
            let running = self.threads.load(Ordering::Acquire);
            if running >= count {
                return;
            }
            if self
                .threads
                .compare_exchange(running, running + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                continue;
            }
            let pool = Arc::clone(self);
            let started = std::thread::Builder::new()
                .name(format!("pintail-async-{running}"))
                .spawn(move || pool.work());
            if started.is_err() {
                self.threads.fetch_sub(1, Ordering::AcqRel);
                return;
            }
        }
    }

    fn work(&self) {
        loop {
            let slot = {
                let mut queue = self.queue.lock();
                loop {
                    if let Some(slot) = queue.pop_front() {
                        break slot;
                    }
                    self.ready.wait(&mut queue);
                }
            };
            slot.run();
        }
    }

    fn push(&self, slot: Arc<TaskSlot>) {
        self.queue.lock().push_back(slot);
        self.ready.notify_one();
    }
}

#[derive(Default)]
struct ExecutorInner {
    /// the tasks scheduled and not yet taken, in order
    pending: Mutex<VecDeque<Arc<TaskSlot>>>,
    running: AtomicUsize,
    error: Mutex<Option<Error>>,
    has_error: AtomicBool,
    drained: Condvar,
    drained_lock: Mutex<()>,
    /// set while the tasks are drained: a request of a running one that waits for its server ends
    unwanted: InterruptHandle,
}

impl ExecutorInner {
    fn finished_one(&self) {
        if self.running.fetch_sub(1, Ordering::AcqRel) == 1 {
            let _guard = self.drained_lock.lock();
            self.drained.notify_all();
        }
    }
}

/// `TaskExecutor` on the async threads: the tasks of one scan, its first error, and a way to wait for them all.
#[derive(Clone)]
pub struct TaskExecutor {
    inner: Arc<ExecutorInner>,
}

impl std::fmt::Debug for TaskExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskExecutor").finish_non_exhaustive()
    }
}

impl TaskExecutor {
    pub fn new(async_threads: usize) -> Self {
        pool().ensure_threads(async_threads);
        Self {
            inner: Arc::new(ExecutorInner::default()),
        }
    }

    /// `ScheduleTask`: `work` runs on an async thread, or on a scan that waits; `cancel` instead if it is cancelled.
    pub fn schedule(&self, work: Work, cancel: Option<Work>) {
        // the task ends with the query it is for, and when the scan drains its tasks
        let (state, unwanted) = (interrupt::state(), self.inner.unwanted.clone());
        let work: Work = Box::new(move || interrupt::with_work(state, &unwanted, work));
        let slot = Arc::new(TaskSlot {
            work: Mutex::new(Some((work, cancel))),
            executor: Arc::clone(&self.inner),
        });
        {
            let mut pending = self.inner.pending.lock();
            pending.retain(|slot| slot.work.lock().is_some());
            pending.push_back(Arc::clone(&slot));
        }
        pool().push(slot);
    }

    /// `GetTask` + `Execute`: runs one task of this executor no one took yet; false if there is none.
    pub fn try_run_pending(&self) -> bool {
        loop {
            let Some(slot) = self.inner.pending.lock().pop_front() else {
                return false;
            };
            if slot.run() {
                return true;
            }
        }
    }

    /// `PushError`: the first error is kept.
    pub fn push_error(&self, error: Error) {
        let mut kept = self.inner.error.lock();
        if kept.is_none() {
            *kept = Some(error);
            self.inner.has_error.store(true, Ordering::Release);
        }
    }

    pub fn has_error(&self) -> bool {
        self.inner.has_error.load(Ordering::Acquire)
    }

    /// `ThrowError`
    pub fn error(&self) -> Option<Error> {
        self.inner.error.lock().clone()
    }

    /// `CancelAndDrain`: the tasks not started do not run, and the running ones finish, or stop waiting for a server.
    pub fn cancel_and_drain(&self) {
        self.inner.unwanted.interrupt();
        let pending: Vec<_> = self.inner.pending.lock().drain(..).collect();
        for slot in pending {
            slot.cancel();
        }
        let mut guard = self.inner.drained_lock.lock();
        while self.inner.running.load(Ordering::Acquire) > 0 {
            self.inner.drained.wait_for(&mut guard, Duration::from_millis(10));
        }
        self.inner.unwanted.clear();
    }
}

/// `ManagedAsyncMemoryConfig`
const MAX_PENDING_BYTES_PER_THREAD: usize = 64 << 20;
const MIN_PENDING_BYTES_PER_THREAD: usize = 8 << 20;
const MAX_PENDING_MEMORY_LIMIT_DIVISOR: usize = 8;
const MIN_PENDING_MEMORY_LIMIT_DIVISOR: usize = 16;
const MIN_RESERVATION_FOR_BACKLOG: usize = 8 << 20;

/// `ManagedAsyncMemoryGovernor`: a temporary-memory reservation that bounds what is read ahead, grown as the
/// backlog asks for more, from `min(8 MB x threads, memory_limit / 16)` up to `min(64 MB x threads,
/// memory_limit / 8)`.
pub struct MemoryGovernor {
    context: TemporaryMemoryContext,
    state: Option<TemporaryMemoryState>,
    request: Mutex<usize>,
    min_pending_bytes: usize,
    max_pending_bytes: usize,
}

impl std::fmt::Debug for MemoryGovernor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryGovernor")
            .field("min_pending_bytes", &self.min_pending_bytes)
            .field("max_pending_bytes", &self.max_pending_bytes)
            .finish_non_exhaustive()
    }
}

impl MemoryGovernor {
    pub fn new(threads: usize, async_threads: usize) -> Self {
        let memory = crate::execution::temporary::current();
        let pool = memory.pool();
        let regular_threads = threads.max(1);
        let max_memory = pool.max_memory();
        let max_pending_bytes =
            (MAX_PENDING_BYTES_PER_THREAD * regular_threads).min(max_memory / MAX_PENDING_MEMORY_LIMIT_DIVISOR);
        let min_pending_bytes = max_pending_bytes
            .min((MIN_PENDING_BYTES_PER_THREAD * regular_threads).min(max_memory / MIN_PENDING_MEMORY_LIMIT_DIVISOR));
        let context = pool.temporary_memory_context(regular_threads);
        // a reservation is only useful when the reads run on async threads
        let state = (async_threads > 0 && max_pending_bytes > 0).then(|| {
            let state = pool.temporary_memory().register(&context);
            state.set_minimum_reservation(min_pending_bytes);
            state.set_zero();
            state
        });
        Self {
            context,
            state,
            request: Mutex::new(0),
            min_pending_bytes,
            max_pending_bytes,
        }
    }

    /// `UpdateReservation`: grows the reservation coarsely until it covers `pending`; it is only given back when
    /// the scan ends.
    pub fn update_reservation(&self, pending: usize) {
        let Some(state) = &self.state else {
            return;
        };
        if pending == 0 {
            return;
        }
        let mut request = self.request.lock();
        let mut reservation = state.reservation();
        while pending > reservation.min(self.max_pending_bytes) {
            let next = if *request > reservation {
                // what was asked before was not all given: ask again
                *request
            } else if *request == 0 {
                self.min_pending_bytes
            } else if *request >= self.max_pending_bytes {
                return;
            } else if *request > self.max_pending_bytes / 2 {
                self.max_pending_bytes
            } else {
                *request * 2
            };
            let next = next.max(self.min_pending_bytes).min(self.max_pending_bytes);
            if next <= *request {
                return;
            }
            let previous = reservation;
            state.set_remaining_size_and_update_reservation(&self.context, next);
            *request = next;
            reservation = state.reservation();
            if reservation <= previous || reservation < next {
                return;
            }
        }
    }

    /// `BackpressureBudget`: what may be read ahead; nothing where the reservation is too small to keep a backlog.
    pub fn budget(&self) -> usize {
        let Some(state) = &self.state else {
            return usize::MAX;
        };
        let reservation = state.reservation().min(self.max_pending_bytes);
        if reservation < MIN_RESERVATION_FOR_BACKLOG {
            0
        } else {
            reservation
        }
    }
}

impl Drop for MemoryGovernor {
    fn drop(&mut self) {
        if let Some(state) = &self.state {
            state.set_zero();
        }
    }
}

/// The files the scans of the process keep open: the file descriptor limit is the process's.
static OPEN_FILES: AtomicUsize = AtomicUsize::new(0);

/// `ReadAheadOpenFile`: counts a file against the open file budget of all scans while it lives.
#[derive(Debug)]
pub struct OpenFile(());

impl OpenFile {
    pub fn new() -> Self {
        OPEN_FILES.fetch_add(1, Ordering::AcqRel);
        Self(())
    }

    pub fn count() -> usize {
        OPEN_FILES.load(Ordering::Acquire)
    }
}

impl Default for OpenFile {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for OpenFile {
    fn drop(&mut self) {
        OPEN_FILES.fetch_sub(1, Ordering::AcqRel);
    }
}

/// `ReadAheadJobCompletion`: the reads of a job not finished yet.
#[derive(Debug, Default)]
struct Completion {
    pending: AtomicUsize,
}

/// An I/O task of a job (`AsyncTask`): a read and how many bytes it reads.
pub struct IoTask {
    pub bytes: u64,
    pub work: Box<dyn FnOnce() -> Result<()> + Send>,
}

/// A job read ahead (`ScanReadAheadJob`): what the scan decodes, with its reads.
pub struct Job<J> {
    pub batch: usize,
    pub payload: J,
    completion: Arc<Completion>,
    io_bytes: usize,
}

/// What the scan made of a claimed job, for [`ScanReadAhead::acquire_job`].
pub enum Produced<J> {
    /// the job of batch index `.0`, and its reads
    Job(usize, J, Vec<IoTask>),
    /// every job was claimed
    Done,
}

/// `ScanReadAhead::MINIMUM_JOB_IO_CHARGE`: a job carries the buffers it decodes with beyond its reads.
const MINIMUM_JOB_IO_CHARGE: usize = 16 << 20;
/// `PRODUCER_YIELD_MICROS`
const PRODUCER_YIELD: Duration = Duration::from_micros(1000);

/// What the settings make of read-ahead for a scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReadAheadConfig {
    /// `read_ahead_depth`: -1 automatic, 0 off, else how many jobs
    pub depth: i64,
    /// `async_threads`
    pub async_threads: usize,
    /// `threads`
    pub threads: usize,
    /// `debug_file_descriptor_limit`, 0 for the system's
    pub file_descriptor_limit: u64,
}

impl Default for ReadAheadConfig {
    fn default() -> Self {
        Self {
            depth: -1,
            async_threads: 0,
            threads: 1,
            file_descriptor_limit: 0,
        }
    }
}

#[derive(Default)]
struct Queues<J> {
    /// `ready_queue`, by batch index: the jobs admitted, in the order of their batch indexes
    ready: BTreeMap<usize, Job<J>>,
    /// `pending_jobs`: jobs pushed before one with a lower batch index
    held_back: BTreeMap<usize, Job<J>>,
    /// `next_batch_index`
    next_batch: usize,
}

/// `ScanReadAhead`
pub struct ScanReadAhead<J> {
    depth: usize,
    governor: Option<MemoryGovernor>,
    /// `open_window`: files opening or open ahead of decoding
    open_window: usize,
    open_file_budget: usize,
    backlog_budget: AtomicUsize,
    queues: Mutex<Queues<J>>,
    active_jobs: AtomicUsize,
    pending_io_bytes: AtomicUsize,
    done: AtomicBool,
    active_producers: AtomicUsize,
    progress_epoch: AtomicUsize,
    waiting_threads: AtomicUsize,
    progress: Condvar,
    progress_lock: Mutex<()>,
    executor: TaskExecutor,
    logger: Option<Arc<LogTarget>>,
}

impl<J> std::fmt::Debug for ScanReadAhead<J> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScanReadAhead")
            .field("depth", &self.depth)
            .field("governor", &self.governor)
            .finish_non_exhaustive()
    }
}

/// Settles the slot `try_reserve_slot` reserved (`ProducerReservation`).
struct Reservation<'a, J> {
    read_ahead: &'a ScanReadAhead<J>,
    committed: bool,
}

impl<J> Drop for Reservation<'_, J> {
    fn drop(&mut self) {
        let read_ahead = self.read_ahead;
        if !self.committed {
            read_ahead.release_slot();
            read_ahead
                .pending_io_bytes
                .fetch_sub(MINIMUM_JOB_IO_CHARGE, Ordering::AcqRel);
        }
        read_ahead.active_producers.fetch_sub(1, Ordering::AcqRel);
        if !self.committed || read_ahead.is_done() {
            read_ahead.signal_progress(read_ahead.is_done());
        }
    }
}

impl<J> ScanReadAhead<J> {
    /// `ScanReadAhead::Create`: none where read-ahead is off, or there are no async threads to read on.
    pub fn create(config: ReadAheadConfig, logger: Option<Arc<LogTarget>>) -> Option<Self> {
        if config.async_threads == 0 || config.depth == 0 {
            return None;
        }
        let (depth, governor) = if config.depth < 0 {
            (
                usize::MAX,
                Some(MemoryGovernor::new(config.threads, config.async_threads)),
            )
        } else {
            (config.depth as usize, None)
        };
        let open_window = (config.async_threads * 2).max(if governor.is_some() { 0 } else { depth });
        let limit = match config.file_descriptor_limit {
            0 => file_limits::file_descriptor_limit(),
            limit => Some(limit),
        };
        let open_file_budget = limit.map_or(usize::MAX, |limit| {
            usize::try_from(file_limits::file_descriptor_share(limit)).unwrap_or(usize::MAX)
        });
        let backlog_budget = governor.as_ref().map_or(usize::MAX, MemoryGovernor::budget);
        Some(Self {
            depth,
            governor,
            open_window,
            open_file_budget,
            backlog_budget: AtomicUsize::new(backlog_budget),
            queues: Mutex::new(Queues {
                ready: BTreeMap::new(),
                held_back: BTreeMap::new(),
                next_batch: 0,
            }),
            active_jobs: AtomicUsize::new(0),
            pending_io_bytes: AtomicUsize::new(0),
            done: AtomicBool::new(false),
            active_producers: AtomicUsize::new(0),
            progress_epoch: AtomicUsize::new(0),
            waiting_threads: AtomicUsize::new(0),
            progress: Condvar::new(),
            progress_lock: Mutex::new(()),
            executor: TaskExecutor::new(config.async_threads),
            logger,
        })
    }

    /// `AcquireJob`: the job of batch index `batch`, its reads done; none once every job was claimed and there is
    /// no job `batch`. Jobs are produced with `produce` until the read-ahead is full.
    pub fn acquire_job(
        &self,
        batch: usize,
        produce: &mut dyn FnMut() -> Result<Produced<J>>,
    ) -> Result<Option<Job<J>>> {
        let mut yield_deadline: Option<Instant> = None;
        loop {
            let epoch = self.progress_epoch.load(Ordering::Acquire);
            // keep the queue full before claiming
            while self.try_produce_job(produce)? {}
            if let Some(mut job) = self.claim_job(batch) {
                self.wait_for_job(&mut job)?;
                return Ok(Some(job));
            }
            if self.is_done() && !self.has_active_producers() {
                // a job may have been pushed between the claim and the check
                if let Some(mut job) = self.claim_job(batch) {
                    self.wait_for_job(&mut job)?;
                    return Ok(Some(job));
                }
                let queues = self.queues.lock();
                if batch >= queues.next_batch {
                    if !queues.held_back.is_empty() {
                        return Err(Error::new(
                            ErrorKind::Internal,
                            "Read-ahead exhausted with jobs still held back, batch indexes must be gapless from 0",
                        ));
                    }
                    return Ok(None);
                }
            }
            // another thread is between claiming and pushing its job: a short claim is waited out by yielding
            let now = Instant::now();
            let deadline = *yield_deadline.get_or_insert(now + PRODUCER_YIELD);
            if now < deadline {
                crate::execution::interrupt::check()?;
                // run a queued read meanwhile, it is someone's
                if !self.executor.try_run_pending() {
                    std::thread::yield_now();
                }
            } else {
                self.wait_for_progress(epoch)?;
            }
        }
    }

    /// `TryProduceJob`
    fn try_produce_job(&self, produce: &mut dyn FnMut() -> Result<Produced<J>>) -> Result<bool> {
        self.throw_if_error()?;
        if self.is_done() || !self.try_reserve_slot() {
            return Ok(false);
        }
        let mut reservation = Reservation {
            read_ahead: self,
            committed: false,
        };
        match produce() {
            Ok(Produced::Job(batch, payload, io)) => {
                self.push_job(batch, payload, io)?;
                reservation.committed = true;
                Ok(true)
            }
            Ok(Produced::Done) => {
                // an open that failed while claiming fails the scan, it doesn't end it
                self.throw_if_error()?;
                self.done.store(true, Ordering::Release);
                Ok(false)
            }
            Err(error) => {
                self.push_error(error.clone());
                Err(error)
            }
        }
    }

    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    fn has_active_producers(&self) -> bool {
        self.active_producers.load(Ordering::Acquire) > 0
    }

    /// `ClaimJob`: the job of `batch`, if it was admitted.
    fn claim_job(&self, batch: usize) -> Option<Job<J>> {
        let job = self.queues.lock().ready.remove(&batch)?;
        self.release_slot();
        self.notify_progress(false);
        Some(job)
    }

    /// `WaitForJob`: the job's reads are done, and what they charged the budget is given back.
    fn wait_for_job(&self, job: &mut Job<J>) -> Result<()> {
        // `ReadAheadJobCompletion::WaitForIO`: the queued reads run here, any job's, they all make progress
        while job.completion.pending.load(Ordering::Acquire) > 0 {
            if self.executor.try_run_pending() {
                continue;
            }
            crate::execution::interrupt::check()?;
            std::thread::sleep(Duration::from_micros(50));
        }
        let budget = self.backlog_budget.load(Ordering::Acquire);
        let previous = self.pending_io_bytes.fetch_sub(job.io_bytes, Ordering::AcqRel);
        if previous >= budget && previous - job.io_bytes < budget {
            // no longer over budget, a waiting thread can produce
            self.signal_progress(false);
        }
        job.io_bytes = 0;
        self.throw_if_error()
    }

    /// `ReservationDepth`: one job stays queued over budget.
    fn reservation_depth(&self) -> usize {
        let over_budget = self.pending_io_bytes.load(Ordering::Acquire) >= self.backlog_budget.load(Ordering::Acquire)
            || OpenFile::count() >= self.open_file_budget;
        if over_budget { 1 } else { self.depth }
    }

    /// `TryReserveSlot`: the minimum charge is taken up front, so producers cannot all pass the check together.
    fn try_reserve_slot(&self) -> bool {
        let over_memory_budget = self.pending_io_bytes.fetch_add(MINIMUM_JOB_IO_CHARGE, Ordering::AcqRel)
            >= self.backlog_budget.load(Ordering::Acquire);
        // queued jobs keep their files open, so the open file budget bounds the queue too
        let over_budget = over_memory_budget || OpenFile::count() >= self.open_file_budget;
        let depth = if over_budget { 1 } else { self.depth };
        if self.active_jobs.fetch_add(1, Ordering::AcqRel) >= depth {
            self.active_jobs.fetch_sub(1, Ordering::AcqRel);
            self.pending_io_bytes.fetch_sub(MINIMUM_JOB_IO_CHARGE, Ordering::AcqRel);
            if self.active_jobs.load(Ordering::Acquire) < self.reservation_depth() {
                // a concurrent attempt failed on this one's charge or slot: let it retry
                self.signal_progress(false);
            }
            return false;
        }
        self.active_producers.fetch_add(1, Ordering::AcqRel);
        true
    }

    /// `PushJob`: schedules the job's reads and admits the job in the order of the batch indexes.
    fn push_job(&self, batch: usize, payload: J, io: Vec<IoTask>) -> Result<()> {
        let completion = Arc::new(Completion::default());
        let mut io_bytes: usize = io.iter().map(|task| task.bytes as usize).sum();
        io_bytes = io_bytes.max(MINIMUM_JOB_IO_CHARGE);
        // the minimum charge was taken by `try_reserve_slot`
        self.pending_io_bytes
            .fetch_add(io_bytes - MINIMUM_JOB_IO_CHARGE, Ordering::AcqRel);
        if !io.is_empty() {
            crate::logging::log_struct(
                self.logger.as_ref(),
                "AsyncTaskSchedule",
                vec![
                    ("pool", pintaildb_common::value::Value::varchar("READ_AHEAD")),
                    ("task_count", pintaildb_common::value::Value::bigint(io.len() as i64)),
                ],
            );
        }
        completion.pending.fetch_add(io.len(), Ordering::AcqRel);
        for task in io {
            let completion = Arc::clone(&completion);
            let finish = Arc::clone(&completion);
            let executor = self.executor.clone();
            let work = task.work;
            self.executor.schedule(
                Box::new(move || {
                    if let Err(error) = work() {
                        executor.push_error(error);
                    }
                    completion.pending.fetch_sub(1, Ordering::AcqRel);
                }),
                Some(Box::new(move || {
                    finish.pending.fetch_sub(1, Ordering::AcqRel);
                })),
            );
        }
        let job = Job {
            batch,
            payload,
            completion,
            io_bytes,
        };
        let mut queues = self.queues.lock();
        if let Some(governor) = &self.governor {
            // room for the next job before admission checks the budget
            governor.update_reservation(self.pending_io_bytes.load(Ordering::Acquire) + MINIMUM_JOB_IO_CHARGE);
            self.backlog_budget.store(governor.budget(), Ordering::Release);
        }
        crate::logging::log_struct(
            self.logger.as_ref(),
            "ReadAheadBudget",
            vec![
                (
                    "pending_bytes",
                    pintaildb_common::value::Value::ubigint(self.pending_io_bytes.load(Ordering::Acquire) as u64),
                ),
                (
                    "budget_bytes",
                    pintaildb_common::value::Value::ubigint(self.backlog_budget.load(Ordering::Acquire) as u64),
                ),
                (
                    "active_jobs",
                    pintaildb_common::value::Value::ubigint(self.active_jobs.load(Ordering::Acquire) as u64),
                ),
            ],
        );
        if batch < queues.next_batch || queues.held_back.contains_key(&batch) {
            return Err(Error::new(
                ErrorKind::Internal,
                "Read-ahead jobs must have unique batch indexes, assigned densely from 0",
            ));
        }
        queues.held_back.insert(batch, job);
        loop {
            let next = queues.next_batch;
            let Some(job) = queues.held_back.remove(&next) else {
                break;
            };
            queues.ready.insert(next, job);
            queues.next_batch += 1;
        }
        drop(queues);
        // each thread waits for the job of its own batch, so all are woken
        self.notify_progress(true);
        Ok(())
    }

    /// `PushError`
    pub fn push_error(&self, error: Error) {
        self.executor.push_error(error);
        self.signal_progress(true);
    }

    /// Where errors of the scan's async work go: an error pushed there fails the scan at its next job.
    pub fn executor(&self) -> TaskExecutor {
        self.executor.clone()
    }

    /// `ScheduleFileOpen`
    pub fn schedule_file_open(&self, open: Work, cancel: Work) {
        self.executor.schedule(open, Some(cancel));
    }

    /// `CanScheduleOpen`: whether another file may be opened ahead of the scan, `files_ahead` files opening or
    /// open ahead of it already.
    pub fn can_schedule_open(&self, files_ahead: usize) -> bool {
        files_ahead < self.open_window && OpenFile::count() < self.open_file_budget
    }

    /// `TryRunPendingTask`
    pub fn try_run_pending_task(&self) -> bool {
        self.executor.try_run_pending()
    }

    /// `ThrowIfError`
    pub fn throw_if_error(&self) -> Result<()> {
        match self.executor.has_error().then(|| self.executor.error()).flatten() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// `CancelAndDrain`
    pub fn cancel_and_drain(&self) {
        self.executor.cancel_and_drain();
    }

    fn release_slot(&self) {
        self.active_jobs.fetch_sub(1, Ordering::AcqRel);
    }

    fn wake_waiters(&self, wake_all: bool) {
        if wake_all {
            self.progress.notify_all();
        } else {
            self.progress.notify_one();
        }
    }

    /// `NotifyProgress`
    fn notify_progress(&self, wake_all: bool) {
        self.progress_epoch.fetch_add(1, Ordering::AcqRel);
        if self.waiting_threads.load(Ordering::Acquire) > 0 {
            let _guard = self.progress_lock.lock();
            self.wake_waiters(wake_all);
        }
    }

    /// `SignalProgress`
    fn signal_progress(&self, wake_all: bool) {
        self.notify_progress(wake_all);
    }

    /// `WaitForProgress`: until the read-ahead moved on since `epoch`, at most 10 ms, which bounds how late an
    /// interrupt is seen.
    fn wait_for_progress(&self, epoch: usize) -> Result<()> {
        crate::execution::interrupt::check()?;
        {
            let mut guard = self.progress_lock.lock();
            self.waiting_threads.fetch_add(1, Ordering::AcqRel);
            if self.progress_epoch.load(Ordering::Acquire) == epoch {
                self.progress.wait_for(&mut guard, Duration::from_millis(10));
            }
            self.waiting_threads.fetch_sub(1, Ordering::AcqRel);
        }
        crate::execution::interrupt::check()
    }
}

impl<J> Drop for ScanReadAhead<J> {
    fn drop(&mut self) {
        self.executor.cancel_and_drain();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    fn config(depth: i64) -> ReadAheadConfig {
        ReadAheadConfig {
            depth,
            async_threads: 2,
            threads: 1,
            file_descriptor_limit: 0,
        }
    }

    #[test]
    fn jobs_come_in_batch_order_with_their_reads_done() {
        let read_ahead: ScanReadAhead<usize> = ScanReadAhead::create(config(3), None).expect("read-ahead");
        let read = Arc::new(AtomicU64::new(0));
        let mut next = 0;
        let mut produce = || -> Result<Produced<usize>> {
            if next == 10 {
                return Ok(Produced::Done);
            }
            let batch = next;
            next += 1;
            let read = Arc::clone(&read);
            let io = IoTask {
                bytes: 10,
                work: Box::new(move || {
                    read.fetch_add(1, Ordering::AcqRel);
                    Ok(())
                }),
            };
            Ok(Produced::Job(batch, batch * 2, vec![io]))
        };
        for batch in 0..10 {
            let job = read_ahead.acquire_job(batch, &mut produce).unwrap().expect("a job");
            assert_eq!(job.batch, batch);
            assert_eq!(job.payload, batch * 2);
            assert!(read.load(Ordering::Acquire) > batch as u64);
        }
        assert!(read_ahead.acquire_job(10, &mut produce).unwrap().is_none());
    }

    #[test]
    fn a_failed_read_fails_the_scan() {
        let read_ahead: ScanReadAhead<()> = ScanReadAhead::create(config(2), None).expect("read-ahead");
        let mut produced = false;
        let mut produce = || -> Result<Produced<()>> {
            if produced {
                return Ok(Produced::Done);
            }
            produced = true;
            let io = IoTask {
                bytes: 1,
                work: Box::new(|| Err(Error::new(ErrorKind::Io, "disk on fire"))),
            };
            Ok(Produced::Job(0, (), vec![io]))
        };
        let error = read_ahead.acquire_job(0, &mut produce).err().expect("an error");
        assert!(error.to_string().contains("disk on fire"), "{error}");
    }

    #[test]
    fn depth_bounds_the_jobs_ahead() {
        let read_ahead: ScanReadAhead<usize> = ScanReadAhead::create(config(2), None).expect("read-ahead");
        let mut produced = 0;
        let mut produce = || -> Result<Produced<usize>> {
            let batch = produced;
            produced += 1;
            Ok(Produced::Job(batch, batch, Vec::new()))
        };
        let _ = read_ahead.acquire_job(0, &mut produce).unwrap();
        // two produced before the first was claimed, then a slot for one more on the next acquire only
        assert_eq!(produced, 2);
    }
}
