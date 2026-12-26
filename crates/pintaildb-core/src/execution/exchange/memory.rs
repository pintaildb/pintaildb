//! [`InMemoryTransport`]: the exchanges of fragments that run in this process.

use super::{ExchangeId, ExchangeSpec, ExchangeTransport, Fetch, Frame, FrameEncoding, PartitionStatistics};
use parking_lot::{Condvar, Mutex};
use pintaildb_common::{Error, ErrorKind, Result};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

/// How the error of a call on a failed exchange starts: it only repeats another fragment's error.
const ECHO: &str = "Exchange failed: ";

/// Whether `error` only repeats the failure of another fragment (see [`super::run_fragments`]).
pub fn is_echo(error: &Error) -> bool {
    error.message.starts_with(ECHO)
}

/// Exchanges kept in memory: frames are chunks, and producers and consumers share them directly.
#[derive(Debug, Default)]
pub struct InMemoryTransport {
    exchanges: Mutex<HashMap<ExchangeId, Arc<Exchange>>>,
    /// whether producers encode their frames, as for a transport between machines
    encoding: Option<FrameEncoding>,
}

#[derive(Debug)]
struct Exchange {
    state: Mutex<State>,
    /// woken when frames arrive, are acknowledged, the producers finish, or the exchange fails
    changed: Condvar,
}

#[derive(Debug)]
struct State {
    spec: ExchangeSpec,
    partitions: Vec<Partition>,
    /// the bytes of the frames held, of all partitions
    held: usize,
    /// the most `held` has been
    peak: usize,
    producers_left: usize,
    failure: Option<String>,
}

#[derive(Debug, Default)]
struct Partition {
    /// frames not yet acknowledged, with their bytes; the first has sequence number `first`
    frames: VecDeque<(Frame, usize)>,
    first: u64,
    statistics: PartitionStatistics,
    /// whether its consumer ended ([`ExchangeTransport::leave`])
    left: bool,
}

impl Partition {
    fn next(&self) -> u64 {
        self.first + self.frames.len() as u64
    }
}

impl State {
    fn check(&self) -> Result<()> {
        match &self.failure {
            Some(message) => Err(Error::new(ErrorKind::Executor, format!("{ECHO}{message}"))),
            None => Ok(()),
        }
    }

    fn partition(&mut self, partition: usize) -> Result<&mut Partition> {
        let count = self.partitions.len();
        self.partitions.get_mut(partition).ok_or_else(|| {
            Error::new(
                ErrorKind::Internal,
                format!("exchange has {count} partitions, not partition {partition}"),
            )
        })
    }

    fn writable(&self) -> bool {
        self.held < self.spec.byte_cap
    }
}

impl InMemoryTransport {
    pub fn new() -> Self {
        Self::default()
    }

    /// One whose producers encode their frames, which its consumers decode: the path of a transport between machines,
    /// in one process.
    pub fn encoded(encoding: FrameEncoding) -> Self {
        Self {
            encoding: Some(encoding),
            ..Self::default()
        }
    }

    /// The most bytes exchange `id` has held at once: its cap, and what producers sent past it before they paused.
    pub fn peak_bytes(&self, id: ExchangeId) -> Result<usize> {
        Ok(self.exchange(id)?.state.lock().peak)
    }

    fn exchange(&self, id: ExchangeId) -> Result<Arc<Exchange>> {
        self.exchanges
            .lock()
            .get(&id)
            .cloned()
            .ok_or_else(|| Error::new(ErrorKind::Internal, format!("exchange {id:?} is not open")))
    }
}

impl ExchangeTransport for InMemoryTransport {
    fn open(&self, id: ExchangeId, spec: ExchangeSpec) -> Result<()> {
        if spec.partitions == 0 || spec.producers == 0 {
            return Err(Error::new(
                ErrorKind::Internal,
                "an exchange needs partitions and producers",
            ));
        }
        let exchange = Exchange {
            state: Mutex::new(State {
                spec,
                partitions: (0..spec.partitions).map(|_| Partition::default()).collect(),
                held: 0,
                peak: 0,
                producers_left: spec.producers,
                failure: None,
            }),
            changed: Condvar::new(),
        };
        let mut exchanges = self.exchanges.lock();
        if exchanges.contains_key(&id) {
            return Err(Error::new(
                ErrorKind::Internal,
                format!("exchange {id:?} is open already"),
            ));
        }
        exchanges.insert(id, Arc::new(exchange));
        Ok(())
    }

    fn encoding(&self) -> Option<FrameEncoding> {
        self.encoding
    }

    fn push(&self, id: ExchangeId, partition: usize, frame: Frame) -> Result<bool> {
        let exchange = self.exchange(id)?;
        let mut state = exchange.state.lock();
        state.check()?;
        if state.producers_left == 0 {
            return Err(Error::new(
                ErrorKind::Internal,
                format!("exchange {id:?} has no producers left"),
            ));
        }
        let bytes = frame.bytes();
        let rows = frame.rows();
        let target = state.partition(partition)?;
        target.statistics.frames += 1;
        target.statistics.rows += rows;
        target.statistics.bytes += bytes as u64;
        if !target.left {
            target.frames.push_back((frame, bytes));
            state.held += bytes;
            state.peak = state.peak.max(state.held);
        }
        let writable = state.writable();
        drop(state);
        exchange.changed.notify_all();
        Ok(writable)
    }

    fn producer_done(&self, id: ExchangeId) -> Result<()> {
        let exchange = self.exchange(id)?;
        let mut state = exchange.state.lock();
        state.check()?;
        state.producers_left = state
            .producers_left
            .checked_sub(1)
            .ok_or_else(|| Error::new(ErrorKind::Internal, format!("exchange {id:?} has no producers left")))?;
        drop(state);
        exchange.changed.notify_all();
        Ok(())
    }

    fn fetch(&self, id: ExchangeId, partition: usize, sequence: u64) -> Result<Fetch> {
        let exchange = self.exchange(id)?;
        let mut state = exchange.state.lock();
        state.check()?;
        let done = state.producers_left == 0;
        let source = state.partition(partition)?;
        if sequence < source.first {
            return Err(Error::new(
                ErrorKind::Internal,
                format!("frame {sequence} of partition {partition} of {id:?} was acknowledged already"),
            ));
        }
        Ok(match source.frames.get((sequence - source.first) as usize) {
            Some((frame, _)) => Fetch::Frame(frame.clone()),
            None if done && sequence >= source.next() => Fetch::Finished,
            None => Fetch::NotReady,
        })
    }

    fn acknowledge(&self, id: ExchangeId, partition: usize, sequence: u64) -> Result<()> {
        let exchange = self.exchange(id)?;
        let mut state = exchange.state.lock();
        state.check()?;
        let target = state.partition(partition)?;
        if sequence >= target.next() {
            return Err(Error::new(
                ErrorKind::Internal,
                format!("frame {sequence} of partition {partition} of {id:?} was never fetched"),
            ));
        }
        let mut freed = 0;
        while target.first <= sequence {
            let (_, bytes) = target
                .frames
                .pop_front()
                .expect("frames up to the next sequence number");
            target.first += 1;
            freed += bytes;
        }
        state.held -= freed;
        drop(state);
        if freed > 0 {
            exchange.changed.notify_all();
        }
        Ok(())
    }

    fn leave(&self, id: ExchangeId, partition: usize) {
        let Ok(exchange) = self.exchange(id) else { return };
        let mut state = exchange.state.lock();
        let Ok(target) = state.partition(partition) else { return };
        target.left = true;
        let freed: usize = target.frames.drain(..).map(|(_, bytes)| bytes).sum();
        state.held -= freed;
        drop(state);
        exchange.changed.notify_all();
    }

    fn wait_readable(&self, id: ExchangeId, partition: usize, sequence: u64, timeout: Duration) -> bool {
        let Ok(exchange) = self.exchange(id) else { return true };
        let mut state = exchange.state.lock();
        let ready = |state: &State| {
            state.failure.is_some()
                || state.producers_left == 0
                || state
                    .partitions
                    .get(partition)
                    .is_none_or(|p| p.left || sequence < p.next())
        };
        if !ready(&state) {
            exchange.changed.wait_for(&mut state, timeout);
        }
        ready(&state)
    }

    fn wait_writable(&self, id: ExchangeId, timeout: Duration) -> bool {
        let Ok(exchange) = self.exchange(id) else { return true };
        let mut state = exchange.state.lock();
        let ready = |state: &State| state.failure.is_some() || state.writable();
        if !ready(&state) {
            exchange.changed.wait_for(&mut state, timeout);
        }
        ready(&state)
    }

    fn fail(&self, id: ExchangeId, message: &str) {
        let Ok(exchange) = self.exchange(id) else { return };
        let mut state = exchange.state.lock();
        // the first failure is the one that counts; what fails because of it only repeats it
        if state.failure.is_none() {
            let message = message.strip_prefix(ECHO).unwrap_or(message);
            state.failure = Some(message.to_string());
        }
        drop(state);
        exchange.changed.notify_all();
    }

    fn statistics(&self, id: ExchangeId) -> Result<Vec<PartitionStatistics>> {
        let exchange = self.exchange(id)?;
        let state = exchange.state.lock();
        Ok(state.partitions.iter().map(|p| p.statistics).collect())
    }

    fn close(&self, id: ExchangeId) {
        if let Some(exchange) = self.exchanges.lock().remove(&id) {
            exchange
                .state
                .lock()
                .failure
                .get_or_insert_with(|| "the exchange was closed".to_string());
            exchange.changed.notify_all();
        }
    }
}
