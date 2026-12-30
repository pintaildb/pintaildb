//! Metal on Apple silicon: the device, buffers the CPU and GPU share, and running a kernel on them.
//!
//! Two kinds of buffer:
//! - [`Wrapped`]: memory the process already has, borrowed for as long as the GPU may read it
//!   (`newBufferWithBytesNoCopy`). The GPU only reads it; nothing is copied.
//! - [`Shared`]: memory Metal allocates, which kernels write and the CPU reads back once they are done.
//!
//! [`Device::run`] commits one command buffer and waits for it. It borrows the buffers, those kernels only read shared
//! and those they write exclusively, so the borrow checker keeps the CPU from writing what the GPU reads, or reading
//! what it writes, while kernels run.

use std::collections::HashMap;
use std::ffi::c_void;
use std::marker::PhantomData;
use std::ptr::NonNull;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBuffer, MTLCommandBuffer, MTLCommandBufferStatus, MTLCommandEncoder, MTLCommandQueue, MTLComputeCommandEncoder,
    MTLComputePipelineState, MTLCreateSystemDefaultDevice, MTLDevice, MTLGPUFamily, MTLLibrary, MTLResource,
    MTLResourceOptions, MTLResourceUsage, MTLSize,
};

use crate::PAGE;
use crate::query::{self, Plan};

/// The kernels, compiled the first time one of them runs.
const KERNELS: &str = include_str!("kernels.metal");

/// Names of the kernels in [`KERNELS`].
const KERNEL_NAMES: &[&str] = &[
    "empty",
    "sum_i32",
    "group_local",
    "group_merge",
    "group_global",
    "clear_u32",
    "sum_bitpacked",
    "aggregate",
    "reduce_partials",
];

pub type Result<T> = std::result::Result<T, String>;

/// Values a kernel reads or writes in place: numbers with no padding, any bits of which are a value.
pub trait Plain: Copy + Default + sealed::Sealed {}
impl Plain for u8 {}
impl Plain for u32 {}
impl Plain for i32 {}
impl Plain for u64 {}
impl Plain for i64 {}
impl Plain for crate::bitpack::GroupRef {}
impl Plain for crate::scan::Tile {}
mod sealed {
    pub trait Sealed {}
    impl Sealed for u8 {}
    impl Sealed for u32 {}
    impl Sealed for i32 {}
    impl Sealed for u64 {}
    impl Sealed for i64 {}
    // `#[repr(C)]` of four `u32`s
    impl Sealed for crate::bitpack::GroupRef {}
    // `#[repr(C)]` of three 64-bit and four 32-bit integers: 40 bytes, no padding
    impl Sealed for crate::scan::Tile {}
}

type Buffer = ProtocolObject<dyn MTLBuffer>;

/// What the device is.
#[derive(Debug, Clone)]
pub struct Info {
    pub name: String,
    pub unified_memory: bool,
    pub max_threadgroup_memory: usize,
    /// the newest of the Apple GPU families 7–9 it supports
    pub apple_family: u32,
    pub recommended_working_set: u64,
}

/// How long a kernel took: from commit to completion as the CPU saw it, and on the GPU.
#[derive(Debug, Clone, Copy, Default)]
pub struct Timing {
    pub wall: Duration,
    pub gpu: Duration,
}

/// A buffer a kernel can be given.
pub trait GpuBuffer {
    fn buffer(&self) -> &Buffer;
    /// Its address on the GPU, for tables of buffers that kernels read through.
    fn gpu_address(&self) -> u64 {
        self.buffer().gpuAddress()
    }
}

/// Memory of the process, borrowed for the GPU to read (`newBufferWithBytesNoCopy`).
pub struct Wrapped<'a> {
    buffer: Retained<Buffer>,
    _data: PhantomData<&'a [u8]>,
}

impl GpuBuffer for Wrapped<'_> {
    fn buffer(&self) -> &Buffer {
        &self.buffer
    }
}

/// Memory Metal allocated, shared by CPU and GPU.
pub struct Shared {
    buffer: Retained<Buffer>,
    bytes: usize,
}

// SAFETY: a Metal buffer may be used from any thread (Metal's resources are thread-safe objects; objc2 leaves
// `MTLBuffer` unmarked only because it marks no protocol object so). `Shared` hands out its contents only through
// `&self`/`&mut self`, so moving it to another thread moves those borrows' rules with it, and the GPU writes it only
// inside `Device::run`, which borrows it exclusively.
unsafe impl Send for Shared {}

// SAFETY: as above, and through `&self` its contents can only be read. What is shared while the GPU writes it (a
// `batch::GroupTable`) gives out nothing to read until the GPU is done.
unsafe impl Sync for Shared {}

impl GpuBuffer for Shared {
    fn buffer(&self) -> &Buffer {
        &self.buffer
    }
}

impl Shared {
    pub(crate) fn of(buffer: Retained<Buffer>, bytes: usize) -> Self {
        Self { buffer, bytes }
    }

    /// Its bytes.
    #[allow(clippy::len_without_is_empty, reason = "a buffer is never empty")]
    pub fn len(&self) -> usize {
        self.bytes
    }

    /// Its bytes as values of `T`.
    pub fn as_slice<T: Plain>(&self) -> &[T] {
        // SAFETY: `contents` is the start of the buffer's `bytes` bytes, page-aligned, which Metal keeps for as long as
        // `self.buffer` lives; `T` is a plain number, valid for any bits. The GPU writes it only in `Device::run`,
        // which borrows it exclusively, so nothing writes it while this shared borrow lasts.
        unsafe { std::slice::from_raw_parts(self.buffer.contents().as_ptr().cast::<T>(), self.bytes / size_of::<T>()) }
    }

    /// Its bytes as values of `T`, to write.
    pub fn as_mut_slice<T: Plain>(&mut self) -> &mut [T] {
        // SAFETY: as for `as_slice`; `&mut self` keeps the GPU and every other borrow away from it meanwhile.
        unsafe {
            std::slice::from_raw_parts_mut(self.buffer.contents().as_ptr().cast::<T>(), self.bytes / size_of::<T>())
        }
    }
}

/// An argument of a kernel, at the index of its place in [`Step::args`].
#[derive(Debug, Clone)]
pub enum Arg {
    /// buffer `i` of the `reads` of [`Device::run`], which kernels only read
    Read(usize),
    /// buffer `i` of its `writes`, which kernels write (and later steps may read)
    Write(usize),
    /// a few bytes of constants (at most 4 KiB, Metal's limit)
    Bytes(Vec<u8>),
}

impl Arg {
    /// A `u32` constant.
    pub fn u32(value: u32) -> Self {
        Self::Bytes(value.to_le_bytes().to_vec())
    }
}

/// One dispatch of a command buffer.
#[derive(Debug, Clone)]
pub struct Step {
    pub kernel: &'static str,
    pub args: Vec<Arg>,
    pub grid: Grid,
}

/// The size of a dispatch.
#[derive(Debug, Clone, Copy)]
pub struct Grid {
    pub threadgroups: usize,
    pub threads: usize,
}

/// The default Metal device, its queue and its kernels.
pub struct Device {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    /// of [`KERNELS`]: a scan of storage blocks, which generates its own, does without them
    pipelines: OnceLock<Result<Pipelines>>,
}

type Pipelines = HashMap<&'static str, Retained<ProtocolObject<dyn MTLComputePipelineState>>>;

impl Device {
    /// The system's default GPU. An error where there is none.
    pub fn open() -> Result<Self> {
        let device = MTLCreateSystemDefaultDevice().ok_or("no Metal device")?;
        let queue = device.newCommandQueue().ok_or("no Metal command queue")?;
        Ok(Self {
            device,
            queue,
            pipelines: OnceLock::new(),
        })
    }

    /// The kernels, ready to run.
    fn pipelines(&self) -> Result<&Pipelines> {
        self.pipelines
            .get_or_init(|| self.compile())
            .as_ref()
            .map_err(Clone::clone)
    }

    fn compile(&self) -> Result<Pipelines> {
        let library = self
            .device
            .newLibraryWithSource_options_error(&NSString::from_str(KERNELS), None)
            .map_err(|e| format!("the kernels did not compile: {}", e.localizedDescription()))?;
        let mut pipelines = HashMap::new();
        for &name in KERNEL_NAMES {
            let function = library
                .newFunctionWithName(&NSString::from_str(name))
                .ok_or_else(|| format!("no kernel {name}"))?;
            let pipeline = self
                .device
                .newComputePipelineStateWithFunction_error(&function)
                .map_err(|e| format!("kernel {name}: {}", e.localizedDescription()))?;
            pipelines.insert(name, pipeline);
        }
        Ok(pipelines)
    }

    /// What runs the generated kernels of [`crate::scan`], on this device's queue.
    pub fn scanner(&self) -> crate::metal_scan::Scanner {
        crate::metal_scan::Scanner::new(self.device.clone(), self.queue.clone())
    }

    pub fn info(&self) -> Info {
        let apple_family = [
            (MTLGPUFamily::Apple9, 9),
            (MTLGPUFamily::Apple8, 8),
            (MTLGPUFamily::Apple7, 7),
        ]
        .into_iter()
        .find(|(family, _)| self.device.supportsFamily(*family))
        .map_or(0, |(_, n)| n);
        Info {
            name: self.device.name().to_string(),
            unified_memory: self.device.hasUnifiedMemory(),
            max_threadgroup_memory: self.device.maxThreadgroupMemoryLength(),
            apple_family,
            recommended_working_set: self.device.recommendedMaxWorkingSetSize(),
        }
    }

    /// The most threads a threadgroup of kernel `name` may have.
    pub fn max_threads(&self, name: &str) -> usize {
        self.pipelines()
            .ok()
            .and_then(|pipelines| pipelines.get(name))
            .map_or(0, |p| p.maxTotalThreadsPerThreadgroup())
    }

    /// `bytes` bytes Metal allocates, zeroed, shared by CPU and GPU.
    pub fn shared(&self, bytes: usize) -> Result<Shared> {
        let buffer = self
            .device
            .newBufferWithLength_options(bytes.max(1), MTLResourceOptions::StorageModeShared)
            .ok_or_else(|| format!("Metal did not allocate {bytes} bytes"))?;
        Ok(Shared { buffer, bytes })
    }

    /// `data` for the GPU to read, without a copy. It has to start on a page and cover whole pages ([`PAGE`]).
    pub fn wrap<'a, T: Plain>(&self, data: &'a [T]) -> Result<Wrapped<'a>> {
        let bytes = std::mem::size_of_val(data);
        let start = data.as_ptr();
        if bytes == 0 || !start.cast::<u8>().addr().is_multiple_of(PAGE) || !bytes.is_multiple_of(PAGE) {
            return Err(format!("{bytes} bytes at {start:p} are not whole pages"));
        }
        let pointer = NonNull::from(data).cast::<c_void>();
        // SAFETY: `pointer` is the start of `bytes` bytes that `data` borrows, page-aligned and whole pages, as Metal
        // asks. `Wrapped` holds that borrow for as long as it lives, so the memory stays allocated and unwritten while
        // the buffer can be used; and the buffer is used only in `Device::run`, which waits until the GPU is done
        // before it returns. Kernels only read buffers given as `Arg::Read`. No deallocator: the memory is `data`'s
        // owner's to free.
        let buffer = unsafe {
            self.device.newBufferWithBytesNoCopy_length_options_deallocator(
                pointer,
                bytes,
                MTLResourceOptions::StorageModeShared,
                None,
            )
        }
        .ok_or_else(|| format!("Metal did not wrap {bytes} bytes"))?;
        Ok(Wrapped {
            buffer,
            _data: PhantomData,
        })
    }

    /// Runs `steps` in one command buffer, one after another, and waits for them. Their arguments name buffers of
    /// `reads`, which kernels only read, and of `writes`, which they write. `resident` are buffers kernels read through
    /// addresses in a table rather than as arguments: they are made resident for them.
    pub fn run(
        &self,
        steps: &[Step],
        reads: &[&dyn GpuBuffer],
        writes: &mut [&mut Shared],
        resident: &[&dyn GpuBuffer],
    ) -> Result<Timing> {
        let pipelines = self.pipelines()?;
        let commands = self.queue.commandBuffer().ok_or("no command buffer")?;
        let encoder = commands.computeCommandEncoder().ok_or("no compute encoder")?;
        for buffer in resident {
            let resource: &ProtocolObject<dyn MTLResource> = ProtocolObject::from_ref(buffer.buffer());
            encoder.useResource_usage(resource, MTLResourceUsage::Read);
        }
        let size = |n: usize| MTLSize {
            width: n,
            height: 1,
            depth: 1,
        };
        for step in steps {
            let pipeline = pipelines
                .get(step.kernel)
                .ok_or_else(|| format!("no kernel {}", step.kernel))?;
            encoder.setComputePipelineState(pipeline);
            for (index, arg) in step.args.iter().enumerate() {
                let buffer = match arg {
                    Arg::Read(i) => reads.get(*i).map(|b| b.buffer()),
                    Arg::Write(i) => writes.get(*i).map(|b| &*b.buffer),
                    Arg::Bytes(bytes) => {
                        if bytes.is_empty() || bytes.len() > 4096 {
                            return Err(format!("{} bytes of constants", bytes.len()));
                        }
                        // SAFETY: `bytes` is valid for its length, which Metal copies into the command buffer now.
                        unsafe {
                            encoder.setBytes_length_atIndex(
                                NonNull::from(bytes.as_slice()).cast::<c_void>(),
                                bytes.len(),
                                index,
                            )
                        };
                        continue;
                    }
                };
                let buffer = buffer.ok_or_else(|| format!("kernel {}: no buffer for {arg:?}", step.kernel))?;
                // SAFETY: a live Metal buffer of this device, borrowed (exclusively, where kernels write it) for this
                // whole call, which waits until the GPU is done; offset 0 is inside it.
                unsafe { encoder.setBuffer_offset_atIndex(Some(buffer), 0, index) };
            }
            encoder.dispatchThreadgroups_threadsPerThreadgroup(size(step.grid.threadgroups), size(step.grid.threads));
        }
        encoder.endEncoding();
        let start = Instant::now();
        commands.commit();
        commands.waitUntilCompleted();
        let wall = start.elapsed();
        if commands.status() != MTLCommandBufferStatus::Completed {
            let error = commands.error().map(|e| e.localizedDescription().to_string());
            return Err(format!("the kernels failed: {}", error.unwrap_or_default()));
        }
        let gpu = Duration::from_secs_f64((commands.GPUEndTime() - commands.GPUStartTime()).max(0.0));
        Ok(Timing { wall, gpu })
    }
}

impl Device {
    /// Runs a query's plan (`query.rs`) on `regions`, which its columns name by their place (at most
    /// [`query::MAX_REGIONS`]), and returns its sums, group by group. Two kernels in one command buffer: `aggregate`,
    /// then `reduce_partials`.
    pub fn aggregate(&self, plan: &Plan, regions: &[&dyn GpuBuffer]) -> Result<(Vec<i128>, Timing)> {
        if regions.len() > query::MAX_REGIONS {
            return Err(format!("{} regions, more than {}", regions.len(), query::MAX_REGIONS));
        }
        let mut words = self.shared(plan.words.len() * 4)?;
        words.as_mut_slice::<u32>()[..plan.words.len()].copy_from_slice(&plan.words);
        let mut partials = self.shared(plan.workgroups as usize * plan.slots * 8)?;
        let mut results = self.shared(query::result_words(plan.slots) * 4)?;
        results.as_mut_slice::<u32>().fill(0);
        let mut reads: Vec<&dyn GpuBuffer> = vec![&words];
        reads.extend_from_slice(regions);
        let mut args = vec![Arg::Read(0), Arg::Write(0), Arg::Write(1)];
        // a region the plan does not name gets the plan, which it never reads through it
        args.extend((0..query::MAX_REGIONS).map(|r| Arg::Read(if r < regions.len() { r + 1 } else { 0 })));
        let steps = [
            Step {
                kernel: "aggregate",
                args,
                grid: Grid {
                    threadgroups: plan.workgroups as usize,
                    threads: query::THREADS as usize,
                },
            },
            Step {
                kernel: "reduce_partials",
                args: vec![
                    Arg::Write(0),
                    Arg::Write(1),
                    Arg::u32(plan.slots as u32),
                    Arg::u32(plan.workgroups),
                ],
                grid: Grid {
                    threadgroups: plan.slots.div_ceil(query::THREADS as usize),
                    threads: query::THREADS as usize,
                },
            },
        ];
        let timing = self.run(&steps, &reads, &mut [&mut partials, &mut results], &[])?;
        Ok((query::read_results(results.as_slice::<u32>(), plan.slots)?, timing))
    }
}

/// The bytes of `values`, as [`Arg::Bytes`] takes them.
pub fn bytes_of<T: Plain>(values: &[T]) -> &[u8] {
    // SAFETY: `T` is a plain number or a `#[repr(C)]` struct of `u32`s, with no padding, so every byte of `values` is
    // initialized; the slice covers exactly its bytes, for as long as `values` is borrowed.
    unsafe { std::slice::from_raw_parts(values.as_ptr().cast::<u8>(), std::mem::size_of_val(values)) }
}
