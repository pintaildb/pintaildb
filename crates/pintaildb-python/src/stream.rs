//! Results streamed while their query runs (`StreamQueryResult` of the C++ package): `execute` returns once the
//! columns are known, and the rows come a chunk at a time as `fetchmany`, iteration or a record batch reader ask
//! for them, so a result larger than memory can be read through.
//!
//! The query runs on a thread of its own ([`start`]), which holds the connection while the result is open and sends
//! the chunks of [`pintaildb::Connection::query_stream`], as record batches, through a [`Channel`] of a few batches: a
//! reader that falls behind holds the query back. Either side can close the channel. The connection closes it before
//! it runs anything else, as C++ closes a pending result; a reader closes it when it is dropped. The query's next
//! send then fails with [`pintaildb::reader_stopped`], which ends it without failing its transaction.

use crate::lock;
use pintaildb::arrow::compute::concat_batches;
use pintaildb::arrow::datatypes::SchemaRef;
use pintaildb::arrow::error::ArrowError;
use pintaildb::arrow::record_batch::{RecordBatch, RecordBatchReader};
use pintaildb::{DataChunk, Error, ErrorKind, LogicalType, StreamItem, Value};
use pyo3::prelude::*;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// Batches (of a chunk each) the channel holds before the query waits for its reader.
const BUFFER_BATCHES: usize = 4;

/// What the query thread sends.
pub enum Message {
    /// the names and types of the result's columns, and its Arrow schema; first
    Columns(Vec<String>, Vec<LogicalType>, SchemaRef),
    Batch(RecordBatch),
    /// the query failed; nothing follows
    Error(Error),
}

/// What a receive gives.
pub enum Received {
    Message(Message),
    /// nothing came in the time given
    Waiting,
    /// the query is done and everything it sent has been received
    Done,
    /// the connection stopped the query before it was done (it ran another statement)
    Closed,
}

#[derive(Default)]
struct Queue {
    messages: VecDeque<Message>,
    /// the reader is gone: sends fail
    closed: bool,
    /// the query is done: nothing more comes
    finished: bool,
}

/// A bounded queue of messages from the query thread to the reader, which either side can close.
#[derive(Default)]
pub struct Channel {
    queue: Mutex<Queue>,
    changed: Condvar,
}

impl Channel {
    /// Sends `message`, waiting while [`BUFFER_BATCHES`] are unread; an error once the reader has closed the
    /// channel, which stops the query.
    pub fn send(&self, message: Message) -> pintaildb::Result<()> {
        let mut queue = lock(&self.queue);
        while queue.messages.len() >= BUFFER_BATCHES && !queue.closed {
            queue = self.changed.wait(queue).unwrap_or_else(|p| p.into_inner());
        }
        if queue.closed {
            // the engine's own, which stops the query without failing its transaction
            return Err(pintaildb::reader_stopped());
        }
        queue.messages.push_back(message);
        self.changed.notify_all();
        Ok(())
    }

    /// The next message, waiting up to `wait` for one.
    pub fn receive(&self, wait: Duration) -> Received {
        let mut queue = lock(&self.queue);
        if queue.messages.is_empty() && !queue.finished {
            queue = self
                .changed
                .wait_timeout(queue, wait)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        if queue.closed {
            return Received::Closed;
        }
        match queue.messages.pop_front() {
            Some(message) => {
                self.changed.notify_all();
                Received::Message(message)
            }
            None if queue.finished => Received::Done,
            None => Received::Waiting,
        }
    }

    /// The reader is gone: the query's next send fails, and what was sent is dropped.
    pub fn close(&self) {
        let mut queue = lock(&self.queue);
        queue.closed = true;
        queue.messages.clear();
        self.changed.notify_all();
    }

    /// The query is done.
    fn finish(&self) {
        lock(&self.queue).finished = true;
        self.changed.notify_all();
    }
}

/// How the streamed statement runs.
pub enum Run {
    Sql(String),
    /// prepared, with values for its parameters `1`, `2`, ...
    Prepared(String, Vec<Value>),
}

/// A query running on its own thread: the channel it sends to, and the thread.
pub struct ActiveStream {
    pub channel: Arc<Channel>,
    thread: Option<JoinHandle<()>>,
}

impl ActiveStream {
    /// Stops the query if it still runs, and waits for its thread, without the GIL: the query may need it to finish
    /// (a Python function or scan). The query's next send fails with the error that closes a result without
    /// failing its transaction (C++'s `invalidate_transaction = false`); it isn't interrupted, which would fail it.
    /// It has sent rows already ([`crate::PyConnection`] waits for them), so it is sending, not computing.
    pub fn stop(mut self, py: Python<'_>) {
        let Some(thread) = self.thread.take() else { return };
        // a query that is done keeps what it sent, for its result to read to the end
        if !thread.is_finished() {
            self.channel.close();
        }
        let joined = py.detach(|| thread.join());
        if let Err(panic) = joined {
            std::panic::resume_unwind(panic);
        }
    }
}

impl Drop for ActiveStream {
    /// A stream dropped without [`Self::stop`] (its connection was): the query's next send fails, and its thread
    /// ends on its own, letting go of the connection.
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.channel.close();
        }
    }
}

/// Chunks a stream turns into record batches on its own thread before it starts others to share the work: a small
/// result doesn't pay for threads.
const CONVERT_ALONE: usize = 4;

/// Where the record batch of a chunk that a converting thread works on goes, once it is made.
type Slot = Arc<(Mutex<Option<pintaildb::Result<RecordBatch>>>, Condvar)>;

/// The chunks waiting for a converting thread, and whether the stream is done with them.
#[derive(Default)]
struct Work {
    jobs: VecDeque<(DataChunk, SchemaRef, Arc<Vec<LogicalType>>, Slot)>,
    stopped: bool,
}

/// The chunks of a streamed result as record batches, in their order. The first few are made on the stream's own
/// thread; after them, threads of its own make them (copying a large result into Arrow on one thread took longer
/// than the query), at most a few chunks ahead of the reader, so that one that falls behind still holds the query
/// back.
struct Converter<'scope, 'env> {
    scope: &'scope std::thread::Scope<'scope, 'env>,
    work: &'env (Mutex<Work>, Condvar),
    threads: usize,
    /// the batches of the chunks handed out, in order
    pending: VecDeque<Slot>,
    alone: usize,
}

impl<'scope, 'env> Converter<'scope, 'env> {
    fn new(scope: &'scope std::thread::Scope<'scope, 'env>, work: &'env (Mutex<Work>, Condvar)) -> Self {
        Self {
            scope,
            work,
            threads: 0,
            pending: VecDeque::new(),
            alone: 0,
        }
    }

    /// Turns `chunk` into a record batch and sends it, or those before it that are made by now, to `sender`.
    fn add(
        &mut self,
        mut chunk: DataChunk,
        schema: &SchemaRef,
        types: &Arc<Vec<LogicalType>>,
        sender: &Channel,
    ) -> pintaildb::Result<()> {
        if self.threads == 0 && self.alone < CONVERT_ALONE {
            self.alone += 1;
            return sender.send(Message::Batch(pintaildb::chunk_batch(&mut chunk, schema, types)?));
        }
        if self.threads == 0 {
            self.threads = std::thread::available_parallelism().map_or(1, usize::from).clamp(2, 8);
            for _ in 0..self.threads {
                let work = self.work;
                self.scope.spawn(move || convert_jobs(work));
            }
        }
        let slot: Slot = Arc::default();
        lock(&self.work.0)
            .jobs
            .push_back((chunk, schema.clone(), types.clone(), slot.clone()));
        self.work.1.notify_one();
        self.pending.push_back(slot);
        // the reader takes what is made, waiting only for the oldest once enough are on their way
        while let Some(front) = self.pending.front() {
            let ready = lock(&front.0).is_some();
            if !ready && self.pending.len() <= 2 * self.threads {
                break;
            }
            self.send_front(sender)?;
        }
        Ok(())
    }

    /// Sends the batch of the oldest chunk handed out, once it is made.
    fn send_front(&mut self, sender: &Channel) -> pintaildb::Result<()> {
        let Some(slot) = self.pending.pop_front() else {
            return Ok(());
        };
        let (made, done) = &*slot;
        let mut made = lock(made);
        while made.is_none() {
            made = done.wait(made).unwrap_or_else(|p| p.into_inner());
        }
        let batch = made.take().expect("waited for it");
        drop(made);
        sender.send(Message::Batch(batch?))
    }

    /// Sends the batches of all the chunks handed out, in order.
    fn finish(&mut self, sender: &Channel) -> pintaildb::Result<()> {
        while !self.pending.is_empty() {
            self.send_front(sender)?;
        }
        Ok(())
    }
}

/// A converting thread of a [`Converter`]: makes the batches of the chunks it takes until the stream is done.
fn convert_jobs(work: &(Mutex<Work>, Condvar)) {
    loop {
        let mut queue = lock(&work.0);
        let job = loop {
            if let Some(job) = queue.jobs.pop_front() {
                break job;
            }
            if queue.stopped {
                return;
            }
            queue = work.1.wait(queue).unwrap_or_else(|p| p.into_inner());
        };
        drop(queue);
        let (mut chunk, schema, types, slot) = job;
        let batch = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pintaildb::chunk_batch(&mut chunk, &schema, &types)
        }))
        .unwrap_or_else(|panic| Err(pintaildb::panic_error(&*panic)));
        *lock(&slot.0) = Some(batch);
        slot.1.notify_all();
    }
}

/// Starts `run` on a thread of its own that holds `connection` while it runs, sending its result to the channel of
/// the stream it gives.
pub fn start(connection: Arc<Mutex<Option<pintaildb::Connection>>>, run: Run) -> ActiveStream {
    let channel = Arc::new(Channel::default());
    let sender = channel.clone();
    let thread = std::thread::spawn(move || {
        let work = (Mutex::new(Work::default()), Condvar::new());
        // a panic here, outside of the engine's statements, still ends the stream, or its reader would wait forever
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            std::thread::scope(|scope| {
                let mut converter = Converter::new(scope, &work);
                let mut columns: Option<(SchemaRef, Arc<Vec<LogicalType>>)> = None;
                let on_item = |item: StreamItem| match item {
                    StreamItem::Columns { names, types } => {
                        let schema: SchemaRef = Arc::new(pintaildb::arrow_schema_of(&names, &types));
                        columns = Some((schema.clone(), Arc::new(types.clone())));
                        sender.send(Message::Columns(names, types, schema))
                    }
                    StreamItem::Chunk(chunk) => {
                        let Some((schema, types)) = &columns else {
                            return Err(Error::new(
                                ErrorKind::Internal,
                                "a result chunk came before its columns",
                            ));
                        };
                        converter.add(chunk, schema, types, &sender)
                    }
                };
                let outcome = {
                    let mut guard = lock(&connection);
                    match guard.as_mut() {
                        None => Err(Error::new(ErrorKind::Connection, "Connection already closed")),
                        Some(connection) => match &run {
                            Run::Sql(sql) => connection.query_stream(sql, on_item),
                            Run::Prepared(sql, values) => connection
                                .prepare(sql)
                                .and_then(|statement| connection.execute_stream(&statement, values, on_item)),
                        },
                    }
                };
                // the batches still being made follow those sent, unless the query failed or the reader is gone
                let outcome = outcome.and_then(|()| converter.finish(&sender));
                let mut queue = lock(&work.0);
                queue.stopped = true;
                queue.jobs.clear();
                drop(queue);
                work.1.notify_all();
                outcome
            })
        }))
        .unwrap_or_else(|panic| Err(pintaildb::panic_error(&*panic)));
        // a closed channel's error is the reader's doing, not the query's
        if let Err(error) = outcome {
            let _ = sender.send(Message::Error(error));
        }
        sender.finish();
    });
    ActiveStream {
        channel,
        thread: Some(thread),
    }
}

/// A record batch reader of what a streamed result has left: the batches already received, then those still to
/// come, joined into batches of `rows` rows. Dropping it closes the stream.
pub struct StreamReader {
    pub schema: SchemaRef,
    pub pending: VecDeque<RecordBatch>,
    pub channel: Option<Arc<Channel>>,
    pub rows: usize,
}

impl StreamReader {
    /// The next batch of the result, waiting for the query. It doesn't touch Python: the reader is pyarrow's
    /// (`fetch_record_batch`), which lets go of the GIL while it reads, so a query that needs the GIL (a Python
    /// function) can go on meanwhile.
    fn next_batch(&mut self) -> Option<Result<RecordBatch, Error>> {
        if let Some(batch) = self.pending.pop_front() {
            return Some(Ok(batch));
        }
        let channel = self.channel.clone()?;
        let received = loop {
            match channel.receive(Duration::from_millis(50)) {
                Received::Waiting => continue,
                other => break other,
            }
        };
        match received {
            Received::Message(Message::Batch(batch)) => Some(Ok(batch)),
            Received::Message(Message::Columns(..)) => self.next_batch(),
            Received::Message(Message::Error(error)) => {
                self.channel = None;
                Some(Err(error))
            }
            Received::Closed => {
                self.channel = None;
                Some(Err(closed_error()))
            }
            Received::Done | Received::Waiting => {
                self.channel = None;
                None
            }
        }
    }
}

impl Iterator for StreamReader {
    type Item = Result<RecordBatch, ArrowError>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut parts = Vec::new();
        let mut count = 0;
        while count < self.rows {
            match self.next_batch() {
                None => break,
                Some(Err(error)) => return Some(Err(ArrowError::ExternalError(Box::new(error)))),
                Some(Ok(batch)) => {
                    let take = (self.rows - count).min(batch.num_rows());
                    if take < batch.num_rows() {
                        self.pending.push_front(batch.slice(take, batch.num_rows() - take));
                    }
                    count += take;
                    parts.push(batch.slice(0, take));
                }
            }
        }
        if parts.is_empty() {
            return None;
        }
        Some(concat_batches(&self.schema, &parts))
    }
}

impl RecordBatchReader for StreamReader {
    fn schema(&self) -> SchemaRef {
        self.schema.clone()
    }
}

impl Drop for StreamReader {
    fn drop(&mut self) {
        if let Some(channel) = &self.channel {
            channel.close();
        }
    }
}

/// The error of reading a result whose query the connection stopped.
pub fn closed_error() -> Error {
    Error::new(
        ErrorKind::InvalidInput,
        "Attempting to fetch from a closed streaming query result: the connection ran another statement",
    )
}
