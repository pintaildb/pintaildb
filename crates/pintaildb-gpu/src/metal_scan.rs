//! Running the generated kernels of [`crate::scan`] on Metal over storage blocks, several batches at once.
//!
//! [`Scanner`] is the process's: the queue, the kernels it compiled (by their source) and the storage blocks it has
//! wrapped as GPU buffers. A block is wrapped once for as long as its memory lives (a new wrap costs the GPU's first
//! read again, `docs/GPU_DESIGN.md` §12.2): the scanner keeps the buffer with a weak reference to the block, so that it
//! keeps no block in memory, and lets it go once the block is gone.
//!
//! A [`Batch`] holds the blocks its tiles point into. [`Scanner::submit`] hands it to the GPU and returns at once with
//! a [`Pending`], which keeps the batch until the GPU is done: so the next batch is filled while this one runs.

use std::collections::HashMap;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBuffer, MTLCommandBuffer, MTLCommandBufferStatus, MTLCommandEncoder, MTLCommandQueue, MTLComputeCommandEncoder,
    MTLComputePipelineState, MTLDevice, MTLLibrary, MTLResource, MTLResourceOptions, MTLResourceUsage, MTLSize,
};

use crate::PAGE;
use crate::batch::keep_free;
pub use crate::batch::{Batch, FilledTable, FilledView, GroupTable, Place};
use crate::metal::{GpuBuffer, Result, Shared};
use crate::query::Op;
use crate::scan::{self, COUNTS, LANES, ScanQuery, Shape, THREADS, Tile};

const MAX_THREADGROUPS: usize = 1024;
/// How much of a [`GroupTable`] rows may go to at random in one pass. On an M1 Pro, adding 60 million rows into 2 million groups
/// took 46 ms for a table of 24 MB, 97 for 40 MB, and 478 for 72 MB; the last 120 in passes of 12 to 32 MB (§12.12).
const PASS_BYTES: usize = 16 << 20;

/// How many blocks are wrapped at least before a scan looks for those that are gone.
const MIN_LOOK_AT: usize = 256;

type Pipeline = Retained<ProtocolObject<dyn MTLComputePipelineState>>;

/// A storage block as a GPU buffer, for as long as the block lives.
struct WrappedBlock {
    buffer: Retained<ProtocolObject<dyn MTLBuffer>>,
    /// the GPU address of the block's first byte
    address: u64,
    block: Weak<Vec<u8>>,
}

// SAFETY: a Metal buffer may be used from any thread, as for `metal::Shared`.
unsafe impl Send for WrappedBlock {}

#[derive(Default)]
struct Cache {
    /// by the address of the block's bytes
    blocks: HashMap<usize, WrappedBlock>,
    /// by the kernel's source
    pipelines: HashMap<String, Pipeline>,
    /// buffers of batches that are done, to fill again
    free: Vec<Shared>,
    /// with so many blocks wrapped, those that are gone are looked for
    look_at: usize,
}

impl Cache {
    fn forget_dead_blocks(&mut self) {
        self.blocks.retain(|_, w| w.block.strong_count() > 0);
        self.look_at = (2 * self.blocks.len()).max(MIN_LOOK_AT);
    }
}

pub struct Scanner {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    cache: Mutex<Cache>,
}

/// The blocks' buffers and the buffers of decoded values a batch's tiles point into.
#[derive(Default)]
pub(crate) struct Held {
    buffers: Vec<Retained<ProtocolObject<dyn MTLBuffer>>>,
    values: Vec<Shared>,
}

impl Held {
    pub(crate) fn copied_bytes(&self) -> usize {
        self.values.iter().map(Shared::len).sum()
    }
}

/// A batch the GPU has. Dropping it waits for the GPU.
pub struct Pending<'a> {
    scanner: &'a Scanner,
    commands: Retained<ProtocolObject<dyn MTLCommandBuffer>>,
    batch: Batch,
    /// what the kernel reads, and last the partial sums it writes
    buffers: Vec<Shared>,
    /// 0 where the sums are in a table all batches share
    slots: usize,
    /// whether that is a hash table, so that the kernel writes [`COUNTS`] instead
    hashed: bool,
    /// that table, which the GPU writes until then
    _table: Option<Arc<Shared>>,
    /// the query, for how its slots are put together
    query: ScanQuery,
    threadgroups: usize,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        // the GPU reads the batch's blocks and buffers until then
        self.commands.waitUntilCompleted();
        let mut cache = self.scanner.cache();
        cache.free.append(&mut self.buffers);
        cache.free.append(&mut self.batch.held.values);
    }
}

impl Pending<'_> {
    /// Waits for the GPU and gives the sums: per group its rows, sums and largest values, as 128-bit integers, then the rows that
    /// passed the filter; and the seconds the GPU took. Of a batch that adds into a [`GroupTable`], no sums; if it is a
    /// hash table, its [`COUNTS`].
    pub fn wait(self) -> Result<(Vec<i128>, f64)> {
        self.commands.waitUntilCompleted();
        if self.commands.status() != MTLCommandBufferStatus::Completed {
            let error = self.commands.error().map(|e| e.localizedDescription().to_string());
            return Err(format!("the scan kernel failed: {}", error.unwrap_or_default()));
        }
        let out = self.buffers.last().ok_or("no results")?.as_slice::<u32>();
        if self.hashed {
            return Ok((
                out[..COUNTS].iter().map(|&count| count.into()).collect(),
                self.commands.GPUEndTime() - self.commands.GPUStartTime(),
            ));
        }
        let mut sums = vec![0i128; self.slots];
        for partial in out[..2 * self.slots * self.threadgroups].chunks_exact((2 * self.slots).max(1)) {
            for (at, (sum, words)) in sums.iter_mut().zip(partial.chunks_exact(2)).enumerate() {
                // the last slot is of the rows that passed, and is added up as the first of a group is
                let slot = at % self.query.per_group();
                let value = u64::from(words[0]) | u64::from(words[1]) << 32;
                *sum = self.query.combine(slot, *sum, self.query.value_of(slot, value));
            }
        }
        Ok((sums, self.commands.GPUEndTime() - self.commands.GPUStartTime()))
    }
}

impl Scanner {
    pub(crate) fn new(
        device: Retained<ProtocolObject<dyn MTLDevice>>,
        queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    ) -> Self {
        Self {
            device,
            queue,
            cache: Mutex::default(),
        }
    }

    fn cache(&self) -> MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a kernel can have the sums of `query` for `batch`, of which `shape` has the groups.
    pub fn takes(&self, query: &ScanQuery, shape: &Shape, _batch: &Batch) -> bool {
        shape.shared || query.slots(shape.groups()) <= scan::MAX_SLOTS
    }

    /// The most bytes a [`GroupTable`] can have.
    pub fn max_table_bytes(&self) -> usize {
        self.device.maxBufferLength()
    }

    /// A table for batches of `shape`, which is [`Shape::shared`]; with [`Shape::hashed`], of `1 << places` places.
    pub fn table(&self, query: &ScanQuery, shape: &Shape, places: u32) -> Result<GroupTable> {
        let bytes = GroupTable::bytes(query, shape, places).ok_or("a table of no such size")?;
        // a new buffer is all 0
        let buffer = self
            .device
            .newBufferWithLength_options(bytes, MTLResourceOptions::StorageModeShared)
            .ok_or_else(|| format!("Metal did not allocate {bytes} bytes"))?;
        GroupTable::new(Shared::of(buffer, bytes), query, shape, places)
    }

    /// Lets go of the buffers of blocks that are gone.
    pub fn forget_dead_blocks(&self) {
        self.cache().forget_dead_blocks();
    }

    /// After a scan: lets go of the buffers of blocks that are gone, and of free buffers but for
    /// [`KEPT_FREE_BYTES`](crate::batch::KEPT_FREE_BYTES).
    pub fn let_go(&self) {
        let mut cache = self.cache();
        cache.forget_dead_blocks();
        keep_free(&mut cache.free);
    }

    /// How many blocks are wrapped.
    pub fn wrapped_blocks(&self) -> usize {
        self.cache().blocks.len()
    }

    /// Makes `batch` hold `block`, for its tiles to point into.
    pub fn block(&self, batch: &mut Batch, block: &Arc<Vec<u8>>) -> Result<Place> {
        let start = block.as_ptr().addr();
        let mut cache = self.cache();
        let known = cache
            .blocks
            .get(&start)
            .filter(|w| std::ptr::eq(w.block.as_ptr(), Arc::as_ptr(block)));
        let (buffer, address) = match known {
            Some(wrapped) => (wrapped.buffer.clone(), wrapped.address),
            None => {
                if cache.blocks.len() >= cache.look_at {
                    // a scan of more than fits in memory: blocks it read before may be gone
                    cache.forget_dead_blocks();
                }
                let wrapped = self.wrap(block)?;
                let found = (wrapped.buffer.clone(), wrapped.address);
                cache.blocks.insert(start, wrapped);
                found
            }
        };
        batch.blocks.push(block.clone());
        batch.held.buffers.push(buffer);
        Ok(Place {
            address,
            bytes: block.len(),
        })
    }

    fn wrap(&self, block: &Arc<Vec<u8>>) -> Result<WrappedBlock> {
        if block.is_empty() {
            return Err("an empty block".into());
        }
        // the pages the block's bytes are in, whole
        let before = block.as_ptr().addr() % PAGE;
        let bytes = (before + block.len()).next_multiple_of(PAGE);
        let start = block.as_ptr().wrapping_sub(before).cast_mut();
        let start = NonNull::new(start).ok_or("a block at address 0")?;
        // SAFETY: `start` and `bytes` are whole pages, each with a byte of the block in it, so they are mapped for as
        // long as the block lives. Nothing reads what else they hold: `Batch::tile` checks that its values are within
        // the block, and the kernel reads no further than the 4-byte words those are in. The GPU uses the buffer only
        // in a submitted batch, which holds an `Arc` of the block until the GPU is done (`Pending`), so the block
        // stays allocated and, being shared, unwritten. A buffer that outlives its block is never used again: it is
        // found only by an `Arc` that is the one it was made of. No deallocator: the memory is the block's.
        let buffer = unsafe {
            self.device.newBufferWithBytesNoCopy_length_options_deallocator(
                start.cast(),
                bytes,
                MTLResourceOptions::StorageModeShared,
                None,
            )
        }
        .ok_or_else(|| format!("Metal did not wrap a block of {bytes} bytes"))?;
        Ok(WrappedBlock {
            address: buffer.gpuAddress() + before as u64,
            buffer,
            block: Arc::downgrade(block),
        })
    }

    /// A shared buffer of at least `bytes` bytes: one that is free, or a new one.
    fn buffer(&self, bytes: usize) -> Result<Shared> {
        let bytes = bytes.max(1).next_power_of_two().max(PAGE);
        let mut cache = self.cache();
        if let Some(at) = cache.free.iter().position(|b| b.len() == bytes) {
            return Ok(cache.free.swap_remove(at));
        }
        drop(cache);
        let buffer = self
            .device
            .newBufferWithLength_options(bytes, MTLResourceOptions::StorageModeShared)
            .ok_or_else(|| format!("Metal did not allocate {bytes} bytes"))?;
        Ok(Shared::of(buffer, bytes))
    }

    /// Makes `batch` hold a copy of `values`, for its tiles to point into: what the CPU had to decode.
    pub fn values(&self, batch: &mut Batch, values: &[i64]) -> Result<Place> {
        let mut buffer = self.buffer(values.len() * 8)?;
        buffer.as_mut_slice::<i64>()[..values.len()].copy_from_slice(values);
        let place = Place {
            address: buffer.gpu_address(),
            bytes: values.len() * 8,
        };
        batch.held.values.push(buffer);
        Ok(place)
    }

    /// The kernel of `query` for batches of `shape`, compiled the first time it is asked for.
    fn pipeline(&self, query: &ScanQuery, shape: &Shape) -> Result<Pipeline> {
        let source = scan::source(query, shape)?;
        if let Some(pipeline) = self.cache().pipelines.get(&source) {
            return Ok(pipeline.clone());
        }
        let library = self
            .device
            .newLibraryWithSource_options_error(&NSString::from_str(&source), None)
            .map_err(|e| {
                format!(
                    "a generated kernel did not compile: {}\n{source}",
                    e.localizedDescription()
                )
            })?;
        let function = library
            .newFunctionWithName(&NSString::from_str(scan::KERNEL))
            .ok_or("no generated kernel")?;
        let pipeline = self
            .device
            .newComputePipelineStateWithFunction_error(&function)
            .map_err(|e| format!("a generated kernel: {}", e.localizedDescription()))?;
        if pipeline.maxTotalThreadsPerThreadgroup() < THREADS || pipeline.threadExecutionWidth() != LANES {
            return Err(format!(
                "a generated kernel runs {} threads in SIMD groups of {}",
                pipeline.maxTotalThreadsPerThreadgroup(),
                pipeline.threadExecutionWidth()
            ));
        }
        self.cache().pipelines.insert(source, pipeline.clone());
        Ok(pipeline)
    }

    /// Whether the kernel of `query` for batches of `shape` is compiled: if not, the first batch waits for it.
    pub fn is_compiled(&self, query: &ScanQuery, shape: &Shape) -> Result<bool> {
        let source = scan::source(query, shape)?;
        Ok(self.cache().pipelines.contains_key(&source))
    }

    /// Compiles the kernel of `query` for batches of `shape`, if it is not yet.
    pub fn compile(&self, query: &ScanQuery, shape: &Shape) -> Result<()> {
        self.pipeline(query, shape).map(|_| ())
    }

    /// Hands `batch` to the GPU, and returns while it runs. `shape` has the number of values of each key, and is made
    /// one for this batch too: batches that share it share a kernel once it has all they need.
    pub fn submit(&self, query: &ScanQuery, shape: &mut Shape, batch: Batch) -> Result<Pending<'_>> {
        self.submit_into(query, shape, batch, None)
    }

    /// [`Self::submit`], adding into `table` where `shape` is [`Shape::shared`].
    pub fn submit_into(
        &self,
        query: &ScanQuery,
        shape: &mut Shape,
        batch: Batch,
        table: Option<&GroupTable>,
    ) -> Result<Pending<'_>> {
        if table.is_some() != shape.shared || table.is_some_and(|t| !t.is_of(query, shape)) {
            return Err("a table of other groups".into());
        }
        let vectors = batch.rows.len();
        if vectors == 0 || !batch.is_of(query) {
            return Err(format!("{vectors} vectors with {} tiles", batch.tiles.len()));
        }
        shape.add(&batch.shape);
        let pipeline = self.pipeline(query, shape)?;
        let slots = if shape.shared { 0 } else { query.slots(shape.groups()) };
        let threadgroups = (vectors / shape.vectors_per_threadgroup()).clamp(1, MAX_THREADGROUPS);

        let constants = query.constants();
        let mut tiles = self.buffer(batch.tiles.len() * size_of::<Tile>())?;
        let nowhere = tiles.gpu_address();
        for (to, tile) in tiles.as_mut_slice::<Tile>().iter_mut().zip(&batch.tiles) {
            *to = *tile;
            if tile.bits == 0 {
                // the kernel reads a word whatever the bits, and masks it out
                to.address = nowhere;
            }
        }
        let mut rows = self.buffer(vectors * 4)?;
        rows.as_mut_slice::<u32>()[..vectors].copy_from_slice(&batch.rows);
        let mut k = self.buffer(constants.len() * 8)?;
        k.as_mut_slice::<i64>()[..constants.len()].copy_from_slice(&constants);
        let mut tables = self.buffer(batch.tables.len() * 4)?;
        tables.as_mut_slice::<u32>()[..batch.tables.len()].copy_from_slice(&batch.tables);
        let mut out = self.buffer(threadgroups * slots * 8)?;
        if shape.hashed.is_some() {
            out.as_mut_slice::<u32>()[..COUNTS].fill(0);
        }
        let buffers = vec![tiles, rows, k, tables, out];

        let commands = self.queue.commandBuffer().ok_or("no command buffer")?;
        let encoder = commands.computeCommandEncoder().ok_or("no compute encoder")?;
        encoder.setComputePipelineState(&pipeline);
        for buffer in &batch.held.buffers {
            let resource: &ProtocolObject<dyn MTLResource> = ProtocolObject::from_ref(&**buffer);
            encoder.useResource_usage(resource, MTLResourceUsage::Read);
        }
        for buffer in &batch.held.values {
            let resource: &ProtocolObject<dyn MTLResource> = ProtocolObject::from_ref(buffer.buffer());
            encoder.useResource_usage(resource, MTLResourceUsage::Read);
        }
        let mut arguments: Vec<&Shared> = buffers.iter().collect();
        if let (Some(table), Some(out)) = (table, arguments.last_mut()) {
            *out = &table.buffer;
        }
        for (index, buffer) in arguments.into_iter().enumerate() {
            // SAFETY: live Metal buffers of this device, as large as the kernel reads or writes them for this many
            // vectors and threadgroups (the table checked above), which `Pending` keeps and nobody touches until the GPU is done; offset 0 is
            // inside each.
            unsafe { encoder.setBuffer_offset_atIndex(Some(buffer.buffer()), 0, index) };
        }
        let count = vectors as u32;
        // SAFETY: `count` is valid for its 4 bytes, which Metal copies into the command buffer now.
        unsafe { encoder.setBytes_length_atIndex(NonNull::from(&count).cast(), 4, buffers.len()) };
        let size = |width: usize| MTLSize {
            width,
            height: 1,
            depth: 1,
        };
        if let (Some(_), Some(counts)) = (shape.hashed, buffers.last()) {
            // SAFETY: a live Metal buffer with room for what the kernel counts, which `Pending` keeps as the others.
            unsafe { encoder.setBuffer_offset_atIndex(Some(counts.buffer()), 0, buffers.len() + 2) };
        }
        let groups = table.map_or(1, GroupTable::places);
        let passes = table.map_or(1, |table| passes(query, shape, &batch, table.buffer.len()));
        let step = groups.div_ceil(passes);
        for first in (0..groups).step_by(step) {
            // the encoder is serial, and Metal tracks the table: what a kernel wrote there is there for the next, in this
            // command buffer and in those after it
            for refine in 0..=u32::from(table.is_some() && query.refines()) {
                let range = [
                    first as u32,
                    step as u32,
                    table.map_or(0, GroupTable::place_bits),
                    refine,
                ];
                // SAFETY: `range` is valid for its 16 bytes, which Metal copies into the command buffer now.
                unsafe { encoder.setBytes_length_atIndex(NonNull::from(&range).cast(), 16, buffers.len() + 1) };
                encoder.dispatchThreadgroups_threadsPerThreadgroup(size(threadgroups), size(THREADS));
            }
        }
        encoder.endEncoding();
        let pending = Pending {
            scanner: self,
            commands,
            batch,
            buffers,
            slots,
            hashed: shape.hashed.is_some(),
            _table: table.map(|t| t.buffer.clone()),
            query: query.clone(),
            threadgroups,
        };
        pending.commands.commit();
        Ok(pending)
    }
}

/// In how many passes over the rows to add `batch` into a [`GroupTable`] of `bytes` bytes, each for a part of the groups: more than one
/// where rows next to each other are of groups all over a large table. Sorted or clustered keys are not, which the first key's
/// tiles tell where it is a column: how far apart the values of a vector can be.
fn passes(query: &ScanQuery, shape: &Shape, batch: &Batch, bytes: usize) -> usize {
    if shape.hashed.is_some() {
        // sorted or not, they are all over it
        return bytes.div_ceil(PASS_BYTES);
    }
    let (Some(key), Some(&dim)) = (query.keys.first(), shape.dims.first()) else {
        return 1;
    };
    let mut columns = key.0.iter().filter_map(|op| match op {
        Op::Column(c) => Some(usize::from(*c)),
        _ => None,
    });
    let spread = match (columns.next(), columns.next()) {
        (Some(c), None) if !query.lookup[c] && !query.is_double(c) => {
            let of_vector = |tile: &Tile| {
                // differences to the value before are small, or the storage would not have kept those
                let span = if tile.form != 0 {
                    0.0
                } else {
                    (f64::from(tile.bits)).exp2()
                };
                (span / dim as f64).min(1.0)
            };
            let tiles = batch.tiles[query.tile_of(c)..].iter().step_by(query.tiles());
            tiles.map(of_vector).sum::<f64>() / batch.rows.len() as f64
        }
        _ => 1.0,
    };
    ((bytes as f64 * spread) as usize).div_ceil(PASS_BYTES).max(1)
}
