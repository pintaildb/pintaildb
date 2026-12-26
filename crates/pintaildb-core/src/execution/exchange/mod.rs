//! Exchanges: how plan fragments hand rows to each other (docs/DISTRIBUTED.md §5).
//!
//! A fragment that ends in a [`PhysicalExchangeSink`] writes its rows, split into partitions, into an exchange;
//! fragments that start with a [`PhysicalExchangeSource`] each read one partition of it. The operators talk to an
//! [`ExchangeTransport`] and don't know what is behind it: [`InMemoryTransport`] keeps the rows in this process, for
//! tests and for running a distributed plan in one process; a network transport (`pintail-cluster`) moves them
//! between machines. Nothing here imports anything above `execution`.
//!
//! The protocol (§5.1):
//! - each partition is a stream of frames numbered from 0, in the order the producers pushed them;
//! - the consumer reads a frame by its sequence number and acknowledges it; the transport frees a frame only once
//!   it is acknowledged, so reading a frame again is safe until then;
//! - pushing never blocks: the transport takes the chunk and says whether its producer should pause, which it is
//!   once the frames held pass the byte cap (backpressure); a producer that pauses waits with
//!   [`ExchangeTransport::wait_writable`];
//! - when it closes, an exchange has the rows and bytes of each partition (what adaptive execution needs).
//!
//! A fragment that waits on an exchange blocks the thread that runs it, so fragments run on threads of their own
//! ([`run_fragments`]), never on the worker pool. The workers of a parallel pipeline that writes into an exchange
//! don't block: they stop at the end of their morsel and hand their state back, and the pipeline starts them again
//! once the exchange can take rows (`Pipeline::run_parallel`).

pub mod compression;
pub mod forced;
mod memory;
mod operators;
pub mod plan;
pub mod skip;
#[cfg(test)]
mod tests;
pub mod workers;

pub use compression::{CompressionChoice, StreamCompression};
pub use memory::{InMemoryTransport, is_echo};
pub use operators::{PhysicalExchangeSink, PhysicalExchangeSource};

use super::interrupt;
use pintaildb_common::Result;
use pintaildb_common::sort_key::{OrderModifiers, SortKeys};
use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::DataChunk;
pub use pintaildb_common::vector::codec::{Compression, EncodedFrame};
use std::sync::Arc;
use std::time::Duration;

/// One exchange of one query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ExchangeId {
    pub query: u64,
    pub exchange: u32,
}

/// How an exchange sink splits its rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Partitioning {
    /// by the hash of these columns of the sink's input, into as many partitions as the exchange has
    Hash(Vec<usize>),
    /// every partition gets every row
    Broadcast,
    /// all rows go to partition 0
    Gather,
    /// by the order of some columns: each partition gets a range of sort keys, the next partition the range after
    Range(RangeBounds),
    /// row after row to the next partition, whatever the rows hold: an even split, as the scan splits of a
    /// distributed query give the first step of a two-phase aggregate
    RoundRobin,
}

/// The ranges of a [`Partitioning::Range`]: a row whose sort key (`pintaildb_common::sort_key`, under `keys`) is below
/// `bounds[0]` goes to partition 0, one at least `bounds[i - 1]` and below `bounds[i]` to partition `i`, and one at
/// least the last bound to partition `bounds.len()`. So equal keys meet in one partition, and reading the partitions
/// in order reads the keys in order. The bounds ascend, and there are fewer of them than partitions; when there are
/// fewer than one less, the last partitions get no rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeBounds {
    /// the columns of the sink's input, and their order
    pub keys: Vec<(usize, OrderModifiers)>,
    pub bounds: Vec<Vec<u8>>,
}

impl RangeBounds {
    /// Bounds that split rows like `sample` into `partitions` parts of about the same size: the keys at each
    /// `1 / partitions` of the sorted sample. Keys that repeat give one bound, as their rows go to one partition anyway.
    /// Ray takes about 10 sampled rows for each partition.
    pub fn from_sample(keys: Vec<(usize, OrderModifiers)>, sample: &SortKeys, partitions: usize) -> Self {
        let mut sorted: Vec<&[u8]> = sample.iter().collect();
        sorted.sort_unstable();
        let mut bounds: Vec<Vec<u8>> = Vec::new();
        if !sorted.is_empty() {
            for part in 1..partitions {
                let key = sorted[part * sorted.len() / partitions];
                if bounds.last().is_none_or(|last| last.as_slice() < key) {
                    bounds.push(key.to_vec());
                }
            }
        }
        Self { keys, bounds }
    }

    /// The partition of each of the first `count` rows of `chunk`.
    pub fn partitions(&self, chunk: &DataChunk, count: usize) -> Result<Vec<usize>> {
        let columns: Vec<_> = self
            .keys
            .iter()
            .map(|&(column, order)| (chunk.column(column), order))
            .collect();
        let mut keys = SortKeys::empty(0);
        keys.append(&columns, count)?;
        Ok(keys
            .iter()
            .map(|key| self.bounds.partition_point(|bound| bound.as_slice() <= key))
            .collect())
    }
}

/// What an exchange is opened with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExchangeSpec {
    pub partitions: usize,
    /// how many producers write into it: it is finished once all of them are done
    pub producers: usize,
    /// past this many bytes held, producers are told to pause
    pub byte_cap: usize,
}

/// Starting caps, from Trino's defaults (docs/DISTRIBUTED.md §5.1).
pub const DEFAULT_BYTE_CAP: usize = 32 << 20;
pub const DEFAULT_BROADCAST_BYTE_CAP: usize = 200 << 20;

/// What travels through an exchange: a chunk as it is, between fragments of one process, or chunks encoded by the
/// chunk codec (`pintaildb_common::vector::codec`), as they go between processes and machines.
#[derive(Debug, Clone)]
pub enum Frame {
    Chunk(DataChunk),
    Encoded(Arc<EncodedFrame>),
}

impl Frame {
    /// The bytes the frame counts for against the exchange's cap: exact for an encoded frame.
    pub fn bytes(&self) -> usize {
        match self {
            Frame::Chunk(chunk) => chunk_bytes(chunk),
            Frame::Encoded(frame) => frame.bytes.len(),
        }
    }

    pub fn rows(&self) -> u64 {
        match self {
            Frame::Chunk(chunk) => chunk.len() as u64,
            Frame::Encoded(frame) => frame.rows,
        }
    }
}

impl From<DataChunk> for Frame {
    fn from(chunk: DataChunk) -> Self {
        Frame::Chunk(chunk)
    }
}

/// How a transport wants its frames: encoded, of about `target_bytes` each (256 KB–1 MB, §5.1), compressed as
/// `compression` says, which each stream may decide for itself ([`StreamCompression::Adaptive`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameEncoding {
    pub target_bytes: usize,
    pub compression: StreamCompression,
}

/// The smallest frame size of §5.1.
pub const FRAME_TARGET_BYTES: usize = 256 << 10;

/// What a read of a partition finds.
#[derive(Debug)]
pub enum Fetch {
    /// the frame with the sequence number asked for
    Frame(Frame),
    /// not there yet; the producers aren't all done
    NotReady,
    /// every producer is done and the frames before this sequence number were all the partition had
    Finished,
}

/// Rows and bytes that went through one partition.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PartitionStatistics {
    pub frames: u64,
    pub rows: u64,
    pub bytes: u64,
}

/// Moves frames from the producers of an exchange to its consumers.
pub trait ExchangeTransport: Send + Sync + std::fmt::Debug {
    /// Opens exchange `id`; producers and consumers may use it from then on.
    fn open(&self, id: ExchangeId, spec: ExchangeSpec) -> Result<()>;
    /// Adds `frame` to the end of `partition`. `Ok(false)` asks the producer to pause until
    /// [`Self::wait_writable`] says it can go on; the frame is taken either way.
    fn push(&self, id: ExchangeId, partition: usize, frame: Frame) -> Result<bool>;
    /// Whether producers send encoded frames, and how; `None` for chunks as they are.
    fn encoding(&self) -> Option<FrameEncoding> {
        None
    }
    /// One of the producers wrote all it had.
    fn producer_done(&self, id: ExchangeId) -> Result<()>;
    /// Frame `sequence` of `partition`, which must not be acknowledged yet.
    fn fetch(&self, id: ExchangeId, partition: usize, sequence: u64) -> Result<Fetch>;
    /// The consumer of `partition` has every frame up to and including `sequence`; they can go.
    fn acknowledge(&self, id: ExchangeId, partition: usize, sequence: u64) -> Result<()>;
    /// The consumer of `partition` ended and reads no more, perhaps before it had every frame (a LIMIT had its rows, a
    /// join found no rows to probe): what is held for it goes, and what producers still push to it is dropped, so that
    /// they don't wait for room. Between processes the reader's stream ends instead, which does the same.
    fn leave(&self, _id: ExchangeId, _partition: usize) {}
    /// Waits until frame `sequence` of `partition` is there, the partition is finished, the exchange failed, or
    /// `timeout` passed. Returns whether it should be fetched again.
    fn wait_readable(&self, id: ExchangeId, partition: usize, sequence: u64, timeout: Duration) -> bool;
    /// Waits until the exchange holds less than its cap, it failed, or `timeout` passed. Returns whether a
    /// producer may push again.
    fn wait_writable(&self, id: ExchangeId, timeout: Duration) -> bool;
    /// Fails the exchange: what waits on it wakes, and every later call fails with `message`. A failing fragment
    /// fails the exchanges of its query, so the fragments on the other side don't wait for ever.
    fn fail(&self, id: ExchangeId, message: &str);
    /// The rows and bytes of each partition so far.
    fn statistics(&self, id: ExchangeId) -> Result<Vec<PartitionStatistics>>;
    /// Drops the exchange and what it still holds.
    fn close(&self, id: ExchangeId);
}

/// How long a wait lasts before it looks at the query's interrupt again.
const WAIT_SLICE: Duration = Duration::from_millis(10);

/// Waits until a producer of `id` may push again, or the query is interrupted.
pub(crate) fn wait_writable(transport: &dyn ExchangeTransport, id: ExchangeId) -> Result<()> {
    super::workers::assert_may_wait();
    while !transport.wait_writable(id, WAIT_SLICE) {
        interrupt::check()?;
    }
    Ok(())
}

/// What an exchange takes of memory for `chunk`, roughly: the fixed width of its columns per row. The string bodies
/// aren't counted; the chunk codec (docs/DISTRIBUTED.md §5.4) will give the exact size.
pub fn chunk_bytes(chunk: &DataChunk) -> usize {
    let width: usize = chunk.columns().iter().map(|c| fixed_width(c.logical_type())).sum();
    width * chunk.len()
}

fn fixed_width(ty: &LogicalType) -> usize {
    ty.physical_type().size().max(1)
}

/// A fragment of a plan to run with [`run_fragments`]: it runs to the end and reports how it went.
pub type Fragment<'a> = Box<dyn FnOnce() -> Result<()> + Send + 'a>;

/// What a query's thread carries that a fragment on a thread of its own needs as well: its memory, interrupt, file
/// system, ICU zone and profiler.
#[derive(Clone)]
pub(crate) struct FragmentContext {
    memory: Arc<super::temporary::QueryMemory>,
    interrupt: interrupt::InterruptState,
    file_system: Option<super::file_system::StatementFiles>,
    file_logger: Option<Arc<crate::logging::LogTarget>>,
    zone: Option<Arc<pintaildb_common::timezone::Zone>>,
    profiler: Option<Arc<super::profiler::OperatorProfiler>>,
}

impl FragmentContext {
    /// The context of the calling thread.
    pub(crate) fn capture() -> Self {
        Self {
            memory: super::temporary::current(),
            interrupt: interrupt::state(),
            file_system: super::file_system::current_file_system(),
            file_logger: crate::logging::current_file_logger(),
            zone: crate::function::icu::current(),
            profiler: super::profiler::current(),
        }
    }

    /// Runs `f` on this thread with the context.
    pub(crate) fn enter<T>(self, f: impl FnOnce() -> T) -> T {
        super::file_system::with_file_system(self.file_system, || {
            crate::logging::with_file_logger(self.file_logger, || {
                crate::function::icu::with_zone(self.zone, || {
                    interrupt::with_state(self.interrupt, || {
                        super::temporary::with_memory(self.memory, || super::profiler::with_profiler(self.profiler, f))
                    })
                })
            })
        })
    }
}

/// Where a placeholder exchange's rows are, which execution binds it to: the transport, and the query whose
/// exchanges it holds.
#[derive(Debug, Clone)]
pub struct ExchangeLocation {
    pub transport: Arc<dyn ExchangeTransport>,
    pub query: u64,
}

impl ExchangeLocation {
    /// The location as a placeholder holds it ([`crate::planner::logical::ExchangeSource::location`]).
    pub fn bound(transport: Arc<dyn ExchangeTransport>, query: u64) -> Arc<dyn std::any::Any + Send + Sync> {
        Arc::new(Self { transport, query })
    }
}

/// Runs `fragments` at once, each on a thread of its own, as a query's fragments in one process. When one fails,
/// the exchanges in `exchanges` fail too, so that the others stop instead of waiting for rows that won't come. The
/// first error is the result.
pub fn run_fragments(
    transport: &dyn ExchangeTransport,
    exchanges: &[ExchangeId],
    fragments: Vec<Fragment<'_>>,
) -> Result<()> {
    run_fragments_in(transport, exchanges, fragments, Some(FragmentContext::capture()))
}

/// [`run_fragments`], each fragment in `context` where there is one, or on a thread that has none of a query's (a
/// worker's fragment, which sets up its own).
pub(crate) fn run_fragments_in(
    transport: &dyn ExchangeTransport,
    exchanges: &[ExchangeId],
    fragments: Vec<Fragment<'_>>,
    context: Option<FragmentContext>,
) -> Result<()> {
    let threads = super::workers::for_fragments();
    let results: Vec<Result<()>> = std::thread::scope(|scope| {
        let handles: Vec<_> = fragments
            .into_iter()
            .map(|fragment| {
                let (context, threads) = (context.clone(), threads.clone());
                scope.spawn(move || {
                    // a panic fails the exchanges too, or the other fragments would wait for it forever; it goes
                    // on at the join below
                    let run = || match context {
                        Some(context) => context.enter(fragment),
                        None => fragment(),
                    };
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        super::workers::with_threads(threads, run)
                    }));
                    let message = match &result {
                        Ok(Ok(())) => None,
                        Ok(Err(error)) => Some(error.to_string()),
                        Err(_) => Some("a query fragment panicked".to_string()),
                    };
                    if let Some(message) = message {
                        for &id in exchanges {
                            transport.fail(id, &message);
                        }
                    }
                    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
            .collect()
    });
    // the first error that isn't only the echo of another fragment's failure
    let mut errors = results.into_iter().filter_map(|r| r.err()).collect::<Vec<_>>();
    match errors.iter().position(|e| !memory::is_echo(e)) {
        Some(first) => Err(errors.swap_remove(first)),
        None => errors.into_iter().next().map_or(Ok(()), Err),
    }
}
