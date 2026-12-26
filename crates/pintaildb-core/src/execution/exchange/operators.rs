//! The operators at the ends of a fragment: [`PhysicalExchangeSink`] writes into an exchange,
//! [`PhysicalExchangeSource`] reads a partition of one.

use super::compression::SAMPLE_BYTES;
use super::{
    Compression, CompressionChoice, ExchangeId, ExchangeTransport, Fetch, Frame, FrameEncoding, Partitioning,
    StreamCompression, WAIT_SLICE, wait_writable,
};
use crate::execution::arrivals::{Arrival, ArrivingSource};
use crate::execution::interrupt;
use crate::execution::physical::{LocalSinkState, PhysicalOperator, SourceState};
use parking_lot::Mutex;
use pintaildb_common::Result;
use pintaildb_common::hash::{combine_hash, hash_vector};
use pintaildb_common::sort_key::{NullOrder, OrderModifiers, OrderType};
use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::codec::{FrameWriter, decode_frame};
use pintaildb_common::vector::{DataChunk, SelectionVector, Vector};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Writes the rows of its child into an exchange, split into partitions by [`Partitioning`]. It is one producer of
/// the exchange: it tells the transport it is done when it finalizes.
#[derive(Debug)]
pub struct PhysicalExchangeSink {
    pub types: Vec<LogicalType>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
    pub transport: Arc<dyn ExchangeTransport>,
    pub id: ExchangeId,
    pub partitioning: Partitioning,
    /// how many partitions the exchange has
    pub partitions: usize,
    /// the frames a serial pipeline is filling
    serial: Mutex<Option<Output>>,
    /// how many rows a round-robin exchange has dealt out, so that the next chunk starts where the last stopped
    dealt: AtomicUsize,
    /// what it sent, where another sink tells of it ([`Self::sent`])
    sent: Option<Arc<Sent>>,
    /// what a sink below it sent into the same exchange, for a profile
    sent_below: Option<Arc<Sent>>,
}

/// The rows a sink sent, and the bytes of their frames.
#[derive(Debug, Default)]
pub(super) struct Sent {
    rows: AtomicU64,
    bytes: AtomicU64,
}

/// What a thread of a parallel exchange sink keeps: whether the transport asked it to pause, and its frames.
struct LocalExchange {
    paused: bool,
    output: Output,
}

/// The frames a producer is filling when the transport wants encoded frames: one for each partition, or one for all
/// of a broadcast, whose frames every partition gets.
#[derive(Debug)]
struct Output {
    encoding: Option<FrameEncoding>,
    writers: Vec<FrameWriter>,
    /// whether each writer's next frame is compressed: each is a stream of its own
    choices: Vec<CompressionChoice>,
}

impl PhysicalExchangeSink {
    pub fn new(
        child: Box<dyn PhysicalOperator>,
        transport: Arc<dyn ExchangeTransport>,
        id: ExchangeId,
        partitioning: Partitioning,
        partitions: usize,
    ) -> Self {
        Self {
            types: child.types().to_vec(),
            children: vec![child],
            transport,
            id,
            partitioning,
            partitions,
            serial: Mutex::new(None),
            dealt: AtomicUsize::new(0),
            sent: None,
            sent_below: None,
        }
    }

    /// A second way into exchange `id`, for rows of `types` that skip what is below its sink (`skip.rs`): that sink
    /// tells the transport when they are done, so this one never finalizes.
    pub(super) fn without_child(
        types: Vec<LogicalType>,
        transport: Arc<dyn ExchangeTransport>,
        id: ExchangeId,
        partitioning: Partitioning,
        partitions: usize,
    ) -> Self {
        Self {
            types,
            children: Vec::new(),
            transport,
            id,
            partitioning,
            partitions,
            serial: Mutex::new(None),
            dealt: AtomicUsize::new(0),
            sent: Some(Arc::default()),
            sent_below: None,
        }
    }

    /// What it sends, of a sink [`Self::without_child`].
    pub(super) fn sent(&self) -> Arc<Sent> {
        Arc::clone(self.sent.as_ref().expect("a sink without a child"))
    }

    /// A profile shows `sent` with what this sink sends.
    pub(super) fn with_sent_below(self, sent: Arc<Sent>) -> Self {
        Self {
            sent_below: Some(sent),
            ..self
        }
    }

    /// For a profile: it sent `rows` rows, and frames of `bytes`.
    fn add_sent(&self, rows: u64, bytes: u64) {
        if let Some(sent) = &self.sent {
            sent.rows.fetch_add(rows, Ordering::Relaxed);
            sent.bytes.fetch_add(bytes, Ordering::Relaxed);
        } else if let Some(profiler) = crate::execution::profiler::current() {
            profiler.add_sent(self, rows, bytes);
        }
    }

    /// Sends the frames of a serial pipeline that are not yet full.
    pub(super) fn flush_serial(&self) -> Result<()> {
        match self.serial.lock().take() {
            Some(mut out) => self.flush(&mut out).map(|_| ()),
            None => Ok(()),
        }
    }

    /// [`PhysicalOperator::sink_local`] of rows whose keys have `hashes`, of a hash exchange.
    pub(super) fn sink_hashed(&self, local: &mut LocalSinkState, chunk: &DataChunk, hashes: &Vector) -> Result<()> {
        let local = local.downcast_mut::<LocalExchange>().expect("exchange sink state");
        if !self.route(chunk, Some(hashes), &mut local.output)? {
            local.paused = true;
        }
        Ok(())
    }

    fn output(&self) -> Output {
        let encoding = self.transport.encoding();
        let writers = match (encoding, &self.partitioning) {
            (None, _) => 0,
            (Some(_), Partitioning::Broadcast | Partitioning::Gather) => 1,
            (Some(_), Partitioning::Hash(_) | Partitioning::Range(_) | Partitioning::RoundRobin) => self.partitions,
        };
        let policy = encoding.map_or(StreamCompression::None, |e| e.compression);
        Output {
            encoding,
            writers: (0..writers).map(|_| FrameWriter::new(Compression::None)).collect(),
            choices: (0..writers).map(|_| CompressionChoice::new(policy)).collect(),
        }
    }

    /// Sends `chunk` to `partition`, or adds it to that partition's frame, which goes once it is full.
    fn send(&self, out: &mut Output, partition: usize, chunk: DataChunk) -> Result<bool> {
        let Some(encoding) = out.encoding else {
            return self.transport.push(self.id, partition, chunk.into());
        };
        let writer = if out.writers.len() == 1 { 0 } else { partition };
        out.writers[writer].append(&chunk)?;
        if out.writers[writer].len() >= encoding.target_bytes {
            self.flush_one(out, writer)
        } else {
            Ok(true)
        }
    }

    /// Sends the frame of writer `writer`: to every partition for a broadcast.
    fn flush_one(&self, out: &mut Output, writer: usize) -> Result<bool> {
        let (frame_writer, choice) = (&mut out.writers[writer], &mut out.choices[writer]);
        if choice.needs_sample() {
            let (plain, stored, elapsed) = frame_writer.measure_lz4(SAMPLE_BYTES);
            choice.measure(plain, stored, elapsed);
        }
        let compression = choice.next();
        let plain = frame_writer.len();
        frame_writer.set_compression(compression);
        let started = Instant::now();
        let encoded = frame_writer.finish()?;
        if compression == Compression::Lz4 {
            choice.measure(plain, encoded.bytes.len(), started.elapsed());
        }
        choice.sent(compression);
        let copies = if matches!(self.partitioning, Partitioning::Broadcast) {
            self.partitions
        } else {
            1
        };
        self.add_sent(0, (encoded.bytes.len() * copies) as u64);
        let frame = Frame::Encoded(Arc::new(encoded));
        if matches!(self.partitioning, Partitioning::Broadcast) {
            let mut writable = true;
            for partition in 0..self.partitions {
                writable &= self.transport.push(self.id, partition, frame.clone())?;
            }
            Ok(writable)
        } else {
            self.transport.push(self.id, writer, frame)
        }
    }

    /// Sends the frames not yet full.
    fn flush(&self, out: &mut Output) -> Result<bool> {
        let mut writable = true;
        for writer in 0..out.writers.len() {
            if !out.writers[writer].is_empty() {
                writable &= self.flush_one(out, writer)?;
            }
        }
        Ok(writable)
    }

    /// Pushes the rows of `chunk` into the partitions they go to. Returns whether the producer may go on without
    /// pausing. `hashes` are those of the keys of a hash exchange, if they are known.
    fn route(&self, chunk: &DataChunk, hashes: Option<&Vector>, out: &mut Output) -> Result<bool> {
        if chunk.is_empty() {
            return Ok(true);
        }
        self.add_sent(chunk.len() as u64, 0);
        let mut writable = true;
        match &self.partitioning {
            Partitioning::Gather => writable &= self.send(out, 0, chunk.clone())?,
            // a broadcast's frame is encoded once, for every partition
            Partitioning::Broadcast if out.encoding.is_some() => writable &= self.send(out, 0, chunk.clone())?,
            Partitioning::Broadcast => {
                for partition in 0..self.partitions {
                    writable &= self.send(out, partition, chunk.clone())?;
                }
            }
            Partitioning::Hash(_) | Partitioning::Range(_) | Partitioning::RoundRobin => {
                for (partition, rows) in self.split(chunk, hashes)?.into_iter().enumerate() {
                    if rows.is_empty() {
                        continue;
                    }
                    let piece = if rows.len() == chunk.len() {
                        chunk.clone()
                    } else {
                        let count = rows.len();
                        let mut piece = chunk.clone();
                        piece.slice(&SelectionVector::from_vec(rows), count);
                        piece
                    };
                    writable &= self.send(out, partition, piece)?;
                }
            }
        }
        Ok(writable)
    }

    /// The rows of `chunk` for each partition, by the hash of the key columns or the ranges of their sort keys.
    fn split(&self, chunk: &DataChunk, hashes: Option<&Vector>) -> Result<Vec<Vec<u32>>> {
        let count = chunk.len();
        let mut rows = vec![Vec::new(); self.partitions];
        if self.partitions == 1 {
            rows[0] = (0..count as u32).collect();
            return Ok(rows);
        }
        let keys = match &self.partitioning {
            Partitioning::Hash(keys) => keys,
            Partitioning::Range(ranges) => {
                for (row, partition) in ranges.partitions(chunk, count)?.into_iter().enumerate() {
                    rows[partition].push(row as u32);
                }
                return Ok(rows);
            }
            Partitioning::RoundRobin => {
                let first = self.dealt.fetch_add(count, Ordering::Relaxed);
                for row in 0..count {
                    rows[(first + row) % self.partitions].push(row as u32);
                }
                return Ok(rows);
            }
            Partitioning::Broadcast | Partitioning::Gather => unreachable!("only hash and range exchanges split rows"),
        };
        let made;
        let hashes = match hashes {
            Some(hashes) => hashes,
            None => {
                let (first, rest) = keys.split_first().expect("a hash exchange has keys");
                let mut hashes = hash_vector(chunk.column(*first), count)?;
                for &key in rest {
                    combine_hash(&mut hashes, chunk.column(key), count)?;
                }
                hashes.flatten(count);
                made = hashes;
                &made
            }
        };
        let partitions = self.partitions as u128;
        for (row, &hash) in hashes.data::<u64>()[..count].iter().enumerate() {
            // the high bits pick the partition, so the hash tables after the exchange, which use the low bits,
            // still spread their rows
            let partition = ((hash as u128 * partitions) >> 64) as usize;
            rows[partition].push(row as u32);
        }
        Ok(rows)
    }
}

/// `ASC NULLS LAST` and the like, for `EXPLAIN`.
fn order_text(order: OrderModifiers) -> &'static str {
    match (order.order, order.nulls) {
        (OrderType::Ascending, NullOrder::NullsFirst) => "ASC NULLS FIRST",
        (OrderType::Ascending, NullOrder::NullsLast) => "ASC NULLS LAST",
        (OrderType::Descending, NullOrder::NullsFirst) => "DESC NULLS FIRST",
        (OrderType::Descending, NullOrder::NullsLast) => "DESC NULLS LAST",
    }
}

impl PhysicalOperator for PhysicalExchangeSink {
    fn name(&self) -> &'static str {
        "EXCHANGE_SINK"
    }
    fn explain_details(&self) -> Vec<String> {
        let partitioning = match &self.partitioning {
            Partitioning::Hash(keys) => {
                let keys: Vec<String> = keys.iter().map(|k| format!("#{k}")).collect();
                format!("Hash: {}", keys.join(", "))
            }
            Partitioning::Broadcast => "Broadcast".to_string(),
            Partitioning::Gather => "Gather".to_string(),
            Partitioning::RoundRobin => "Round robin".to_string(),
            Partitioning::Range(ranges) => {
                let keys: Vec<String> = ranges
                    .keys
                    .iter()
                    .map(|(k, order)| format!("#{k} {}", order_text(*order)))
                    .collect();
                format!("Range: {} ({} bounds)", keys.join(", "), ranges.bounds.len())
            }
        };
        vec![
            partitioning,
            format!("Partitions: {}", self.partitions),
            format!("Exchange: {}", self.id.exchange),
        ]
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[Box<dyn PhysicalOperator>] {
        &self.children
    }
    fn is_sink(&self) -> bool {
        true
    }
    /// The thread that runs a serial pipeline waits here when the exchange is full; fragments run on threads of
    /// their own (`run_fragments`), so that holds up no worker.
    fn sink(&self, chunk: &DataChunk) -> Result<()> {
        let writable = {
            let mut serial = self.serial.lock();
            let out = serial.get_or_insert_with(|| self.output());
            self.route(chunk, None, out)?
        };
        if !writable {
            wait_writable(self.transport.as_ref(), self.id)?;
        }
        Ok(())
    }
    /// The frames not yet full go even past the cap: the producer has nothing more to send.
    fn finalize(&self) -> Result<()> {
        self.flush_serial()?;
        if let Some(below) = &self.sent_below {
            self.add_sent(below.rows.load(Ordering::Relaxed), below.bytes.load(Ordering::Relaxed));
        }
        self.transport.producer_done(self.id)
    }
    fn parallel_sink(&self) -> bool {
        true
    }
    fn local_sink_state(&self) -> LocalSinkState {
        Box::new(LocalExchange {
            paused: false,
            output: self.output(),
        })
    }
    /// A worker doesn't wait: the chunk goes in, and the worker stops at the end of its morsel.
    fn sink_local(&self, local: &mut LocalSinkState, _batch: usize, chunk: &DataChunk) -> Result<()> {
        let local = local.downcast_mut::<LocalExchange>().expect("exchange sink state");
        if !self.route(chunk, None, &mut local.output)? {
            local.paused = true;
        }
        Ok(())
    }
    fn combine_local(&self, local: LocalSinkState) -> Result<()> {
        let mut local = local.downcast::<LocalExchange>().expect("exchange sink state");
        self.flush(&mut local.output).map(|_| ())
    }
    fn pause_local(&self, local: &mut LocalSinkState) -> bool {
        std::mem::take(
            &mut local
                .downcast_mut::<LocalExchange>()
                .expect("exchange sink state")
                .paused,
        )
    }
    fn wait_resume(&self) -> Result<()> {
        wait_writable(self.transport.as_ref(), self.id)
    }
}

/// Where a [`PhysicalExchangeSource`] is: the sequence number of the next frame to read, and the chunks of an encoded
/// frame not yet handed on.
struct SourceRead {
    next: u64,
    decoded: VecDeque<DataChunk>,
}

/// Reads one partition of an exchange, frame by frame, until its producers are done: on several threads as an
/// [`ArrivingSource`], or on one.
#[derive(Debug)]
pub struct PhysicalExchangeSource {
    pub types: Vec<LogicalType>,
    pub transport: Arc<dyn ExchangeTransport>,
    pub id: ExchangeId,
    pub partition: usize,
}

impl PhysicalOperator for PhysicalExchangeSource {
    fn name(&self) -> &'static str {
        "EXCHANGE_SOURCE"
    }
    fn explain_details(&self) -> Vec<String> {
        // what a profile shows of it is what all partitions read: the partition is that of one copy
        vec![format!("Exchange: {}", self.id.exchange)]
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn is_source(&self) -> bool {
        true
    }
    fn arriving_source(&self) -> Option<&dyn ArrivingSource> {
        Some(self)
    }
    fn source_state(&self) -> SourceState {
        Box::new(SourceRead {
            next: 0,
            decoded: VecDeque::new(),
        })
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        crate::execution::workers::assert_may_wait();
        self.read(state)
    }
}

impl PhysicalExchangeSource {
    /// The next chunk, waiting for it: for the fragment that reads the partition ([`PhysicalOperator::get_data`]), or a
    /// gather.
    pub(super) fn read(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let SourceRead { next, decoded } = state.downcast_mut::<SourceRead>().expect("exchange source state");
        loop {
            if let Some(chunk) = decoded.pop_front() {
                return Ok(Some(chunk));
            }
            match self.transport.fetch(self.id, self.partition, *next)? {
                Fetch::Frame(frame) => {
                    // acknowledged at once for now: a replay window that keeps frames for a consumer that restarts
                    // comes with task retry (docs/DISTRIBUTED.md §5.1)
                    self.transport.acknowledge(self.id, self.partition, *next)?;
                    *next += 1;
                    match frame {
                        Frame::Chunk(chunk) if !chunk.is_empty() => return Ok(Some(chunk)),
                        Frame::Chunk(_) => {}
                        Frame::Encoded(frame) => decoded.extend(
                            decode_frame(&frame.bytes, &self.types)?
                                .into_iter()
                                .filter(|chunk| !chunk.is_empty()),
                        ),
                    }
                }
                Fetch::Finished => return Ok(None),
                Fetch::NotReady => {
                    while !self.transport.wait_readable(self.id, self.partition, *next, WAIT_SLICE) {
                        interrupt::check()?;
                    }
                }
            }
        }
    }
}

impl ArrivingSource for PhysicalExchangeSource {
    fn take(&self, number: usize) -> Result<Arrival> {
        Ok(match self.transport.fetch(self.id, self.partition, number as u64)? {
            Fetch::Frame(frame) => {
                // at once, as in `get_data`
                self.transport.acknowledge(self.id, self.partition, number as u64)?;
                Arrival::Frame(frame)
            }
            Fetch::NotReady => Arrival::NotYet,
            Fetch::Finished => Arrival::End,
        })
    }
    fn wait(&self, number: usize, timeout: Duration) {
        crate::execution::workers::assert_may_wait();
        self.transport
            .wait_readable(self.id, self.partition, number as u64, timeout);
    }
    fn leave(&self) {
        self.transport.leave(self.id, self.partition);
    }
    fn chunks(&self, frame: Frame) -> Result<Vec<DataChunk>> {
        let mut chunks = match frame {
            Frame::Chunk(chunk) => vec![chunk],
            Frame::Encoded(frame) => decode_frame(&frame.bytes, &self.types)?,
        };
        chunks.retain(|chunk| !chunk.is_empty());
        Ok(chunks)
    }
}
