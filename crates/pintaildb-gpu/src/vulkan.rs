//! Vulkan compute on Linux and Windows, for GPUs that share memory with the CPU (Intel and AMD integrated GPUs); it
//! also runs on lavapipe (Mesa's Vulkan on the CPU) and on discrete GPUs, which are not its target.
//!
//! As in [`crate::metal`], two kinds of buffer:
//! - [`Wrapped`]: memory the process already has, imported with `VK_EXT_external_memory_host` and borrowed for as long
//!   as the GPU may read it. Nothing is copied.
//! - [`Shared`]: host-visible memory the driver allocates, which kernels write and the CPU reads back.
//!
//! [`Device::run`] submits one command buffer and waits on its fence. It borrows the buffers, those kernels only read
//! shared and those they write exclusively, so the CPU cannot write what the GPU reads, or read what it writes, while
//! kernels run. Kernels are WGSL compiled to SPIR-V by `build.rs`; a step's four `u32` parameters go in a buffer at
//! binding 0 (no push constants), its buffers at bindings 1-7.
//!
//! `libvulkan` is opened when a device is first asked for: a machine without it has no Vulkan devices, and that is
//! not an error of the build.

use std::collections::HashMap;
use std::ffi::c_void;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use ash::vk;

use crate::PAGE;
use crate::query::{self, Plan};

pub type Result<T> = std::result::Result<T, String>;

macro_rules! kernel {
    ($name:literal) => {
        (
            $name,
            include_bytes!(concat!(env!("OUT_DIR"), "/", $name, ".spv")).as_slice(),
        )
    };
}

/// The kernels `build.rs` compiled, by name.
const KERNELS: &[(&str, &[u8])] = &[
    kernel!("empty"),
    kernel!("sum_i32"),
    kernel!("group_local"),
    kernel!("group_merge"),
    kernel!("clear_u32"),
    kernel!("group_global"),
    kernel!("sum_bitpacked"),
    kernel!("aggregate"),
    kernel!("reduce_partials"),
];

/// Kernels that use 64-bit integers: made only on a device with `shaderInt64`.
const INT64_KERNELS: &[&str] = &["aggregate", "reduce_partials"];

/// Bindings of every kernel: the parameters, then up to seven buffers.
const BINDINGS: u32 = 8;
/// The bytes between steps' parameters in the parameter buffer (at least every driver's storage offset alignment).
const PARAMS_SLOT: u64 = 256;
/// The most steps of one command buffer.
const MAX_STEPS: usize = 16;

pub(crate) fn failed(what: &'static str) -> impl Fn(vk::Result) -> String {
    move |e| format!("{what}: {e}")
}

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
    // `#[repr(C)]` of `u64`s, `i64`s and an even number of `u32`s
    impl Sealed for crate::scan::Tile {}
}

/// What a device is.
#[derive(Debug, Clone)]
pub struct Info {
    /// its place among the instance's physical devices, which [`Device::open`] takes
    pub index: usize,
    pub name: String,
    pub driver: String,
    pub device_type: String,
    /// whether it shares the CPU's memory (an integrated GPU, or the CPU itself)
    pub shared_memory: bool,
    /// whether it can import memory the process has (`VK_EXT_external_memory_host`), and the alignment it asks
    pub host_import: Option<u64>,
    pub max_storage_buffer_range: u64,
    pub max_shared_memory: u32,
    /// nanoseconds per timestamp tick, where its compute queue has timestamps
    pub timestamp_period: Option<f32>,
    /// whether its kernels can use 64-bit integers (`shaderInt64`), which `aggregate` needs
    pub int64: bool,
    /// how many storage buffers a kernel can have and choose among as it runs, or 0 where it can't choose
    pub buffer_arrays: u32,
}

/// How long the kernels took: from submission to the fence as the CPU saw it, and on the GPU where it says.
#[derive(Debug, Clone, Copy, Default)]
pub struct Timing {
    pub wall: Duration,
    pub gpu: Option<Duration>,
}

/// The loaded library and the process's one instance ([`instance`]).
struct Instance {
    _entry: ash::Entry,
    instance: ash::Instance,
}

impl Instance {
    #[cfg_attr(target_family = "wasm", allow(unreachable_code, unused_variables))]
    fn new() -> Result<Self> {
        #[cfg(target_family = "wasm")]
        let entry: ash::Entry = return Err("no Vulkan in a WASM build".to_string());
        #[cfg(not(target_family = "wasm"))]
        // SAFETY: loads the system's Vulkan loader, whose functions ash then calls as the Vulkan ABI says.
        let entry = unsafe { ash::Entry::load() }.map_err(|e| format!("no Vulkan: {e}"))?;
        let app = vk::ApplicationInfo::default()
            .application_name(c"pintaildb-gpu")
            .api_version(vk::API_VERSION_1_2);
        let info = vk::InstanceCreateInfo::default().application_info(&app);
        // SAFETY: a valid create info whose pointers live across the call; the instance lives as long as the process
        // ([`instance`]), so it outlives every device made from it.
        let instance = unsafe { entry.create_instance(&info, None) }.map_err(failed("vkCreateInstance"))?;
        Ok(Self {
            _entry: entry,
            instance,
        })
    }

    fn physical_devices(&self) -> Result<Vec<vk::PhysicalDevice>> {
        // SAFETY: a live instance.
        unsafe { self.instance.enumerate_physical_devices() }.map_err(failed("vkEnumeratePhysicalDevices"))
    }

    fn info(&self, index: usize, physical: vk::PhysicalDevice) -> Info {
        let mut driver = vk::PhysicalDeviceDriverProperties::default();
        let mut host = vk::PhysicalDeviceExternalMemoryHostPropertiesEXT::default();
        let has_host = self.has_extension(physical, vk::EXT_EXTERNAL_MEMORY_HOST_NAME);
        let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut driver);
        if has_host {
            properties = properties.push_next(&mut host);
        }
        // SAFETY: a physical device of this instance, and a chain of structures that live across the call, the host
        // one only where the device has the extension.
        unsafe { self.instance.get_physical_device_properties2(physical, &mut properties) };
        let p = properties.properties;
        // SAFETY: as above.
        let features = unsafe { self.instance.get_physical_device_features(physical) };
        let timestamps = self.compute_family(physical).is_some_and(|(_, bits)| bits > 0);
        let text =
            |s: std::result::Result<&std::ffi::CStr, _>| s.map_or(String::new(), |s| s.to_string_lossy().into_owned());
        Info {
            index,
            name: text(p.device_name_as_c_str()),
            driver: format!(
                "{} {}",
                text(driver.driver_name_as_c_str()),
                text(driver.driver_info_as_c_str())
            ),
            device_type: match p.device_type {
                vk::PhysicalDeviceType::INTEGRATED_GPU => "integrated GPU",
                vk::PhysicalDeviceType::DISCRETE_GPU => "discrete GPU",
                vk::PhysicalDeviceType::VIRTUAL_GPU => "virtual GPU",
                vk::PhysicalDeviceType::CPU => "CPU",
                _ => "other",
            }
            .to_string(),
            shared_memory: matches!(
                p.device_type,
                vk::PhysicalDeviceType::INTEGRATED_GPU | vk::PhysicalDeviceType::CPU
            ),
            host_import: has_host.then_some(host.min_imported_host_pointer_alignment),
            max_storage_buffer_range: u64::from(p.limits.max_storage_buffer_range),
            max_shared_memory: p.limits.max_compute_shared_memory_size,
            timestamp_period: timestamps.then_some(p.limits.timestamp_period),
            int64: features.shader_int64 == vk::TRUE,
            buffer_arrays: if features.shader_storage_buffer_array_dynamic_indexing == vk::TRUE {
                let limits = p.limits;
                limits
                    .max_per_stage_descriptor_storage_buffers
                    .min(limits.max_descriptor_set_storage_buffers)
                    .min(limits.max_per_stage_resources)
            } else {
                0
            },
        }
    }

    fn has_extension(&self, physical: vk::PhysicalDevice, name: &std::ffi::CStr) -> bool {
        // SAFETY: a physical device of this instance.
        let extensions = unsafe { self.instance.enumerate_device_extension_properties(physical) }.unwrap_or_default();
        extensions.iter().any(|e| e.extension_name_as_c_str() == Ok(name))
    }

    /// The first queue family that computes, and its timestamp bits.
    fn compute_family(&self, physical: vk::PhysicalDevice) -> Option<(u32, u32)> {
        // SAFETY: a physical device of this instance.
        let families = unsafe { self.instance.get_physical_device_queue_family_properties(physical) };
        families
            .iter()
            .position(|f| f.queue_flags.contains(vk::QueueFlags::COMPUTE))
            .map(|i| (i as u32, families[i].timestamp_valid_bits))
    }
}

/// The process's one instance and its physical devices, made the first time they are asked for and kept until the
/// process ends, so that an index of [`devices`] is the same device for [`Device::open`] (a new instance can list
/// devices otherwise: on the box, a third instance found fewer of them). `None` where the machine has no Vulkan.
fn instance() -> Option<&'static (Instance, Vec<vk::PhysicalDevice>)> {
    static INSTANCE: OnceLock<Option<(Instance, Vec<vk::PhysicalDevice>)>> = OnceLock::new();
    INSTANCE
        .get_or_init(|| {
            let instance = Instance::new().ok()?;
            let physical = instance.physical_devices().ok()?;
            Some((instance, physical))
        })
        .as_ref()
}

/// The Vulkan devices of the machine, or none where it has no Vulkan.
pub fn devices() -> Vec<Info> {
    let Some((instance, physical)) = instance() else {
        return Vec::new();
    };
    physical.iter().enumerate().map(|(i, &p)| instance.info(i, p)).collect()
}

/// A logical device and what buffers need to be freed.
pub(crate) struct Inner {
    pub(crate) info: Info,
    pub(crate) device: ash::Device,
    /// its compute queue, which one thread at a time may submit to
    pub(crate) queue: Mutex<vk::Queue>,
    pub(crate) queue_family: u32,
    host: Option<ash::ext::external_memory_host::Device>,
    memory: vk::PhysicalDeviceMemoryProperties,
}

impl Drop for Inner {
    fn drop(&mut self) {
        // SAFETY: the last owner of the device: every buffer, pipeline and pool holds `Arc<Inner>` or belongs to
        // `Device`, which destroyed them; nothing is in flight, as every submission was waited on.
        unsafe { self.device.destroy_device(None) };
    }
}

impl Inner {
    /// Waits until the submission that signals `fence` is done. An error means that the device is lost: either way nothing
    /// of the submission runs any more, and what it uses may be freed or written.
    pub(crate) fn wait_for(&self, fence: vk::Fence) -> Result<()> {
        loop {
            // SAFETY: a fence of this device, which its owner destroys only after it waited here.
            match unsafe { self.device.wait_for_fences(&[fence], true, u64::MAX) } {
                Ok(()) => return Ok(()),
                Err(e @ vk::Result::ERROR_DEVICE_LOST) => return Err(format!("vkWaitForFences: {e}")),
                // too little memory to wait, say: the GPU may still run, so ask again
                Err(_) => std::thread::sleep(Duration::from_millis(1)),
            }
        }
    }

    /// A memory type of `bits` with all of `want`, preferring those that also have `prefer`.
    fn memory_type(&self, bits: u32, want: vk::MemoryPropertyFlags, prefer: vk::MemoryPropertyFlags) -> Option<u32> {
        let types = &self.memory.memory_types[..self.memory.memory_type_count as usize];
        let fits =
            |i: usize, flags: vk::MemoryPropertyFlags| bits & (1 << i) != 0 && types[i].property_flags.contains(flags);
        (0..types.len())
            .find(|&i| fits(i, want | prefer))
            .or_else(|| (0..types.len()).find(|&i| fits(i, want)))
            .map(|i| i as u32)
    }

    pub(crate) fn queue(&self) -> std::sync::MutexGuard<'_, vk::Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn buffer(&self, bytes: usize, imported: bool) -> Result<vk::Buffer> {
        if bytes as u64 > self.info.max_storage_buffer_range {
            return Err(format!(
                "{bytes} bytes is more than the device's largest storage buffer ({})",
                self.info.max_storage_buffer_range
            ));
        }
        let mut external = vk::ExternalMemoryBufferCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::HOST_ALLOCATION_EXT);
        let mut create = vk::BufferCreateInfo::default()
            .size(bytes.max(4) as u64)
            .usage(vk::BufferUsageFlags::STORAGE_BUFFER)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        if imported {
            create = create.push_next(&mut external);
        }
        // SAFETY: a create info whose pointers live across the call; the caller binds memory to the buffer or destroys it.
        unsafe { self.device.create_buffer(&create, None) }.map_err(failed("vkCreateBuffer"))
    }

    /// `bytes` bytes of host-visible memory the driver allocates, zeroed, shared by CPU and GPU.
    pub(crate) fn shared(self: &Arc<Self>, bytes: usize) -> Result<Shared> {
        let d = &self.device;
        let buffer = self.buffer(bytes, false)?;
        // SAFETY: the buffer just made.
        let needs = unsafe { d.get_buffer_memory_requirements(buffer) };
        let host = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let Some(kind) = self.memory_type(needs.memory_type_bits, host, vk::MemoryPropertyFlags::HOST_CACHED) else {
            // SAFETY: the buffer just made, never used.
            unsafe { d.destroy_buffer(buffer, None) };
            return Err("no host-visible memory for a buffer".into());
        };
        let allocate = vk::MemoryAllocateInfo::default()
            .allocation_size(needs.size)
            .memory_type_index(kind);
        // SAFETY: an allocate info of a memory type of this device.
        let memory = match unsafe { d.allocate_memory(&allocate, None) } {
            Ok(memory) => memory,
            Err(e) => {
                // SAFETY: as above.
                unsafe { d.destroy_buffer(buffer, None) };
                return Err(format!("vkAllocateMemory of {bytes} bytes: {e}"));
            }
        };
        let owned = Buffer {
            inner: Arc::clone(self),
            buffer,
            memory,
        };
        // SAFETY: memory of the buffer's requirements, bound once at offset 0, before any use.
        unsafe { d.bind_buffer_memory(buffer, memory, 0) }.map_err(failed("vkBindBufferMemory"))?;
        // SAFETY: host-visible memory of this device, mapped whole once; it stays mapped until `free_memory` unmaps it.
        let mapped = unsafe { d.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()) }
            .map_err(failed("vkMapMemory"))?
            .cast::<u8>();
        let mut shared = Shared {
            buffer: owned,
            mapped,
            bytes,
        };
        shared.as_mut_slice::<u8>().fill(0);
        Ok(shared)
    }

    /// The `bytes` bytes at `start` as a buffer, without a copy. They have to be whole pages ([`PAGE`], or what the driver
    /// asks for).
    ///
    /// # Safety
    /// The memory stays allocated for as long as the buffer lives, and while the GPU reads it nothing writes what it reads.
    pub(crate) unsafe fn import(self: &Arc<Self>, start: *const u8, bytes: usize) -> Result<Buffer> {
        let host = self
            .host
            .as_ref()
            .ok_or("the device cannot import memory the process has")?;
        let alignment = self.info.host_import.unwrap_or(PAGE as u64).max(PAGE as u64) as usize;
        if bytes == 0 || !start.addr().is_multiple_of(alignment) || !bytes.is_multiple_of(alignment) {
            return Err(format!(
                "{bytes} bytes at {start:p} are not whole pages of {alignment} bytes"
            ));
        }
        let pointer = start.cast::<c_void>().cast_mut();
        let kind = vk::ExternalMemoryHandleTypeFlags::HOST_ALLOCATION_EXT;
        let mut properties = vk::MemoryHostPointerPropertiesEXT::default();
        // SAFETY: the extension's function of this device, called with a pointer to `bytes` bytes of this process
        // and a properties structure that lives across the call.
        unsafe { (host.fp().get_memory_host_pointer_properties_ext)(host.device(), kind, pointer, &mut properties) }
            .result()
            .map_err(failed("vkGetMemoryHostPointerPropertiesEXT"))?;
        let d = &self.device;
        let buffer = self.buffer(bytes, true)?;
        // SAFETY: the buffer just made.
        let needs = unsafe { d.get_buffer_memory_requirements(buffer) };
        let bits = needs.memory_type_bits & properties.memory_type_bits;
        let Some(type_index) = self.memory_type(
            bits,
            vk::MemoryPropertyFlags::empty(),
            vk::MemoryPropertyFlags::HOST_COHERENT,
        ) else {
            // SAFETY: the buffer just made, never used.
            unsafe { d.destroy_buffer(buffer, None) };
            return Err("no memory type can import this memory".into());
        };
        let mut import = vk::ImportMemoryHostPointerInfoEXT::default()
            .handle_type(kind)
            .host_pointer(pointer);
        let allocate = vk::MemoryAllocateInfo::default()
            .allocation_size(bytes as u64)
            .memory_type_index(type_index)
            .push_next(&mut import);
        // SAFETY: imports the `bytes` bytes at `pointer`, aligned and whole pages as the extension asks, which by the caller
        // stay allocated until `free_memory` (`Drop for Buffer`) lets go of them.
        let memory = match unsafe { d.allocate_memory(&allocate, None) } {
            Ok(memory) => memory,
            Err(e) => {
                // SAFETY: as above.
                unsafe { d.destroy_buffer(buffer, None) };
                return Err(format!("importing {bytes} bytes: {e}"));
            }
        };
        let owned = Buffer {
            inner: Arc::clone(self),
            buffer,
            memory,
        };
        // SAFETY: memory of the buffer's size, bound once at offset 0, before any use.
        unsafe { d.bind_buffer_memory(buffer, memory, 0) }.map_err(failed("vkBindBufferMemory"))?;
        Ok(owned)
    }
}

/// A buffer and its memory.
pub(crate) struct Buffer {
    inner: Arc<Inner>,
    pub(crate) buffer: vk::Buffer,
    memory: vk::DeviceMemory,
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // SAFETY: buffer and memory of this device, used only in submissions that were waited on.
        unsafe {
            self.inner.device.destroy_buffer(self.buffer, None);
            self.inner.device.free_memory(self.memory, None);
        }
    }
}

/// A buffer a kernel can be given.
pub trait GpuBuffer {
    fn vk_buffer(&self) -> vk::Buffer;
}

/// Memory of the process, imported for the GPU to read (`VK_EXT_external_memory_host`).
pub struct Wrapped<'a> {
    buffer: Buffer,
    _data: PhantomData<&'a [u8]>,
}

impl GpuBuffer for Wrapped<'_> {
    fn vk_buffer(&self) -> vk::Buffer {
        self.buffer.buffer
    }
}

/// Host-visible memory the driver allocated, mapped for as long as it lives.
pub struct Shared {
    buffer: Buffer,
    mapped: *mut u8,
    bytes: usize,
}

// SAFETY: `mapped` points into memory the driver mapped for this buffer, which lives as long as `self.buffer` and
// belongs to no thread; Vulkan objects may be used from any thread as long as uses are externally synchronized,
// which `&self`/`&mut self` do here (and `Device::run` borrows the buffers it gives the GPU, exclusively those it
// writes, until it has waited for them).
unsafe impl Send for Shared {}

// SAFETY: as above, and through `&self` its contents can only be read. What is shared while the GPU writes it (a
// `batch::GroupTable`) gives out nothing to read until the GPU is done.
unsafe impl Sync for Shared {}

impl GpuBuffer for Shared {
    fn vk_buffer(&self) -> vk::Buffer {
        self.buffer.buffer
    }
}

impl Shared {
    /// Its bytes.
    #[allow(clippy::len_without_is_empty, reason = "a buffer is never empty")]
    pub fn len(&self) -> usize {
        self.bytes
    }

    /// Its bytes as values of `T`.
    pub fn as_slice<T: Plain>(&self) -> &[T] {
        // SAFETY: `mapped` is the start of the buffer's `bytes` bytes, mapped (host-coherent) while `self` lives and
        // aligned to the device's map alignment (at least 64 bytes); `T` is a plain number, valid for any bits. The GPU
        // writes it only in `Device::run`, which borrows it exclusively and waits, or in a batch of `vulkan_scan`, whose
        // `Pending` has it and reads it only once the GPU is done: so nothing writes it meanwhile.
        unsafe { std::slice::from_raw_parts(self.mapped.cast::<T>(), self.bytes / size_of::<T>()) }
    }

    /// Its bytes as values of `T`, to write.
    pub fn as_mut_slice<T: Plain>(&mut self) -> &mut [T] {
        // SAFETY: as for `as_slice`; `&mut self` keeps the GPU and every other borrow away from it meanwhile.
        unsafe { std::slice::from_raw_parts_mut(self.mapped.cast::<T>(), self.bytes / size_of::<T>()) }
    }
}

/// An argument of a kernel, at binding 1, 2, ... by its place in [`Step::args`].
#[derive(Debug, Clone, Copy)]
pub enum Arg {
    /// buffer `i` of the `reads` of [`Device::run`], which kernels only read
    Read(usize),
    /// buffer `i` of its `writes`, which kernels write (and later steps may read)
    Write(usize),
}

/// One dispatch of a command buffer: `workgroups` of the kernel's fixed size (256 invocations; 32 for `empty`).
#[derive(Debug, Clone)]
pub struct Step {
    pub kernel: &'static str,
    pub args: Vec<Arg>,
    pub params: [u32; 4],
    pub workgroups: u32,
}

/// A Vulkan device, its compute queue and its kernels.
pub struct Device {
    set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    pipelines: HashMap<&'static str, vk::Pipeline>,
    descriptor_pool: vk::DescriptorPool,
    command_pool: vk::CommandPool,
    commands: vk::CommandBuffer,
    fence: vk::Fence,
    queries: Option<vk::QueryPool>,
    params: Option<Shared>,
    // dropped last: the objects above are destroyed in `Drop` first
    inner: Arc<Inner>,
}

impl Device {
    /// Physical device `index` of [`devices`], with the kernels made.
    pub fn open(index: usize) -> Result<Self> {
        let (instance, physical) = instance().ok_or("no Vulkan")?;
        let physical = *physical.get(index).ok_or_else(|| format!("no Vulkan device {index}"))?;
        let info = instance.info(index, physical);
        let (family, _) = instance.compute_family(physical).ok_or("no compute queue")?;
        let priorities = [1.0f32];
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&priorities)];
        let extensions = [vk::EXT_EXTERNAL_MEMORY_HOST_NAME.as_ptr()];
        let features = vk::PhysicalDeviceFeatures::default()
            .shader_int64(info.int64)
            .shader_storage_buffer_array_dynamic_indexing(info.buffer_arrays > 0);
        let mut create = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queues)
            .enabled_features(&features);
        if info.host_import.is_some() {
            create = create.enabled_extension_names(&extensions);
        }
        // SAFETY: a physical device of `instance`, and a create info whose pointers live across the call; the device
        // is destroyed by `Inner`'s `Drop`; the instance lives as long as the process.
        let device =
            unsafe { instance.instance.create_device(physical, &create, None) }.map_err(failed("vkCreateDevice"))?;
        let host = info
            .host_import
            .map(|_| ash::ext::external_memory_host::Device::new(&instance.instance, &device));
        // SAFETY: as above.
        let memory = unsafe { instance.instance.get_physical_device_memory_properties(physical) };
        // SAFETY: the device made above, which has this queue family with one queue.
        let queue = unsafe { device.get_device_queue(family, 0) };
        let inner = Arc::new(Inner {
            info,
            device,
            queue: Mutex::new(queue),
            queue_family: family,
            host,
            memory,
        });
        let (d, info) = (&inner.device, &inner.info);
        let bindings: Vec<_> = (0..BINDINGS)
            .map(|b| {
                vk::DescriptorSetLayoutBinding::default()
                    .binding(b)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE)
            })
            .collect();
        // SAFETY: a call on the live device with a create info whose pointers live across it; this and every object
        // made below ("as above") is destroyed in `Drop for Device`, before the device.
        let set_layout = unsafe {
            d.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings), None)
        }
        .map_err(failed("vkCreateDescriptorSetLayout"))?;
        let set_layouts = [set_layout];
        // SAFETY: as above.
        let pipeline_layout = unsafe {
            d.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts), None)
        }
        .map_err(failed("vkCreatePipelineLayout"))?;
        let mut pipelines = HashMap::new();
        for &(name, spv) in KERNELS {
            if INT64_KERNELS.contains(&name) && !info.int64 {
                continue;
            }
            let words = ash::util::read_spv(&mut std::io::Cursor::new(spv)).map_err(|e| format!("{name}: {e}"))?;
            // SAFETY: as above; `words` is SPIR-V that naga wrote and validated.
            let module = unsafe { d.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None) }
                .map_err(failed("vkCreateShaderModule"))?;
            let stage = vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::COMPUTE)
                .module(module)
                .name(c"main");
            let create = [vk::ComputePipelineCreateInfo::default()
                .stage(stage)
                .layout(pipeline_layout)];
            // SAFETY: as above.
            let made = unsafe { d.create_compute_pipelines(vk::PipelineCache::null(), &create, None) };
            // SAFETY: the module is no longer needed once the pipeline is made (or not).
            unsafe { d.destroy_shader_module(module, None) };
            let pipeline = made.map_err(|(_, e)| format!("kernel {name}: {e}"))?[0];
            pipelines.insert(name, pipeline);
        }
        let sizes = [vk::DescriptorPoolSize::default()
            .ty(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(BINDINGS * MAX_STEPS as u32)];
        // SAFETY: as above.
        let descriptor_pool = unsafe {
            d.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(MAX_STEPS as u32)
                    .pool_sizes(&sizes),
                None,
            )
        }
        .map_err(failed("vkCreateDescriptorPool"))?;
        // SAFETY: as above.
        let command_pool = unsafe {
            d.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )
        }
        .map_err(failed("vkCreateCommandPool"))?;
        // SAFETY: as above.
        let commands = unsafe {
            d.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(command_pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )
        }
        .map_err(failed("vkAllocateCommandBuffers"))?[0];
        // SAFETY: as above.
        let fence =
            unsafe { d.create_fence(&vk::FenceCreateInfo::default(), None) }.map_err(failed("vkCreateFence"))?;
        let queries = match info.timestamp_period {
            // SAFETY: as above.
            Some(_) => Some(
                unsafe {
                    d.create_query_pool(
                        &vk::QueryPoolCreateInfo::default()
                            .query_type(vk::QueryType::TIMESTAMP)
                            .query_count(2),
                        None,
                    )
                }
                .map_err(failed("vkCreateQueryPool"))?,
            ),
            None => None,
        };
        let mut device = Self {
            set_layout,
            pipeline_layout,
            pipelines,
            descriptor_pool,
            command_pool,
            commands,
            fence,
            queries,
            params: None,
            inner,
        };
        device.params = Some(device.shared(PARAMS_SLOT as usize * MAX_STEPS)?);
        Ok(device)
    }

    pub fn info(&self) -> &Info {
        &self.inner.info
    }

    /// `bytes` bytes of host-visible memory the driver allocates, zeroed, shared by CPU and GPU.
    pub fn shared(&self, bytes: usize) -> Result<Shared> {
        self.inner.shared(bytes)
    }

    /// What runs generated kernels on this device.
    pub(crate) fn scanner(&self) -> Result<crate::vulkan_scan::Scanner> {
        crate::vulkan_scan::Scanner::new(Arc::clone(&self.inner))
    }

    /// `data` for the GPU to read, without a copy: imported with `VK_EXT_external_memory_host`. It has to start on a
    /// page and cover whole pages ([`PAGE`], a multiple of the drivers' import alignment).
    pub fn wrap<'a, T: Plain>(&self, data: &'a [T]) -> Result<Wrapped<'a>> {
        // SAFETY: `Wrapped` holds the borrow of `data` for as long as it lives, and frees the import when it is dropped, so
        // the memory stays allocated and unwritten for as long as the GPU can reach it; it is used only in
        // `Device::run`, which waits until the GPU is done. Kernels only read buffers given as `Arg::Read`.
        let buffer = unsafe { self.inner.import(data.as_ptr().cast(), std::mem::size_of_val(data)) }?;
        Ok(Wrapped {
            buffer,
            _data: PhantomData,
        })
    }

    /// Runs `steps` in one command buffer, one after another, and waits for them. Their arguments name buffers of
    /// `reads`, which kernels only read, and of `writes`, which they write.
    pub fn run(&mut self, steps: &[Step], reads: &[&dyn GpuBuffer], writes: &mut [&mut Shared]) -> Result<Timing> {
        if steps.is_empty() || steps.len() > MAX_STEPS {
            return Err(format!("{} steps in one command buffer", steps.len()));
        }
        let params = self.params.as_mut().ok_or("no parameter buffer")?;
        for (i, step) in steps.iter().enumerate() {
            let at = i * PARAMS_SLOT as usize / 4;
            params.as_mut_slice::<u32>()[at..at + 4].copy_from_slice(&step.params);
        }
        let params = params.vk_buffer();
        let d = &self.inner.device;
        let mut buffers = Vec::with_capacity(steps.len());
        for step in steps {
            let mut of_step = Vec::with_capacity(4);
            for arg in &step.args {
                let buffer = match *arg {
                    Arg::Read(i) => reads.get(i).map(|b| b.vk_buffer()),
                    Arg::Write(i) => writes.get(i).map(|b| b.vk_buffer()),
                };
                of_step.push(buffer.ok_or_else(|| format!("kernel {}: no buffer for {arg:?}", step.kernel))?);
            }
            if of_step.len() > BINDINGS as usize - 1 {
                return Err(format!("kernel {}: more than {} buffers", step.kernel, BINDINGS - 1));
            }
            buffers.push(of_step);
        }
        // SAFETY: the pool's sets are not in use: the last submission was waited on.
        unsafe { d.reset_descriptor_pool(self.descriptor_pool, vk::DescriptorPoolResetFlags::empty()) }
            .map_err(failed("vkResetDescriptorPool"))?;
        let layouts = vec![self.set_layout; steps.len()];
        // SAFETY: the pool and layout of this device; the pool holds `MAX_STEPS` sets.
        let sets = unsafe {
            d.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(self.descriptor_pool)
                    .set_layouts(&layouts),
            )
        }
        .map_err(failed("vkAllocateDescriptorSets"))?;
        let infos: Vec<Vec<vk::DescriptorBufferInfo>> = buffers
            .iter()
            .enumerate()
            .map(|(i, of_step)| {
                (0..BINDINGS as usize)
                    .map(|b| match b {
                        0 => vk::DescriptorBufferInfo::default()
                            .buffer(params)
                            .offset(i as u64 * PARAMS_SLOT)
                            .range(16),
                        // a binding the kernel does not use still gets a buffer
                        _ => of_step.get(b - 1).map_or(
                            vk::DescriptorBufferInfo::default().buffer(params).offset(0).range(16),
                            |&buffer| {
                                vk::DescriptorBufferInfo::default()
                                    .buffer(buffer)
                                    .offset(0)
                                    .range(vk::WHOLE_SIZE)
                            },
                        ),
                    })
                    .collect()
            })
            .collect();
        let writes_info: Vec<vk::WriteDescriptorSet> = sets
            .iter()
            .zip(&infos)
            .flat_map(|(&set, infos)| {
                infos.iter().enumerate().map(move |(b, info)| {
                    vk::WriteDescriptorSet::default()
                        .dst_set(set)
                        .dst_binding(b as u32)
                        .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                        .buffer_info(std::slice::from_ref(info))
                })
            })
            .collect();
        // SAFETY: sets of this device, written with live buffers of this device.
        unsafe { d.update_descriptor_sets(&writes_info, &[]) };
        let between = [vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::SHADER_WRITE)
            .dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE)];
        let to_host = [vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::SHADER_WRITE)
            .dst_access_mask(vk::AccessFlags::HOST_READ)];
        // SAFETY: recording; the command buffer is not in use (the last submission was waited on); every object it
        // names is of this device and lives across the submission, which is waited on below.
        unsafe {
            d.begin_command_buffer(
                self.commands,
                &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )
            .map_err(failed("vkBeginCommandBuffer"))?;
            if let Some(queries) = self.queries {
                d.cmd_reset_query_pool(self.commands, queries, 0, 2);
                d.cmd_write_timestamp(self.commands, vk::PipelineStageFlags::TOP_OF_PIPE, queries, 0);
            }
            for (step, &set) in steps.iter().zip(&sets) {
                let pipeline = *self
                    .pipelines
                    .get(step.kernel)
                    .ok_or_else(|| format!("no kernel {}", step.kernel))?;
                d.cmd_bind_pipeline(self.commands, vk::PipelineBindPoint::COMPUTE, pipeline);
                d.cmd_bind_descriptor_sets(
                    self.commands,
                    vk::PipelineBindPoint::COMPUTE,
                    self.pipeline_layout,
                    0,
                    &[set],
                    &[],
                );
                d.cmd_dispatch(self.commands, step.workgroups.max(1), 1, 1);
                d.cmd_pipeline_barrier(
                    self.commands,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::DependencyFlags::empty(),
                    &between,
                    &[],
                    &[],
                );
            }
            d.cmd_pipeline_barrier(
                self.commands,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &to_host,
                &[],
                &[],
            );
            if let Some(queries) = self.queries {
                d.cmd_write_timestamp(self.commands, vk::PipelineStageFlags::BOTTOM_OF_PIPE, queries, 1);
            }
            d.end_command_buffer(self.commands)
                .map_err(failed("vkEndCommandBuffer"))?;
        }
        let commands = [self.commands];
        let submit = [vk::SubmitInfo::default().command_buffers(&commands)];
        let start = Instant::now();
        // SAFETY: the recorded command buffer, submitted once to this device's queue with an unsignalled fence, waited
        // on below before anything it uses can change.
        unsafe { d.queue_submit(*self.inner.queue(), &submit, self.fence) }.map_err(failed("vkQueueSubmit"))?;
        self.inner.wait_for(self.fence)?;
        // SAFETY: the submission that signals the fence is done.
        unsafe { d.reset_fences(&[self.fence]) }.map_err(failed("vkResetFences"))?;
        let wall = start.elapsed();
        let gpu = match (self.queries, self.inner.info.timestamp_period) {
            (Some(queries), Some(period)) => {
                let mut ticks = [0u64; 2];
                // SAFETY: both timestamps of the pool were written by the submission waited on above.
                unsafe {
                    d.get_query_pool_results(
                        queries,
                        0,
                        &mut ticks,
                        vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT,
                    )
                }
                .map_err(failed("vkGetQueryPoolResults"))?;
                Some(Duration::from_nanos(
                    (ticks[1].saturating_sub(ticks[0]) as f64 * f64::from(period)) as u64,
                ))
            }
            _ => None,
        };
        Ok(Timing { wall, gpu })
    }
}

impl Device {
    /// Runs a query's plan (`query.rs`) on `regions`, which its columns name by their place (at most
    /// [`query::MAX_REGIONS`]), and returns its sums, group by group. Two kernels in one command buffer: `aggregate`,
    /// then `reduce_partials`. An error on a device without 64-bit integers.
    pub fn aggregate(&mut self, plan: &Plan, regions: &[&dyn GpuBuffer]) -> Result<(Vec<i128>, Timing)> {
        if !self.info().int64 {
            return Err(format!("{} has no 64-bit integers in kernels", self.info().name));
        }
        if regions.len() > query::MAX_REGIONS {
            return Err(format!("{} regions, more than {}", regions.len(), query::MAX_REGIONS));
        }
        let mut words = self.shared(plan.words.len() * 4)?;
        words.as_mut_slice::<u32>()[..plan.words.len()].copy_from_slice(&plan.words);
        let mut partials = self.shared(plan.workgroups as usize * plan.slots * 8)?;
        let mut results = self.shared(query::result_words(plan.slots) * 4)?;
        let mut reads: Vec<&dyn GpuBuffer> = vec![&words];
        reads.extend_from_slice(regions);
        let mut args = vec![Arg::Read(0), Arg::Write(0), Arg::Write(1)];
        // a region the plan does not name gets the plan, which it never reads through it
        args.extend((0..query::MAX_REGIONS).map(|r| Arg::Read(if r < regions.len() { r + 1 } else { 0 })));
        let steps = [
            Step {
                kernel: "aggregate",
                args,
                params: [0; 4],
                workgroups: plan.workgroups,
            },
            Step {
                kernel: "reduce_partials",
                args: vec![Arg::Write(0), Arg::Write(1)],
                params: [plan.slots as u32, plan.workgroups, 0, 0],
                workgroups: plan.slots.div_ceil(query::THREADS as usize) as u32,
            },
        ];
        let timing = self.run(&steps, &reads, &mut [&mut partials, &mut results])?;
        Ok((query::read_results(results.as_slice::<u32>(), plan.slots)?, timing))
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.params = None;
        let d = &self.inner.device;
        // SAFETY: objects of this device, none in use: every submission was waited on.
        unsafe {
            let _ = d.device_wait_idle();
            if let Some(queries) = self.queries {
                d.destroy_query_pool(queries, None);
            }
            d.destroy_fence(self.fence, None);
            d.destroy_command_pool(self.command_pool, None);
            d.destroy_descriptor_pool(self.descriptor_pool, None);
            for &pipeline in self.pipelines.values() {
                d.destroy_pipeline(pipeline, None);
            }
            d.destroy_pipeline_layout(self.pipeline_layout, None);
            d.destroy_descriptor_set_layout(self.set_layout, None);
        }
    }
}
