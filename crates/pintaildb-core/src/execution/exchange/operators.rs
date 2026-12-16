//! The operators at the ends of a fragment: [`PhysicalExchangeSink`] writes into an exchange,
//! [`PhysicalExchangeSource`] reads a partition of one.

use super::{ExchangeId, ExchangeTransport, Fetch, Partitioning, WAIT_SLICE, wait_writable};
use crate::execution::interrupt;
use crate::execution::physical::{LocalSinkState, PhysicalOperator, SourceState};
use pintaildb_common::Result;
use pintaildb_common::hash::{combine_hash, hash_vector};
use pintaildb_common::sort_key::{NullOrder, OrderModifiers, OrderType};
use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::{DataChunk, SelectionVector};
use std::sync::Arc;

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
}

/// What a thread of a parallel exchange sink keeps: whether the transport asked it to pause.
struct LocalExchange {
    paused: bool,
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
        }
    }

    /// Pushes the rows of `chunk` into the partitions they go to. Returns whether the producer may go on without
    /// pausing.
    fn route(&self, chunk: &DataChunk) -> Result<bool> {
        if chunk.is_empty() {
            return Ok(true);
        }
        let mut writable = true;
        match &self.partitioning {
            Partitioning::Gather => writable &= self.transport.push(self.id, 0, chunk.clone())?,
            Partitioning::Broadcast => {
                for partition in 0..self.partitions {
                    writable &= self.transport.push(self.id, partition, chunk.clone())?;
                }
            }
            Partitioning::Hash(_) | Partitioning::Range(_) => {
                for (partition, rows) in self.split(chunk)?.into_iter().enumerate() {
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
                    writable &= self.transport.push(self.id, partition, piece)?;
                }
            }
        }
        Ok(writable)
    }

    /// The rows of `chunk` for each partition, by the hash of the key columns or the ranges of their sort keys.
    fn split(&self, chunk: &DataChunk) -> Result<Vec<Vec<u32>>> {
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
            Partitioning::Broadcast | Partitioning::Gather => unreachable!("only hash and range exchanges split rows"),
        };
        let (first, rest) = keys.split_first().expect("a hash exchange has keys");
        let mut hashes = hash_vector(chunk.column(*first), count)?;
        for &key in rest {
            combine_hash(&mut hashes, chunk.column(key), count)?;
        }
        hashes.flatten(count);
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
        if !self.route(chunk)? {
            wait_writable(self.transport.as_ref(), self.id)?;
        }
        Ok(())
    }
    fn finalize(&self) -> Result<()> {
        self.transport.producer_done(self.id)
    }
    fn parallel_sink(&self) -> bool {
        true
    }
    fn local_sink_state(&self) -> LocalSinkState {
        Box::new(LocalExchange { paused: false })
    }
    /// A worker doesn't wait: the chunk goes in, and the worker stops at the end of its morsel.
    fn sink_local(&self, local: &mut LocalSinkState, _batch: usize, chunk: &DataChunk) -> Result<()> {
        if !self.route(chunk)? {
            local
                .downcast_mut::<LocalExchange>()
                .expect("exchange sink state")
                .paused = true;
        }
        Ok(())
    }
    fn combine_local(&self, _local: LocalSinkState) -> Result<()> {
        Ok(())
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

/// Reads one partition of an exchange, frame by frame, until its producers are done.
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
        vec![
            format!("Exchange: {}", self.id.exchange),
            format!("Partition: {}", self.partition),
        ]
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn is_source(&self) -> bool {
        true
    }
    /// the sequence number of the next frame to read
    fn source_state(&self) -> SourceState {
        Box::new(0u64)
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let next = state.downcast_mut::<u64>().expect("exchange source state");
        loop {
            match self.transport.fetch(self.id, self.partition, *next)? {
                Fetch::Frame(chunk) => {
                    // acknowledged at once for now: a replay window that keeps frames for a consumer that restarts
                    // comes with task retry (docs/DISTRIBUTED.md §5.1)
                    self.transport.acknowledge(self.id, self.partition, *next)?;
                    *next += 1;
                    if !chunk.is_empty() {
                        return Ok(Some(chunk));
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
