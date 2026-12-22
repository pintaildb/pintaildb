// Ported from cpp-baseline/src/main/buffered_data/ (`BufferedData`, `BatchedBufferedData`) @ rust-port-baseline
//
//! A query result that goes to its reader while the query runs (`StreamQueryResult`), instead of being gathered
//! first. C++ pauses its tasks once the buffer of a stream is full; pintail's executor can't pause, so the result
//! collector sends each chunk through a bounded channel, and a reader that falls behind holds the query back until it
//! catches up. Only the query's own thread waits for the reader: the threads of a parallel pipeline stop taking
//! morsels instead, so that a stream nobody reads doesn't keep the threads other queries need.

use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::DataChunk;
use pintaildb_common::{Error, ErrorKind, Result};
use std::sync::mpsc;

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

/// Where a streaming query sends its result.
#[derive(Debug, Clone)]
pub struct ResultSender(mpsc::SyncSender<StreamItem>);

/// A stream for one query result: what the query sends to, and what the reader receives from.
pub fn result_stream() -> (ResultSender, mpsc::Receiver<StreamItem>) {
    let (sender, receiver) = mpsc::sync_channel(STREAM_BUFFER_CHUNKS);
    (ResultSender(sender), receiver)
}

impl ResultSender {
    /// Sends `item`, waiting while the reader has [`STREAM_BUFFER_CHUNKS`] chunks it hasn't read. An error once the
    /// reader is gone, which stops the query.
    pub fn send(&self, item: StreamItem) -> Result<()> {
        self.0.send(item).map_err(|_| reader_stopped())
    }

    /// Sends `item` if the reader has room for it, without waiting: `item` back if it has none. An error once the
    /// reader is gone, which stops the query.
    pub fn try_send(&self, item: StreamItem) -> Result<Option<StreamItem>> {
        match self.0.try_send(item) {
            Ok(()) => Ok(None),
            Err(mpsc::TrySendError::Full(item)) => Ok(Some(item)),
            Err(mpsc::TrySendError::Disconnected(_)) => Err(reader_stopped()),
        }
    }
}
