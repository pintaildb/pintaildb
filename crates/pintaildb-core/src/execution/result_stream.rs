// Ported from cpp-baseline/src/main/buffered_data/ (`BufferedData`, `BatchedBufferedData`) @ rust-port-baseline
//
//! A query result that goes to its reader while the query runs (`StreamQueryResult`), instead of being gathered
//! first. C++ pauses its tasks once the buffer of a stream is full; pintail's executor can't pause, so the result
//! collector sends each chunk through a bounded channel, and a reader that falls behind holds the query back until it
//! catches up. Only the query's own thread waits for the reader: the threads of a parallel pipeline stop taking
//! morsels instead, so that a stream nobody reads doesn't keep the threads other queries need.
//!
//! What the query holds that others wait for (`StreamHold`) it gives up before it waits for the reader.

use parking_lot::{Condvar, Mutex};
use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::DataChunk;
use pintaildb_common::{Error, ErrorKind, Result};
use std::collections::VecDeque;
use std::sync::{Arc, Weak};

/// How many chunks a stream holds for its reader before the query waits (`BufferedData::BUFFER_SIZE`, in chunks).
pub const STREAM_BUFFER_CHUNKS: usize = 4;

/// What a streaming result gives its reader: the names and types of its columns once, then its rows a chunk at a
/// time, in the order the query gives them.
#[derive(Debug)]
pub enum StreamItem {
    Columns {
        names: Vec<String>,
        types: Vec<LogicalType>,
    },
    Chunk(DataChunk),
}

/// The error of a streaming query whose reader stopped reading.
const READER_STOPPED: &str = "The reader of the query result stopped reading";

/// The error a reader of a streaming query gives to stop it (from the callback of `query_stream`), which closes the
/// result without failing the query's transaction.
pub fn reader_stopped() -> Error {
    Error::new(ErrorKind::Interrupt, READER_STOPPED)
}

/// Whether `error` is that of a streaming query whose reader stopped: the result was closed, not the query failed.
/// It leaves the transaction as it was, as C++ cleans up a closed stream with `invalidate_transaction = false`.
pub fn is_reader_stopped(error: &Error) -> bool {
    error.kind == ErrorKind::Interrupt && error.message == READER_STOPPED
}

/// What a streaming query holds that others may wait for, while it waits for its reader.
pub trait StreamHold: std::fmt::Debug + Send + Sync {
    /// Whether somebody waits for it.
    fn is_wanted(&self) -> bool;
    /// Gives it up. No thread of the query is reading a table.
    fn give_up(&self);
}

#[derive(Debug, Default)]
struct Channel {
    state: Mutex<ChannelState>,
    /// there is room, an item, or an end gone, or somebody wants what the query holds
    changed: Condvar,
}

#[derive(Debug, Default)]
struct ChannelState {
    items: VecDeque<StreamItem>,
    sender_gone: bool,
    reader_gone: bool,
}

/// Where a streaming query sends its result.
#[derive(Debug)]
pub struct ResultSender {
    channel: Arc<Channel>,
    hold: Option<Arc<dyn StreamHold>>,
}

/// Where its reader receives it.
#[derive(Debug)]
pub struct ResultReceiver(Arc<Channel>);

/// Has the query of a stream look again whether what it holds is wanted, if it waits for its reader.
#[derive(Debug, Clone)]
pub struct StreamWaker(Weak<Channel>);

/// A stream for one query result: what the query sends to, and what the reader receives from.
pub fn result_stream() -> (ResultSender, ResultReceiver) {
    let channel = Arc::new(Channel::default());
    let sender = ResultSender {
        channel: channel.clone(),
        hold: None,
    };
    (sender, ResultReceiver(channel))
}

impl ResultSender {
    /// Says what the query holds from now on.
    pub fn set_hold(&mut self, hold: Arc<dyn StreamHold>) {
        self.hold = Some(hold);
    }

    pub fn waker(&self) -> StreamWaker {
        StreamWaker(Arc::downgrade(&self.channel))
    }

    /// Sends `item`, waiting while the reader has [`STREAM_BUFFER_CHUNKS`] chunks it hasn't read. An error once the
    /// reader is gone, which stops the query. Only for the query's own thread, with no other reading a table.
    pub fn send(&self, item: StreamItem) -> Result<()> {
        let mut state = self.channel.state.lock();
        loop {
            if state.reader_gone {
                return Err(reader_stopped());
            }
            if state.items.len() < STREAM_BUFFER_CHUNKS {
                state.items.push_back(item);
                self.channel.changed.notify_all();
                return Ok(());
            }
            match self.hold.as_ref().filter(|hold| hold.is_wanted()) {
                Some(hold) => {
                    drop(state);
                    hold.give_up();
                    state = self.channel.state.lock();
                }
                None => self.channel.changed.wait(&mut state),
            }
        }
    }

    /// Sends `item` if the reader has room for it, without waiting: `item` back if it has none. An error once the
    /// reader is gone, which stops the query.
    pub fn try_send(&self, item: StreamItem) -> Result<Option<StreamItem>> {
        let mut state = self.channel.state.lock();
        if state.reader_gone {
            return Err(reader_stopped());
        }
        if state.items.len() >= STREAM_BUFFER_CHUNKS {
            return Ok(Some(item));
        }
        state.items.push_back(item);
        self.channel.changed.notify_all();
        Ok(None)
    }
}

impl Drop for ResultSender {
    fn drop(&mut self) {
        self.channel.state.lock().sender_gone = true;
        self.channel.changed.notify_all();
    }
}

impl ResultReceiver {
    /// The next item, waiting for the query to send it; `None` once it has sent all.
    pub fn recv(&self) -> Option<StreamItem> {
        let mut state = self.0.state.lock();
        loop {
            if let Some(item) = state.items.pop_front() {
                self.0.changed.notify_all();
                return Some(item);
            }
            if state.sender_gone {
                return None;
            }
            self.0.changed.wait(&mut state);
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = StreamItem> + '_ {
        std::iter::from_fn(|| self.recv())
    }
}

impl Drop for ResultReceiver {
    fn drop(&mut self) {
        let unread = {
            let mut state = self.0.state.lock();
            state.reader_gone = true;
            std::mem::take(&mut state.items)
        };
        self.0.changed.notify_all();
        drop(unread);
    }
}

impl StreamWaker {
    pub fn is_same(&self, other: &Self) -> bool {
        Weak::ptr_eq(&self.0, &other.0)
    }

    pub fn wake(&self) {
        if let Some(channel) = self.0.upgrade() {
            // a query between looking and waiting has the lock: it would miss this otherwise
            let _state = channel.state.lock();
            channel.changed.notify_all();
        }
    }
}
