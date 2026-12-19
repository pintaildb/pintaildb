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
use crate::metal::{GpuBuffer, Result, Shared};
use crate::scan::{self, LANES, ScanQuery, Shape, THREADS, Tile, VECTOR_ROWS};

const MAX_THREADGROUPS: usize = 1024;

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
}

pub struct Scanner {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    cache: Mutex<Cache>,
}

/// A place in memory that a batch's tiles point into: [`Batch::block`] or [`Batch::values`].
#[derive(Debug, Clone, Copy)]
pub struct Place {
    address: u64,
    bytes: usize,
}

/// Rows for one run of the kernel: per vector its rows, then a tile for each column.
#[derive(Default)]
pub struct Batch {
    rows: Vec<u32>,
    tiles: Vec<Tile>,
    tables: Vec<u32>,
    /// what its tiles need of the kernel
    shape: Shape,
    blocks: Vec<Arc<Vec<u8>>>,
    buffers: Vec<Retained<ProtocolObject<dyn MTLBuffer>>>,
    values: Vec<Shared>,
}

impl Batch {
    pub fn new(columns: usize) -> Self {
        Self {
            shape: Shape::new(columns),
            ..Self::default()
        }
    }

    fn columns(&self) -> usize {
        self.shape.wide.len()
    }

    /// How many vectors it has.
    pub fn vectors(&self) -> usize {
        self.rows.len()
    }

    /// Starts a vector of `rows` rows, whose tiles (one a column, in order) come next.
    pub fn vector(&mut self, rows: usize) -> Result<()> {
        if rows == 0 || rows > VECTOR_ROWS || self.tiles.len() != self.rows.len() * self.columns() {
            return Err(format!("a vector of {rows} rows after {} tiles", self.tiles.len()));
        }
        self.rows.push(rows as u32);
        Ok(())
    }

    /// The next column of the vector: `bits` bits a value, packed one after another from byte `byte` of `place` (none
    /// for no bits), to which `base` and `delta` times the row are added; if they are `running`, each is the difference to
    /// the value before and they are added up first; of a lookup, codes of the table at `table`.
    #[allow(clippy::too_many_arguments, reason = "the parts of a tile")]
    pub fn tile(
        &mut self,
        place: Option<Place>,
        byte: usize,
        bits: u32,
        base: i64,
        delta: i64,
        running: bool,
        table: u32,
    ) -> Result<()> {
        let columns = self.columns();
        let column = self.tiles.len() % columns;
        let rows = *self.rows.last().ok_or("a tile before any vector")? as usize;
        if self.tiles.len() >= self.rows.len() * columns || bits > 64 {
            return Err(format!(
                "a tile of {bits} bits after {} of {columns} columns",
                self.tiles.len()
            ));
        }
        // the kernel reads whole words: from the one the first byte is in, to the one the last bit is in
        let (address, first) = match place {
            Some(place) if bits > 0 => {
                let address = place.address + byte as u64;
                let end = byte + (rows * bits as usize).div_ceil(8);
                if end > place.bytes {
                    return Err(format!("packed values to byte {end} of {}", place.bytes));
                }
                (address & !3, (address & 3) as u32 * 8)
            }
            _ if bits > 0 => return Err("packed values that are nowhere".into()),
            // set to somewhere the GPU can read when the batch goes
            _ => (0, 0),
        };
        self.shape.add_tile(column, bits, delta, running);
        self.tiles.push(Tile {
            address,
            base,
            delta,
            bits,
            first,
            table,
            running: u32::from(running),
            runs: 0,
        });
        Ok(())
    }

    /// The next column of the vector, as [`Self::tile`], where a row has the value of its run: `values` values of `bits`
    /// bits, packed from byte `byte` of `place` on, and from byte `runs_byte` of `runs` on, 8 bytes for every 32 rows: a
    /// bit for each that starts a run, then as 32 bits how many runs start before them, from the first value on. Rows
    /// that lead past the last value get that.
    pub fn runs(
        &mut self,
        (place, byte): (Place, usize),
        bits: u32,
        values: u32,
        (runs, runs_byte): (Place, usize),
    ) -> Result<()> {
        let rows = *self.rows.last().ok_or("a tile before any vector")? as usize;
        let end = byte + (values as usize * bits as usize).div_ceil(8);
        if values == 0 || bits == 0 || end > place.bytes {
            return Err(format!("{values} values of runs to byte {end} of {}", place.bytes));
        }
        let end = runs_byte + rows.div_ceil(32) * 8;
        if end > runs.bytes || !runs_byte.is_multiple_of(8) {
            return Err(format!("runs to byte {end} of {}", runs.bytes));
        }
        let column = self.tiles.len() % self.columns();
        self.tile(None, 0, 0, 0, 0, false, values - 1)?;
        let tile = self.tiles.last_mut().ok_or("no tile")?;
        let address = place.address + byte as u64;
        (tile.address, tile.first) = (address & !3, (address & 3) as u32 * 8);
        tile.bits = bits;
        tile.runs = runs.address + runs_byte as u64;
        self.shape.add_tile(column, bits, 0, false);
        self.shape.runs[column] = true;
        Ok(())
    }

    /// Adds a lookup table, and returns where it starts. Codes past its end are the caller's to rule out.
    pub fn table(&mut self, values: &[u32]) -> u32 {
        let at = self.tables.len() as u32;
        self.tables.extend_from_slice(values);
        at
    }
}

/// A batch the GPU has. Dropping it waits for the GPU.
pub struct Pending<'a> {
    scanner: &'a Scanner,
    commands: Retained<ProtocolObject<dyn MTLCommandBuffer>>,
    batch: Batch,
    /// what the kernel reads, and last the partial sums it writes
    buffers: Vec<Shared>,
    slots: usize,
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
        cache.free.append(&mut self.batch.values);
    }
}

impl Pending<'_> {
    /// Waits for the GPU and gives the sums: per group its rows, sums and largest values, as 128-bit integers, then the rows that
    /// passed the filter; and the seconds the GPU took.
    pub fn wait(self) -> Result<(Vec<i128>, f64)> {
        self.commands.waitUntilCompleted();
        if self.commands.status() != MTLCommandBufferStatus::Completed {
            let error = self.commands.error().map(|e| e.localizedDescription().to_string());
            return Err(format!("the scan kernel failed: {}", error.unwrap_or_default()));
        }
        let mut sums = vec![0i128; self.slots];
        let out = self.buffers.last().ok_or("no results")?.as_slice::<u32>();
        for partial in out[..2 * self.slots * self.threadgroups].chunks_exact(2 * self.slots) {
            for (at, (sum, words)) in sums.iter_mut().zip(partial.chunks_exact(2)).enumerate() {
                let value = i128::from((u64::from(words[0]) | u64::from(words[1]) << 32) as i64);
                // the last slot is of the rows that passed, and is added up as the first of a group is
                *sum = self.query.combine(at % self.query.per_group(), *sum, value);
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

    /// Lets go of the buffers of blocks that are gone.
    pub fn forget_dead_blocks(&self) {
        self.cache().blocks.retain(|_, w| w.block.strong_count() > 0);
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
                let wrapped = self.wrap(block)?;
                let found = (wrapped.buffer.clone(), wrapped.address);
                cache.blocks.insert(start, wrapped);
                found
            }
        };
        batch.blocks.push(block.clone());
        batch.buffers.push(buffer);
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
        batch.values.push(buffer);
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
        let vectors = batch.rows.len();
        if vectors == 0 || batch.columns() != query.columns || batch.tiles.len() != vectors * query.columns {
            return Err(format!("{vectors} vectors with {} tiles", batch.tiles.len()));
        }
        shape.add(&batch.shape);
        let pipeline = self.pipeline(query, shape)?;
        let slots = query.slots(shape.groups());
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
        let out = self.buffer(threadgroups * slots * 8)?;
        let buffers = vec![tiles, rows, k, tables, out];

        let commands = self.queue.commandBuffer().ok_or("no command buffer")?;
        let encoder = commands.computeCommandEncoder().ok_or("no compute encoder")?;
        encoder.setComputePipelineState(&pipeline);
        for buffer in &batch.buffers {
            let resource: &ProtocolObject<dyn MTLResource> = ProtocolObject::from_ref(&**buffer);
            encoder.useResource_usage(resource, MTLResourceUsage::Read);
        }
        for buffer in &batch.values {
            let resource: &ProtocolObject<dyn MTLResource> = ProtocolObject::from_ref(buffer.buffer());
            encoder.useResource_usage(resource, MTLResourceUsage::Read);
        }
        for (index, buffer) in buffers.iter().enumerate() {
            // SAFETY: live Metal buffers of this device, as large as the kernel reads or writes them for this many
            // vectors and threadgroups, which `Pending` keeps and nobody touches until the GPU is done; offset 0 is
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
        encoder.dispatchThreadgroups_threadsPerThreadgroup(size(threadgroups), size(THREADS));
        encoder.endEncoding();
        let pending = Pending {
            scanner: self,
            commands,
            batch,
            buffers,
            slots,
            query: query.clone(),
            threadgroups,
        };
        pending.commands.commit();
        Ok(pending)
    }
}
