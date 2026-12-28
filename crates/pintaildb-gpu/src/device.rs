//! The process's GPU, for the engine: whichever backend this platform has, opened once, behind one lock.
//!
//! [`Gpu::get`] opens Metal's default device on macOS; elsewhere the first Vulkan device that shares the CPU's memory
//! and has 64-bit integers, an integrated GPU before Mesa's lavapipe (a discrete GPU is never chosen: it would read
//! the CPU's memory over PCIe, `docs/GPU_DESIGN.md` §12.1). `PINTAILDB_GPU_DEVICE` names a Vulkan device by its index
//! instead, discrete or not, for tests.
//!
//! A [`Region`] is memory the driver allocated and the CPU and GPU share: the engine writes a batch of rows into it and
//! the GPU reads them where they are. A region is kept and filled again batch after batch, so the GPU maps its pages
//! once (G1 found that every new buffer costs the GPU's first read again, §12.2).

use std::sync::{Mutex, OnceLock};

use crate::query::{self, Plan};

#[cfg(target_os = "macos")]
use crate::metal as backend;
#[cfg(not(target_os = "macos"))]
use crate::vulkan as backend;

pub type Result<T> = std::result::Result<T, String>;

/// The GPU and its name.
pub struct Gpu {
    device: Mutex<backend::Device>,
    name: String,
    /// see [`Gpu::is_apple_silicon`]
    apple_silicon: bool,
    /// what runs generated kernels over storage blocks
    scanner: crate::scanner::Scanner,
}

/// Memory the CPU writes rows into and the GPU reads.
pub struct Region {
    buffer: backend::Shared,
}

impl Region {
    /// Its bytes as 64-bit integers.
    pub fn i64s(&self) -> &[i64] {
        self.buffer.as_slice::<i64>()
    }

    /// Its bytes as 32-bit integers.
    pub fn i32s(&self) -> &[i32] {
        self.buffer.as_slice::<i32>()
    }

    /// Its bytes as 64-bit integers, to write.
    pub fn i64s_mut(&mut self) -> &mut [i64] {
        self.buffer.as_mut_slice::<i64>()
    }

    /// Its bytes as 32-bit integers, to write.
    pub fn i32s_mut(&mut self) -> &mut [i32] {
        self.buffer.as_mut_slice::<i32>()
    }
}

impl Gpu {
    /// The process's GPU, opened the first time it is asked for; `None` where there is none to use (or opening it
    /// failed: the reason is in [`Gpu::open_error`]).
    pub fn get() -> Option<&'static Gpu> {
        opened().as_ref().ok()
    }

    /// The GPU, if [`Self::get`] has opened it already: opening takes tens of milliseconds.
    pub fn opened() -> Option<&'static Gpu> {
        GPU.get()?.as_ref().ok()
    }

    /// Why there is no GPU to use, if there is none.
    pub fn open_error() -> Option<&'static str> {
        opened().as_ref().err().map(String::as_str)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether it is the GPU of an Apple chip, M1 or later, as Metal tells it: not that of an Intel Mac or a virtual one.
    pub fn is_apple_silicon(&self) -> bool {
        self.apple_silicon
    }

    /// What runs generated kernels over storage blocks ([`crate::scan`]).
    pub fn scanner(&self) -> &crate::scanner::Scanner {
        &self.scanner
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, backend::Device> {
        self.device.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A region of `bytes` bytes.
    pub fn region(&self, bytes: usize) -> Result<Region> {
        Ok(Region {
            buffer: self.lock().shared(bytes)?,
        })
    }

    /// Runs `plan` on `regions` (its columns name them by their place) and returns its sums, group by group.
    pub fn aggregate(&self, plan: &Plan, regions: &[&Region]) -> Result<Vec<i128>> {
        let buffers: Vec<&dyn backend::GpuBuffer> =
            regions.iter().map(|r| &r.buffer as &dyn backend::GpuBuffer).collect();
        if buffers.len() > query::MAX_REGIONS {
            return Err(format!("{} regions", buffers.len()));
        }
        // Vulkan's takes `&mut self`, Metal's `&self`
        #[cfg_attr(target_os = "macos", allow(unused_mut))]
        let mut device = self.lock();
        device.aggregate(plan, &buffers).map(|(sums, _)| sums)
    }
}

static GPU: OnceLock<Result<Gpu>> = OnceLock::new();

fn opened() -> &'static Result<Gpu> {
    GPU.get_or_init(open)
}

#[cfg(target_os = "macos")]
fn open() -> Result<Gpu> {
    let device = backend::Device::open()?;
    let info = device.info();
    if !info.unified_memory {
        return Err(format!("{} does not share the CPU's memory", info.name));
    }
    Ok(Gpu {
        name: info.name,
        apple_silicon: info.apple_family > 0,
        scanner: device.scanner(),
        device: Mutex::new(device),
    })
}

#[cfg(not(target_os = "macos"))]
fn open() -> Result<Gpu> {
    let devices = backend::devices();
    let chosen = match std::env::var("PINTAILDB_GPU_DEVICE") {
        Ok(index) => {
            let index: usize = index.parse().map_err(|_| format!("PINTAILDB_GPU_DEVICE={index}"))?;
            devices.iter().find(|d| d.index == index)
        }
        Err(_) => ["integrated GPU", "CPU"].iter().find_map(|kind| {
            devices
                .iter()
                .find(|d| d.device_type == *kind && d.shared_memory && d.int64)
        }),
    };
    let info = chosen.ok_or("no Vulkan device that shares the CPU's memory and has 64-bit integers")?;
    let device = backend::Device::open(info.index)?;
    Ok(Gpu {
        name: info.name.clone(),
        apple_silicon: false,
        scanner: device.scanner()?,
        device: Mutex::new(device),
    })
}
