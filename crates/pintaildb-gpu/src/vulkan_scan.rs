//! Running the generated kernels of [`crate::scan_wgsl`] on Vulkan over storage blocks, several batches at once: what
//! [`crate::metal_scan`] is on macOS.
//!
//! A kernel reads blocks through an array of buffers, as plain Vulkan has no addresses. Importing memory costs tens of
//! microseconds however little it is (`docs/GPU_DESIGN.md` §12.1), so blocks are not imported one by one: making a
//! [`Scanner`] has the process's allocator put storage blocks into regions from then on
//! ([`pintaildb_common::alloc::regions`]), and the scanner imports a region once and keeps it. A block that is not in one (read
//! before the GPU was opened, of another size, in a process with another allocator, on Windows), or that is in one more
//! region than the array has room for, is copied into memory the driver allocated.
//!
//! A [`Batch`] holds the blocks its tiles point into. [`Scanner::submit`] hands it to the GPU and returns at once with
//! a [`Pending`], which keeps the batch until the GPU is done: so the next batch is filled while this one runs.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use ash::vk;
use pintaildb_common::alloc::regions;

use crate::batch::keep_free;
pub use crate::batch::{Batch, FilledTable, FilledView, GroupTable, Place};
use crate::scan::{COUNTS, MAX_SLOTS, ScanQuery, Shape, Tile};
use crate::scan_wgsl;
use crate::vulkan::{Buffer, GpuBuffer, Inner, Plain, Result, Shared, failed};

const MAX_WORKGROUPS: usize = 1024;
/// Vectors a workgroup should have at least: 16 rows a thread, or putting the sums together costs more than the rows.
const VECTORS_PER_WORKGROUP: usize = 2;
/// The most buffers a batch's tiles point into, with the one that is nowhere, where the device takes as many.
const MAX_BUFFERS: usize = 256;
/// The least memory that copies go into at once; each further piece of a batch is twice as large.
const COPIES_BYTES: usize = 16 << 20;
/// Buffers of the kernel beside the array.
const FIXED: usize = scan_wgsl::BUFFERS as usize;

/// The buffers a batch's tiles point into.
#[derive(Default)]
pub(crate) struct Held {
    /// the buffers, whose numbers in the kernel are their places here plus 1
    buffers: Vec<vk::Buffer>,
    /// the numbers of regions among them, and what keeps their buffers
    regions: HashMap<usize, (u64, Arc<Buffer>)>,
    /// memory that copies are in, its number and how much of it is taken
    copies: Vec<(Shared, u64, usize)>,
}

impl Held {
    pub(crate) fn copied_bytes(&self) -> usize {
        self.copies.iter().map(|(buffer, ..)| buffer.len()).sum()
    }
}

/// What one submission needs, to be used again once the GPU is done with it.
struct Run {
    pool: vk::CommandPool,
    commands: vk::CommandBuffer,
    fence: vk::Fence,
    descriptors: vk::DescriptorPool,
    set: vk::DescriptorSet,
    queries: Option<vk::QueryPool>,
}

#[derive(Default)]
struct Cache {
    /// the regions of storage blocks, or that the device did not import one
    regions: HashMap<usize, Option<Arc<Buffer>>>,
    /// by the kernel's source
    pipelines: HashMap<String, vk::Pipeline>,
    /// buffers and submissions of batches that are done, to use again
    free: Vec<Shared>,
    runs: Vec<Run>,
}

pub struct Scanner {
    /// how many buffers the kernels' array has
    array: usize,
    set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    cache: Mutex<Cache>,
    // dropped last: the objects above are destroyed in `Drop` first
    inner: Arc<Inner>,
}

/// A batch the GPU has. Dropping it waits for the GPU.
pub struct Pending<'a> {
    scanner: &'a Scanner,
    /// `None` once the GPU failed: then nothing says that it is done with it
    run: Option<Run>,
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
    workgroups: usize,
    submitted: Instant,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        // the GPU reads the batch's blocks and buffers until then
        if self.finish().is_err() {
            return;
        }
        let Some(run) = self.run.take() else { return };
        let mut cache = self.scanner.cache();
        cache.runs.push(run);
        cache.free.append(&mut self.buffers);
        cache
            .free
            .extend(self.batch.held.copies.drain(..).map(|(buffer, ..)| buffer));
    }
}

impl Pending<'_> {
    /// Waits until the GPU is done with the batch.
    fn finish(&mut self) -> Result<()> {
        let run = self.run.as_ref().ok_or("the GPU failed")?;
        // SAFETY: the fence of this batch's submission, which lives as long as `run`.
        let done = unsafe { self.scanner.inner.device.wait_for_fences(&[run.fence], true, u64::MAX) };
        if let Err(e) = done {
            // a lost device, which runs nothing any more; its objects are left as they are
            self.run = None;
            return Err(format!("vkWaitForFences: {e}"));
        }
        Ok(())
    }

    /// Waits for the GPU and gives the sums: per group its rows, sums and largest values, as 128-bit integers, then the
    /// rows that passed the filter; and the seconds the GPU took (where it does not say, since it got the batch). Of a batch
    /// that adds into a [`GroupTable`], no sums; if it is a hash table, its [`COUNTS`].
    pub fn wait(mut self) -> Result<(Vec<i128>, f64)> {
        self.finish()?;
        let mut seconds = self.submitted.elapsed().as_secs_f64();
        let inner = &self.scanner.inner;
        if let (Some(queries), Some(period)) = (
            self.run.as_ref().and_then(|run| run.queries),
            inner.info.timestamp_period,
        ) {
            let mut ticks = [0u64; 2];
            // SAFETY: both timestamps of the pool were written by the submission waited on above.
            unsafe {
                inner.device.get_query_pool_results(
                    queries,
                    0,
                    &mut ticks,
                    vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT,
                )
            }
            .map_err(failed("vkGetQueryPoolResults"))?;
            seconds = ticks[1].saturating_sub(ticks[0]) as f64 * f64::from(period) / 1e9;
        }
        let out = self.buffers.last().ok_or("no results")?.as_slice::<u32>();
        if self.hashed {
            return Ok((out[..COUNTS].iter().map(|&count| count.into()).collect(), seconds));
        }
        let mut sums = vec![0i128; self.slots];
        for partial in out[..2 * self.slots * self.workgroups].chunks_exact((2 * self.slots).max(1)) {
            for (at, (sum, words)) in sums.iter_mut().zip(partial.chunks_exact(2)).enumerate() {
                // the last slot is of the rows that passed, and is added up as the first of a group is
                let slot = at % self.query.per_group();
                let value = u64::from(words[0]) | u64::from(words[1]) << 32;
                *sum = self.query.combine(slot, *sum, self.query.value_of(slot, value));
            }
        }
        Ok((sums, seconds))
    }
}

impl Scanner {
    pub(crate) fn new(inner: Arc<Inner>) -> Result<Self> {
        let array = (inner.info.buffer_arrays as usize)
            .saturating_sub(FIXED)
            .min(MAX_BUFFERS);
        if array < 8 {
            return Err(format!("{}: kernels cannot choose among buffers", inner.info.name));
        }
        if inner.info.host_import.is_some() {
            regions::keep();
        }
        let d = &inner.device;
        let bindings: Vec<_> = (0..=FIXED)
            .map(|b| {
                vk::DescriptorSetLayoutBinding::default()
                    .binding(b as u32)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(if b == FIXED { array as u32 } else { 1 })
                    .stage_flags(vk::ShaderStageFlags::COMPUTE)
            })
            .collect();
        // SAFETY: a call on the live device with a create info whose pointers live across it; `Drop for Scanner` destroys
        // the layout, before the device.
        let set_layout = unsafe {
            d.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings), None)
        }
        .map_err(failed("vkCreateDescriptorSetLayout"))?;
        let set_layouts = [set_layout];
        // SAFETY: as above.
        let pipeline_layout = unsafe {
            d.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts), None)
        }
        .map_err(|e| {
            // SAFETY: the layout made above, which nothing uses.
            unsafe { d.destroy_descriptor_set_layout(set_layout, None) };
            failed("vkCreatePipelineLayout")(e)
        })?;
        Ok(Self {
            array,
            set_layout,
            pipeline_layout,
            cache: Mutex::default(),
            inner,
        })
    }

    fn cache(&self) -> MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a kernel can have the sums of `query` for `batch`, of which `shape` has the groups.
    pub fn takes(&self, query: &ScanQuery, shape: &Shape, batch: &Batch) -> bool {
        let mut shape = shape.clone();
        shape.add(&batch.shape);
        (shape.shared || query.slots(shape.groups()) <= MAX_SLOTS) && self.has_memory(query, &shape)
    }

    /// The most bytes a [`GroupTable`] can have.
    pub fn max_table_bytes(&self) -> usize {
        usize::try_from(self.inner.info.max_storage_buffer_range).unwrap_or(usize::MAX)
    }

    /// A table for batches of `shape`, which is [`Shape::shared`]; with [`Shape::hashed`], of `1 << places` places.
    pub fn table(&self, query: &ScanQuery, shape: &Shape, places: u32) -> Result<GroupTable> {
        let bytes = GroupTable::bytes(query, shape, places).ok_or("a table of no such size")?;
        let mut buffer = self.inner.shared(bytes)?;
        buffer.as_mut_slice::<u32>().fill(0);
        GroupTable::new(buffer, query, shape, places)
    }

    fn has_memory(&self, query: &ScanQuery, shape: &Shape) -> bool {
        scan_wgsl::workgroup_bytes(query, shape) <= self.inner.info.max_shared_memory as usize
    }

    /// After a scan: lets go of free buffers but for [`KEPT_FREE_BYTES`](crate::batch::KEPT_FREE_BYTES). Regions are
    /// kept: they are the process's until it ends.
    pub fn let_go(&self) {
        keep_free(&mut self.cache().free);
    }

    /// How many regions of storage blocks the GPU reads where they are.
    pub fn imported_regions(&self) -> usize {
        self.cache().regions.values().flatten().count()
    }

    /// Makes `batch` hold `block`, for its tiles to point into.
    pub fn block(&self, batch: &mut Batch, block: &Arc<Vec<u8>>) -> Result<Place> {
        let Some(address) = self.in_region(batch, block)? else {
            return self.copy(batch, block.as_slice());
        };
        batch.blocks.push(block.clone());
        Ok(Place {
            address,
            bytes: block.len(),
        })
    }

    /// The address of `block` in its region, if it is in one that the GPU has and the batch has room for.
    fn in_region(&self, batch: &mut Batch, block: &[u8]) -> Result<Option<u64>> {
        let Some(place) = regions::find(block.as_ptr()) else {
            return Ok(None);
        };
        if place.offset + block.len() > regions::REGION_BYTES {
            return Err("a block past its region".into());
        }
        let held = &mut batch.held;
        if let Some((number, _)) = held.regions.get(&place.region) {
            return Ok(Some(number << 32 | place.offset as u64));
        }
        // a quarter of the array is left for copies
        if held.buffers.len() >= self.array / 4 * 3 {
            return Ok(None);
        }
        let region = self
            .cache()
            .regions
            .entry(place.region)
            .or_insert_with(|| {
                // SAFETY: a region is readable and writable memory of the process until it ends, so it outlives the buffer. The
                // kernels read no more of it than the 4-byte words that a tile's values are in, and `Batch::tile` checks that
                // those are within a block, which the batch holds an `Arc` of until the GPU is done (`Pending`): shared,
                // it is neither freed nor written meanwhile.
                unsafe { self.inner.import(place.start.as_ptr(), regions::REGION_BYTES) }
                    .ok()
                    .map(Arc::new)
            })
            .clone();
        let Some(region) = region else { return Ok(None) };
        held.buffers.push(region.buffer);
        let number = held.buffers.len() as u64;
        held.regions.insert(place.region, (number, region));
        Ok(Some(number << 32 | place.offset as u64))
    }

    /// Makes `batch` hold a copy of `values`, from a multiple of 8 bytes on.
    fn copy<T: Plain>(&self, batch: &mut Batch, values: &[T]) -> Result<Place> {
        let bytes = size_of_val(values);
        // the kernel reads whole words
        let needed = bytes.next_multiple_of(8);
        let held = &mut batch.held;
        if held
            .copies
            .last()
            .is_none_or(|(buffer, _, used)| buffer.len() - used < needed)
        {
            if held.buffers.len() + 1 >= self.array {
                return Err("a batch in more buffers than a kernel can have".into());
            }
            let most = self.inner.info.max_storage_buffer_range as usize / 2;
            let larger = held.copies.last().map_or(COPIES_BYTES, |(buffer, ..)| buffer.len() * 2);
            let buffer = self.buffer(larger.min(most.max(COPIES_BYTES)).max(needed))?;
            held.buffers.push(buffer.vk_buffer());
            held.copies.push((buffer, held.buffers.len() as u64, 0));
        }
        let (buffer, number, used) = held.copies.last_mut().ok_or("no memory for copies")?;
        let at = *used / size_of::<T>();
        buffer.as_mut_slice::<T>()[at..at + values.len()].copy_from_slice(values);
        let place = Place {
            address: *number << 32 | *used as u64,
            bytes,
        };
        *used += needed;
        Ok(place)
    }

    /// Makes `batch` hold a copy of `values`, for its tiles to point into: what the CPU had to decode.
    pub fn values(&self, batch: &mut Batch, values: &[i64]) -> Result<Place> {
        self.copy(batch, values)
    }

    /// A shared buffer of at least `bytes` bytes: one that is free, or a new one.
    fn buffer(&self, bytes: usize) -> Result<Shared> {
        let bytes = bytes.max(4096).next_power_of_two();
        let mut cache = self.cache();
        if let Some(at) = cache.free.iter().position(|b| b.len() == bytes) {
            return Ok(cache.free.swap_remove(at));
        }
        drop(cache);
        self.inner.shared(bytes)
    }

    /// The kernel of `query` for batches of `shape`, compiled the first time it is asked for.
    fn pipeline(&self, query: &ScanQuery, shape: &Shape, again: bool) -> Result<vk::Pipeline> {
        let source = scan_wgsl::source(query, shape, self.array, again)?;
        if let Some(&pipeline) = self.cache().pipelines.get(&source) {
            return Ok(pipeline);
        }
        if !self.has_memory(query, shape) {
            return Err(format!(
                "a kernel that shares {} bytes",
                scan_wgsl::workgroup_bytes(query, shape)
            ));
        }
        let words = scan_wgsl::spirv(&source)?;
        let d = &self.inner.device;
        // SAFETY: SPIR-V that naga wrote and validated, of capabilities the device was opened with; the module is destroyed
        // below.
        let module = unsafe { d.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None) }
            .map_err(failed("vkCreateShaderModule"))?;
        let create = [vk::ComputePipelineCreateInfo::default()
            .stage(
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::COMPUTE)
                    .module(module)
                    .name(c"main"),
            )
            .layout(self.pipeline_layout)];
        // SAFETY: a live module and layout of this device, whose bindings are those the kernel declares.
        let made = unsafe { d.create_compute_pipelines(vk::PipelineCache::null(), &create, None) };
        // SAFETY: the module is no longer needed once the pipeline is made (or not).
        unsafe { d.destroy_shader_module(module, None) };
        let pipeline = made.map_err(|(_, e)| format!("a generated kernel: {e}"))?[0];
        let mut cache = self.cache();
        if let Some(other) = cache.pipelines.insert(source, pipeline) {
            // another thread compiled it meanwhile, and may be using that one: it is kept under a name nothing asks for
            let unused = format!("unused {}", cache.pipelines.len());
            cache.pipelines.insert(unused, other);
        }
        Ok(pipeline)
    }

    /// Whether the kernel of `query` for batches of `shape` is compiled: if not, the first batch waits for it.
    pub fn is_compiled(&self, query: &ScanQuery, shape: &Shape) -> Result<bool> {
        for &again in kernels(query, shape) {
            let source = scan_wgsl::source(query, shape, self.array, again)?;
            if !self.cache().pipelines.contains_key(&source) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Compiles the kernel of `query` for batches of `shape`, if it is not yet.
    pub fn compile(&self, query: &ScanQuery, shape: &Shape) -> Result<()> {
        kernels(query, shape)
            .iter()
            .try_for_each(|&again| self.pipeline(query, shape, again).map(|_| ()))
    }

    /// What a submission needs: what another is done with, or new.
    fn run(&self) -> Result<Run> {
        if let Some(run) = self.cache().runs.pop() {
            return Ok(run);
        }
        let d = &self.inner.device;
        let mut run = Run {
            pool: vk::CommandPool::null(),
            commands: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
            descriptors: vk::DescriptorPool::null(),
            set: vk::DescriptorSet::null(),
            queries: None,
        };
        let made = (|| {
            let pool = vk::CommandPoolCreateInfo::default()
                .queue_family_index(self.inner.queue_family)
                .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
            // SAFETY: calls on the live device with create infos whose pointers live across them; `destroy` takes care of
            // what they make, here where one fails, or in `Drop for Scanner`.
            unsafe {
                run.pool = d
                    .create_command_pool(&pool, None)
                    .map_err(failed("vkCreateCommandPool"))?;
                let commands = vk::CommandBufferAllocateInfo::default()
                    .command_pool(run.pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1);
                run.commands = d
                    .allocate_command_buffers(&commands)
                    .map_err(failed("vkAllocateCommandBuffers"))?[0];
                run.fence = d
                    .create_fence(&vk::FenceCreateInfo::default(), None)
                    .map_err(failed("vkCreateFence"))?;
                let sizes = [vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count((FIXED + self.array) as u32)];
                let pool = vk::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&sizes);
                run.descriptors = d
                    .create_descriptor_pool(&pool, None)
                    .map_err(failed("vkCreateDescriptorPool"))?;
                let layouts = [self.set_layout];
                let set = vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(run.descriptors)
                    .set_layouts(&layouts);
                run.set = d
                    .allocate_descriptor_sets(&set)
                    .map_err(failed("vkAllocateDescriptorSets"))?[0];
                if self.inner.info.timestamp_period.is_some() {
                    let pool = vk::QueryPoolCreateInfo::default()
                        .query_type(vk::QueryType::TIMESTAMP)
                        .query_count(2);
                    let queries = d.create_query_pool(&pool, None).map_err(failed("vkCreateQueryPool"))?;
                    run.queries = Some(queries);
                }
            }
            Ok(())
        })();
        match made {
            Ok(()) => Ok(run),
            Err(e) => {
                self.destroy(run);
                Err(e)
            }
        }
    }

    /// Destroys a run that the GPU does not have.
    fn destroy(&self, run: Run) {
        let d = &self.inner.device;
        // SAFETY: objects of this device, or null, which Vulkan takes; by the caller, no submission uses them.
        unsafe {
            if let Some(queries) = run.queries {
                d.destroy_query_pool(queries, None);
            }
            d.destroy_descriptor_pool(run.descriptors, None);
            d.destroy_fence(run.fence, None);
            d.destroy_command_pool(run.pool, None);
        }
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
        let pipelines = kernels(query, shape)
            .iter()
            .map(|&again| self.pipeline(query, shape, again))
            .collect::<Result<Vec<_>>>()?;
        let slots = if shape.shared { 0 } else { query.slots(shape.groups()) };
        let workgroups = (vectors / VECTORS_PER_WORKGROUP).clamp(1, MAX_WORKGROUPS);

        let constants = query.constants();
        let mut tiles = self.buffer(size_of_val(&batch.tiles[..]))?;
        for (to, tile) in tiles.as_mut_slice::<Tile>().iter_mut().zip(&batch.tiles) {
            *to = *tile;
        }
        let mut rows = self.buffer((2 + vectors) * 4)?;
        rows.as_mut_slice::<u32>()[0] = vectors as u32;
        rows.as_mut_slice::<u32>()[1..=vectors].copy_from_slice(&batch.rows);
        rows.as_mut_slice::<u32>()[1 + vectors] = table.map_or(0, GroupTable::place_bits);
        let mut k = self.buffer(constants.len() * 8)?;
        k.as_mut_slice::<i64>()[..constants.len()].copy_from_slice(&constants);
        let mut tables = self.buffer(batch.tables.len() * 4)?;
        tables.as_mut_slice::<u32>()[..batch.tables.len()].copy_from_slice(&batch.tables);
        let mut out = self.buffer(workgroups * slots * 8)?;
        if shape.hashed.is_some() {
            out.as_mut_slice::<u32>()[..COUNTS].fill(0);
        }
        let nowhere = rows.vk_buffer();
        let buffers = vec![tiles, rows, k, tables, out];

        let run = self.run()?;
        let whole = |buffer| {
            vk::DescriptorBufferInfo::default()
                .buffer(buffer)
                .offset(0)
                .range(vk::WHOLE_SIZE)
        };
        let mut fixed: Vec<_> = buffers.iter().map(|b| whole(b.vk_buffer())).collect();
        // what the kernel counts of a batch for a hash table: the kernels of others have no such binding
        let counts = fixed[scan_wgsl::OUT as usize];
        fixed.push(counts);
        if let Some(table) = table {
            fixed[scan_wgsl::OUT as usize] = whole(table.buffer.vk_buffer());
        }
        // what no tile points into is still a buffer
        let mut array = vec![whole(nowhere); self.array];
        for (to, &buffer) in array[1..].iter_mut().zip(&batch.held.buffers) {
            *to = whole(buffer);
        }
        let write = |binding: usize, infos| {
            vk::WriteDescriptorSet::default()
                .dst_set(run.set)
                .dst_binding(binding as u32)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(infos)
        };
        let mut writes: Vec<_> = fixed.chunks(1).enumerate().map(|(b, info)| write(b, info)).collect();
        writes.push(write(FIXED, &array));
        let submitted = Instant::now();
        if let Err(e) = self.start(&run, &pipelines, &writes, workgroups as u32) {
            self.destroy(run);
            return Err(e);
        }
        Ok(Pending {
            scanner: self,
            run: Some(run),
            batch,
            buffers,
            slots,
            hashed: shape.hashed.is_some(),
            _table: table.map(|t| t.buffer.clone()),
            query: query.clone(),
            workgroups,
            submitted,
        })
    }

    /// Records and submits `run`, which runs `pipelines` one after another; after an error, the GPU does not have it.
    fn start(
        &self,
        run: &Run,
        pipelines: &[vk::Pipeline],
        writes: &[vk::WriteDescriptorSet],
        workgroups: u32,
    ) -> Result<()> {
        let d = &self.inner.device;
        let commands = run.commands;
        let to_host = [vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::SHADER_WRITE)
            .dst_access_mask(vk::AccessFlags::HOST_READ)];
        // Batches that add into one table may run at once, as their additions and maxima come to the same in any order. Not
        // so with a second kernel: that has to see all of the first, and neither may meet another batch's.
        let between = [vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::SHADER_WRITE)
            .dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE)];
        let submission = [commands];
        let submit = [vk::SubmitInfo::default().command_buffers(&submission)];
        // SAFETY: the run is new or its last submission was waited on (`Drop for Pending`), so its set, commands and fence
        // are free to write. Every buffer named is a live one of this device, as large as the kernel reads or writes it
        // for this many vectors and workgroups, which `Pending` keeps, with the batch, until the fence says that the GPU
        // is done; nobody writes them meanwhile. The queue is locked while it is submitted to.
        unsafe {
            d.update_descriptor_sets(writes, &[]);
            d.reset_fences(&[run.fence]).map_err(failed("vkResetFences"))?;
            let begin = vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            d.begin_command_buffer(commands, &begin)
                .map_err(failed("vkBeginCommandBuffer"))?;
            if let Some(queries) = run.queries {
                d.cmd_reset_query_pool(commands, queries, 0, 2);
                d.cmd_write_timestamp(commands, vk::PipelineStageFlags::TOP_OF_PIPE, queries, 0);
            }
            d.cmd_bind_descriptor_sets(
                commands,
                vk::PipelineBindPoint::COMPUTE,
                self.pipeline_layout,
                0,
                &[run.set],
                &[],
            );
            for &pipeline in pipelines {
                if pipelines.len() > 1 {
                    // also after the batches submitted before: the barrier is for all commands the queue got before it
                    d.cmd_pipeline_barrier(
                        commands,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        vk::DependencyFlags::empty(),
                        &between,
                        &[],
                        &[],
                    );
                }
                d.cmd_bind_pipeline(commands, vk::PipelineBindPoint::COMPUTE, pipeline);
                d.cmd_dispatch(commands, workgroups, 1, 1);
            }
            d.cmd_pipeline_barrier(
                commands,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &to_host,
                &[],
                &[],
            );
            if let Some(queries) = run.queries {
                d.cmd_write_timestamp(commands, vk::PipelineStageFlags::BOTTOM_OF_PIPE, queries, 1);
            }
            d.end_command_buffer(commands).map_err(failed("vkEndCommandBuffer"))?;
            d.queue_submit(*self.inner.queue(), &submit, run.fence)
                .map_err(failed("vkQueueSubmit"))
        }
    }
}

impl Drop for Scanner {
    fn drop(&mut self) {
        let mut cache = std::mem::take(&mut *self.cache());
        for run in cache.runs.drain(..) {
            self.destroy(run);
        }
        let d = &self.inner.device;
        // SAFETY: objects of this device, none in use: a `Pending` borrows the scanner and waits for the GPU.
        unsafe {
            for &pipeline in cache.pipelines.values() {
                d.destroy_pipeline(pipeline, None);
            }
            d.destroy_pipeline_layout(self.pipeline_layout, None);
            d.destroy_descriptor_set_layout(self.set_layout, None);
        }
    }
}

/// Which kernels a batch runs one after another, by whether it is the one that reads the rows again (`scan_wgsl::source`).
fn kernels(query: &ScanQuery, shape: &Shape) -> &'static [bool] {
    if shape.shared && query.refines() {
        &[false, true]
    } else {
        &[false]
    }
}
