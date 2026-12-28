// Ported from cpp-baseline/src/execution/operator/persistent/physical_copy_to_file.cpp and
// physical_batch_copy_to_file.cpp, of what FORMAT CSV, JSON and BLOB take @ rust-port-baseline
//
//! `COPY ... TO` a CSV, JSON or BLOB file, or files. Each thread makes the text of the rows it has, which is most of the
//! work, and the texts go to the files in the order one thread would write them in: one thread at a time writes what is
//! next, while the others go on. So a file comes out the same whatever the number of threads.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use parking_lot::{Condvar, Mutex};
use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::DataChunk;
use pintaildb_common::{Error, ErrorKind, Result};

use super::csv::CsvWriteOptions;
use super::file_system::Compression;
use super::morsel_order::MorselOrder;
use super::parquet::{LAST_DIRECTORIES, OutputFiles, PartitionBuffers};
use super::physical::{LocalSinkState, PhysicalOperator, SourceState};
use super::{interrupt, temporary, workers};

/// The bytes of text from which a thread starts another block, and gives those it has to the file if they are next.
const BLOCK_BYTES: usize = 4 << 20;

/// The bytes of text that may wait for a file: with more, the threads wait for the one that writes.
const QUEUED_BYTES: usize = 128 << 20;

/// The rows per thread that are gathered from a source of one thread before the threads make their text.
const GATHERED_ROWS: usize = 8 * pintaildb_common::STANDARD_VECTOR_SIZE;

/// A file being written that logs its writes, and its closing when it goes away
/// (`PINTAILDB_LOG_FILE_SYSTEM_WRITE` and `_CLOSE` of `LocalFileSystem`).
#[derive(Debug)]
struct LoggedFile {
    file: super::file_system::OutputFile,
    path: String,
    position: u64,
    logger: Option<Arc<crate::logging::LogTarget>>,
}

impl std::io::Write for LoggedFile {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.file.write(bytes)?;
        crate::logging::log_file_system_to(
            self.logger.as_ref(),
            &self.path,
            "WRITE",
            Some((written as i64, self.position)),
        );
        self.position += written as u64;
        Ok(written)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

impl Drop for LoggedFile {
    fn drop(&mut self) {
        crate::logging::log_file_system_to(self.logger.as_ref(), &self.path, "CLOSE", None);
    }
}

/// The file of a COPY TO, compressed or not.
enum CopyWriter {
    Plain(std::io::BufWriter<LoggedFile>),
    Gzip(Box<super::gzip_writer::GzipWriter<std::io::BufWriter<LoggedFile>>>),
    Zstd(Box<zstd::stream::Encoder<'static, std::io::BufWriter<LoggedFile>>>),
}

impl std::fmt::Debug for CopyWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Plain(_) => "Plain",
            Self::Gzip(_) => "Gzip",
            Self::Zstd(_) => "Zstd",
        })
    }
}

impl std::io::Write for CopyWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(writer) => writer.write(bytes),
            Self::Gzip(writer) => writer.write(bytes),
            Self::Zstd(writer) => writer.write(bytes),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(writer) => writer.flush(),
            Self::Gzip(writer) => writer.flush(),
            Self::Zstd(writer) => writer.flush(),
        }
    }
}

/// A file being written: its rows, and its bytes.
#[derive(Debug)]
struct TextOutput {
    writer: CopyWriter,
    bytes: usize,
    rows: usize,
}

/// The text of rows of a file.
#[derive(Debug)]
struct Block {
    /// the directory of the partition, or `""` without partitions
    directory: String,
    text: Vec<u8>,
    /// what is written at a time, a chunk's rows: where its text ends, and how many rows it is of. A file may end between
    /// two of them.
    pieces: Vec<(usize, usize)>,
    /// the file ends with this block: that of a sorted run
    ends_file: bool,
}

impl Block {
    fn new(directory: &str) -> Self {
        Self {
            directory: directory.to_string(),
            text: Vec::new(),
            pieces: Vec::new(),
            ends_file: false,
        }
    }
}

/// The text a thread made of the morsel it is on.
#[derive(Debug, Default)]
struct LocalText {
    /// without partitions in the order of the rows, else those of the partitions in the order they came
    blocks: Vec<Block>,
    by_directory: HashMap<String, usize>,
}

/// What came and is not given to a file yet.
#[derive(Debug, Default)]
struct Incoming {
    morsels: MorselOrder<Vec<Block>>,
    /// chunks of a source of one thread, until there are enough for the threads
    chunks: Vec<DataChunk>,
    chunk_rows: usize,
    /// the text of each partition and its rows, until there are enough to write (`DelayedPartitionBuffers`)
    partitions: HashMap<String, (Vec<Block>, usize)>,
    /// the directories, in the order their first rows came
    order: Vec<String>,
    /// the rows of partitions where the text depends on which are written together
    rows: PartitionBuffers,
    /// with PER_THREAD_OUTPUT, the blocks that came so far: they go to the files in turn
    blocks: usize,
}

/// The texts that are next, in order.
#[derive(Debug, Default)]
struct Queue {
    blocks: VecDeque<Block>,
    bytes: usize,
    /// whether a thread is writing
    writing: bool,
    failed: bool,
}

/// `PhysicalCopyToFile`: writes the rows of its child, and reports how many there were.
#[derive(Debug)]
pub struct PhysicalCopyToFile {
    types: Vec<LogicalType>,
    options: CsvWriteOptions,
    children: Vec<Box<dyn PhysicalOperator>>,
    path: String,
    names: Vec<String>,
    /// the columns that go in a file, by their position in the rows
    columns: Vec<usize>,
    /// opened by the first row or at the end, so that planning alone (EXPLAIN) leaves the file be;
    /// by the directory of a partition, or `""` without partitions
    files: Mutex<OutputFiles<TextOutput>>,
    /// whether the first file is open
    opened: AtomicBool,
    compression: Compression,
    rows: AtomicU64,
    /// the logger of the statement, for the file it writes
    logger: Option<Arc<crate::logging::LogTarget>>,
    incoming: Mutex<Incoming>,
    /// locked after `incoming`, where both are
    queue: Mutex<Queue>,
    /// told when a text left the queue
    room: Condvar,
}

/// A thread that writes what is queued. If it stops before the queue is empty, the copy failed.
struct Writing<'a> {
    copy: &'a PhysicalCopyToFile,
    done: bool,
}

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        if !self.done {
            let mut queue = self.copy.queue.lock();
            queue.writing = false;
            queue.failed = true;
            queue.blocks.clear();
            queue.bytes = 0;
        }
        self.copy.room.notify_all();
    }
}

impl PhysicalCopyToFile {
    pub fn new(
        types: Vec<LogicalType>,
        path: String,
        names: Vec<String>,
        options: CsvWriteOptions,
        children: Vec<Box<dyn PhysicalOperator>>,
        compression: Compression,
    ) -> Self {
        let columns = match &options.partitioning {
            Some(partitioning) => partitioning.written_columns(names.len()),
            None => (0..names.len()).collect(),
        };
        Self {
            types,
            options,
            children,
            path,
            names,
            columns,
            files: Mutex::default(),
            opened: AtomicBool::new(false),
            compression,
            rows: AtomicU64::new(0),
            logger: crate::logging::current_file_logger(),
            incoming: Mutex::default(),
            queue: Mutex::default(),
            room: Condvar::new(),
        }
    }

    /// Whether the rows of partitions are kept as they are until they are written: sorted runs are sorted first, and a
    /// file of a limited size may end after each 2048 rows of its partition.
    fn keeps_rows(&self) -> bool {
        self.options
            .partitioning
            .as_ref()
            .is_some_and(|partitioning| !partitioning.order.is_empty() || self.options.rotation.is_some())
    }

    // Rows into text

    /// Adds the text of `chunk` to what a thread has.
    fn add_text(&self, local: &mut LocalText, chunk: &DataChunk) -> Result<()> {
        let Some(partitioning) = &self.options.partitioning else {
            if local.blocks.last().is_none_or(|block| block.text.len() >= BLOCK_BYTES) {
                local.blocks.push(Block::new(""));
            }
            let block = local.blocks.last_mut().expect("just pushed");
            let rows: Vec<usize> = (0..chunk.len()).collect();
            self.options.write_rows(&mut block.text, chunk, &rows, &self.columns)?;
            block.pieces.push((block.text.len(), rows.len()));
            return Ok(());
        };
        for (directory, rows) in partitioning.group_rows(&self.path, &self.names, chunk)? {
            let at = match local.by_directory.get(&directory) {
                Some(at) => *at,
                None => {
                    local.blocks.push(Block::new(&directory));
                    local.by_directory.insert(directory, local.blocks.len() - 1);
                    local.blocks.len() - 1
                }
            };
            let block = &mut local.blocks[at];
            self.options.write_rows(&mut block.text, chunk, &rows, &self.columns)?;
            append_piece(block, rows.len());
        }
        Ok(())
    }

    /// The text of each of `chunks`, made on as many threads as the query has.
    fn texts(&self, chunks: &[DataChunk]) -> Result<Vec<Vec<Block>>> {
        let text = |chunk: &DataChunk| {
            let mut local = LocalText::default();
            self.add_text(&mut local, chunk)?;
            Ok(local.blocks)
        };
        self.on_threads(chunks, text)
    }

    fn on_threads<T: Send>(
        &self,
        chunks: &[DataChunk],
        make: impl Fn(&DataChunk) -> Result<T> + Sync,
    ) -> Result<Vec<T>> {
        let threads = temporary::current().threads().min(chunks.len());
        if threads < 2 {
            return chunks.iter().map(make).collect();
        }
        let (interrupt, memory) = (interrupt::state(), temporary::current());
        let per_thread = chunks.len().div_ceil(threads);
        let made = workers::scoped(chunks.len().div_ceil(per_thread), |thread| {
            let start = thread * per_thread;
            let chunks = &chunks[start..chunks.len().min(start + per_thread)];
            interrupt::with_state(interrupt.clone(), || {
                temporary::with_memory(Arc::clone(&memory), || {
                    chunks.iter().map(&make).collect::<Result<Vec<T>>>()
                })
            })
        });
        let mut all = Vec::with_capacity(chunks.len());
        for made in made {
            all.extend(made?);
        }
        Ok(all)
    }

    // Text into the queue, in order

    /// Adds texts after those that came before them: to the queue, or to those of their partitions.
    fn add_blocks(&self, incoming: &mut Incoming, blocks: Vec<Block>) {
        let Some(partitioning) = &self.options.partitioning else {
            let mut blocks = blocks;
            // `PER_THREAD_OUTPUT`: a file for each thread, which take the blocks in turn
            if self.options.rotation.as_ref().is_some_and(|r| r.per_thread) {
                let threads = temporary::current().threads().max(1);
                for block in &mut blocks {
                    block.directory = super::parquet_copy::per_thread_key(incoming.blocks % threads);
                    incoming.blocks += 1;
                }
            }
            return self.enqueue(blocks);
        };
        for block in blocks {
            let rows: usize = block.pieces.iter().map(|(_, rows)| rows).sum();
            if !incoming.partitions.contains_key(&block.directory) {
                incoming.order.push(block.directory.clone());
                incoming.partitions.insert(block.directory.clone(), Default::default());
            }
            let (waiting, count) = incoming.partitions.get_mut(&block.directory).expect("just inserted");
            match waiting.last_mut() {
                Some(last) if last.text.len() + block.text.len() <= BLOCK_BYTES => {
                    last.text.extend_from_slice(&block.text);
                    append_piece(last, rows);
                }
                _ => waiting.push(block),
            }
            *count += rows;
            if *count >= partitioning.flush_threshold.max(1) {
                *count = 0;
                let ready = std::mem::take(waiting);
                self.enqueue(ready);
            }
        }
    }

    fn enqueue(&self, blocks: Vec<Block>) {
        let mut queue = self.queue.lock();
        if !queue.failed {
            queue.bytes += blocks.iter().map(|block| block.text.len()).sum::<usize>();
            queue.blocks.extend(blocks);
        }
    }

    /// Makes the text of the chunks of a source of one thread.
    fn take_chunks(&self, incoming: &mut Incoming) -> Result<()> {
        let chunks = std::mem::take(&mut incoming.chunks);
        incoming.chunk_rows = 0;
        for blocks in self.texts(&chunks)? {
            self.add_blocks(incoming, blocks);
        }
        Ok(())
    }

    /// Rows of a partition that are written together; with ORDER_BY, sorted and in a file of their own.
    fn add_pieces(&self, directory: &str, pieces: Vec<DataChunk>) -> Result<()> {
        let ordered = self.options.partitioning.as_ref().filter(|p| !p.order.is_empty());
        let pieces = match ordered {
            Some(partitioning) => partitioning.sorted(pieces)?,
            None => pieces,
        };
        let mut blocks = self.on_threads(&pieces, |piece| {
            let mut block = Block::new(directory);
            let rows: Vec<usize> = (0..piece.len()).collect();
            self.options.write_rows(&mut block.text, piece, &rows, &self.columns)?;
            block.pieces.push((block.text.len(), rows.len()));
            Ok(block)
        })?;
        if let Some(last) = blocks.last_mut() {
            last.ends_file = ordered.is_some();
        }
        self.enqueue(blocks);
        Ok(())
    }

    // The queue into files

    /// Writes what is queued, unless another thread does.
    fn write_queued(&self) -> Result<()> {
        let mut queue = self.queue.lock();
        if queue.writing {
            while queue.writing && queue.bytes > QUEUED_BYTES {
                self.room.wait(&mut queue);
            }
            return Ok(());
        }
        queue.writing = true;
        drop(queue);
        let mut writing = Writing {
            copy: self,
            done: false,
        };
        loop {
            let mut queue = self.queue.lock();
            let Some(block) = queue.blocks.pop_front() else {
                queue.writing = false;
                writing.done = true;
                return Ok(());
            };
            queue.bytes -= block.text.len();
            drop(queue);
            self.room.notify_all();
            self.write_block(&block)?;
        }
    }

    fn write_block(&self, block: &Block) -> Result<()> {
        let rotation = self.options.rotation.as_ref();
        let mut files = self.files.lock();
        let mut start = 0;
        for &(end, rows) in &block.pieces {
            // `PhysicalCopyRotateNow`, before the rows go to a file
            if let Some(rotation) = rotation
                && files
                    .open
                    .get(&block.directory)
                    .is_some_and(|out| rotation.rotate_now(out.bytes, 0, out.rows > 0))
            {
                let out = files.open.remove(&block.directory).expect("open");
                self.close(out)?;
            }
            if !files.open.contains_key(&block.directory) {
                self.open_file(&mut files, &block.directory)?;
            }
            let out = files.open.get_mut(&block.directory).expect("just opened");
            let mut text = &block.text[start..end];
            if out.rows == 0 {
                // what goes between two objects of JSON is in front of each
                text = &text[self.options.separator().len()..];
            }
            write_all(&mut out.writer, text)?;
            out.rows += rows;
            // what the file holds: for gzip, the compressed bytes so far
            out.bytes = match &out.writer {
                CopyWriter::Plain(writer) => writer.get_ref().position as usize + writer.buffer().len(),
                CopyWriter::Gzip(writer) => {
                    writer.get_ref().get_ref().position as usize + writer.get_ref().buffer().len()
                }
                CopyWriter::Zstd(writer) => {
                    writer.get_ref().get_ref().position as usize + writer.get_ref().buffer().len()
                }
            };
            start = end;
        }
        if block.ends_file
            && let Some(out) = files.open.remove(&block.directory)
        {
            self.close(out)?;
        }
        Ok(())
    }

    /// Opens the next file of `directory`.
    fn open_file(&self, files: &mut OutputFiles<TextOutput>, directory: &str) -> Result<()> {
        let partitioning = self.options.partitioning.as_ref();
        let path = files.next_path(&self.path, directory, partitioning, self.options.rotation.as_ref())?;
        let output = TextOutput {
            writer: self.open(&path)?,
            bytes: 0,
            rows: 0,
        };
        let limit = partitioning.map(|p| p.max_open_files);
        for evicted in files.insert_limited(directory.to_string(), output, limit) {
            self.close(evicted)?;
        }
        Ok(())
    }

    /// Opens the file once there are rows for it, so that a path that can't be written fails before they are read.
    fn open_first(&self) -> Result<()> {
        if self.options.partitioning.is_some() || self.opened.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut files = self.files.lock();
        if !self.opened.swap(true, Ordering::AcqRel) {
            self.open_file(&mut files, "")?;
        }
        Ok(())
    }

    fn open(&self, path: &str) -> Result<CopyWriter> {
        let file = super::file_system::OutputFile::create(path)?;
        crate::logging::log_file_system_to(self.logger.as_ref(), path, "OPEN", None);
        let file = std::io::BufWriter::new(LoggedFile {
            file,
            path: path.to_string(),
            position: 0,
            logger: self.logger.clone(),
        });
        let mut opened = match self.compression {
            Compression::Gzip => {
                CopyWriter::Gzip(Box::new(super::gzip_writer::GzipWriter::new(file).map_err(|e| {
                    Error::new(ErrorKind::Io, format!("Cannot open file \"{path}\": {e}"))
                })?))
            }
            Compression::Zstd => {
                CopyWriter::Zstd(Box::new(zstd::stream::Encoder::new(file, 0).map_err(|e| {
                    Error::new(ErrorKind::Io, format!("Cannot open file \"{path}\": {e}"))
                })?))
            }
            _ => CopyWriter::Plain(file),
        };
        let mut header = Vec::new();
        self.options.write_header_of(&mut header, &self.names, &self.columns);
        write_all(&mut opened, &header)?;
        Ok(opened)
    }

    /// Closes the file of a partition that has all its rows.
    fn close_directory(&self, directory: &str) -> Result<()> {
        let output = self.files.lock().open.remove(directory);
        output.map_or(Ok(()), |output| self.close(output))
    }

    /// The suffix of a file, and its end.
    fn close(&self, out: TextOutput) -> Result<()> {
        let mut writer = out.writer;
        write_all(&mut writer, self.options.suffix.as_bytes())?;
        let finished = match writer {
            CopyWriter::Plain(writer) => writer.into_inner().map_err(|e| e.into_error()),
            CopyWriter::Gzip(writer) => writer
                .finish()
                .and_then(|file| file.into_inner().map_err(|e| e.into_error())),
            CopyWriter::Zstd(writer) => writer
                .finish()
                .and_then(|file| file.into_inner().map_err(|e| e.into_error())),
        };
        let mut file = finished.map_err(|e| {
            super::file_system::write_error(e, |e| Error::new(ErrorKind::Io, format!("Could not write file: {e}")))
        })?;
        // `FileSync`: a remote file's upload completes
        file.file.finish()
    }
}

/// Adds `rows` whose text is at the end of `block` to its only piece: where a file may not end within the block.
fn append_piece(block: &mut Block, rows: usize) {
    let end = block.text.len();
    match block.pieces.last_mut() {
        Some(piece) => *piece = (end, piece.1 + rows),
        None => block.pieces.push((end, rows)),
    }
}

fn write_all(writer: &mut impl std::io::Write, bytes: &[u8]) -> Result<()> {
    writer.write_all(bytes).map_err(|e| {
        super::file_system::write_error(e, |e| Error::new(ErrorKind::Io, format!("Could not write file: {e}")))
    })
}

impl PhysicalOperator for PhysicalCopyToFile {
    fn name(&self) -> &'static str {
        "COPY_TO_FILE"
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
    fn sink(&self, chunk: &DataChunk) -> Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        self.open_first()?;
        self.rows.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        {
            let mut incoming = self.incoming.lock();
            if self.keeps_rows()
                && let Some(partitioning) = &self.options.partitioning
            {
                for (directory, rows) in partitioning.group_rows(&self.path, &self.names, chunk)? {
                    let ready = incoming
                        .rows
                        .add(&directory, chunk, &rows, partitioning.flush_threshold)?;
                    if let Some(pieces) = ready {
                        self.add_pieces(&directory, pieces)?;
                    }
                }
            } else {
                incoming.chunks.push(chunk.clone());
                incoming.chunk_rows += chunk.len();
                let threads = temporary::current().threads();
                if threads < 2 || incoming.chunk_rows >= threads * GATHERED_ROWS {
                    self.take_chunks(&mut incoming)?;
                }
            }
        }
        self.write_queued()
    }
    fn parallel_sink(&self) -> bool {
        !self.keeps_rows()
    }
    fn local_sink_state(&self) -> LocalSinkState {
        self.incoming.lock().morsels.start_thread();
        Box::new(LocalText::default())
    }
    fn sink_local(&self, local: &mut LocalSinkState, batch: usize, chunk: &DataChunk) -> Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        self.open_first()?;
        self.rows.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        let local: &mut LocalText = local.downcast_mut().expect("COPY local state");
        let blocks = local.blocks.len();
        self.add_text(local, chunk)?;
        if self.options.partitioning.is_none() && local.blocks.len() > blocks && blocks > 0 {
            // the texts of the morsel that is next don't have to wait for the rest of it
            let incoming = self.incoming.lock();
            if incoming.morsels.is_next(batch) {
                self.enqueue(std::mem::take(&mut local.blocks));
                drop(incoming);
                return self.write_queued();
            }
        }
        Ok(())
    }
    fn batch_done_local(&self, local: &mut LocalSinkState, batch: usize) -> Result<()> {
        let local: &mut LocalText = local.downcast_mut().expect("COPY local state");
        local.by_directory.clear();
        let blocks = std::mem::take(&mut local.blocks);
        {
            let mut incoming = self.incoming.lock();
            for blocks in incoming.morsels.done(batch, blocks) {
                self.add_blocks(&mut incoming, blocks);
            }
        }
        self.write_queued()
    }
    fn combine_local(&self, _local: LocalSinkState) -> Result<()> {
        // `batch_done_local` took the texts of every morsel
        self.incoming.lock().morsels.end_thread();
        Ok(())
    }
    fn finalize(&self) -> Result<()> {
        let kept = {
            let mut incoming = self.incoming.lock();
            for blocks in incoming.morsels.rest() {
                self.add_blocks(&mut incoming, blocks);
            }
            self.take_chunks(&mut incoming)?;
            let kept: Vec<_> = incoming.rows.drain().into_iter().collect();
            let more: HashSet<&String> = kept.iter().map(|(directory, _)| directory).collect();
            // a few at a time, whose files are closed before the next ones are opened
            for directories in std::mem::take(&mut incoming.order).chunks(LAST_DIRECTORIES) {
                for directory in directories {
                    let (blocks, _) = incoming.partitions.remove(directory).expect("in the order");
                    self.enqueue(blocks);
                }
                self.write_queued()?;
                for directory in directories {
                    if !more.contains(directory) {
                        self.close_directory(directory)?;
                    }
                }
            }
            kept
        };
        self.write_queued()?;
        for (directory, pieces) in kept {
            self.add_pieces(&directory, pieces)?;
            self.write_queued()?;
            self.close_directory(&directory)?;
        }
        let mut files = self.files.lock();
        if files.created == 0 && !self.options.output.write_empty_file {
            return Ok(());
        }
        if files.created == 0 {
            if self.options.partitioning.is_some() {
                return super::file_system::create_directory_all(&self.path);
            }
            self.open_file(&mut files, "")?;
        }
        let mut keys: Vec<String> = files.open.keys().cloned().collect();
        keys.sort();
        for key in keys {
            let out = files.open.remove(&key).expect("listed");
            self.close(out)?;
        }
        Ok(())
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(false)
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let done = state.downcast_mut::<bool>().expect("copy state");
        if *done {
            return Ok(None);
        }
        *done = true;
        let files = self.files.lock();
        self.options
            .output
            .result(self.rows.load(Ordering::Relaxed), &files.paths)
            .map(Some)
    }
}
