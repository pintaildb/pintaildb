//! Step G1 of `docs/GPU_DESIGN.md`: whether a storage block that the engine's allocator gives out again, and that is
//! wrapped again, costs the GPU its first read again.
//!
//! On macOS the allocator (`pintaildb_common::alloc`) maps each storage block on its own and keeps up to 128 MiB of
//! freed mappings to give out again (marked reusable, the most recent 32 MiB kept as they are). G0 found that the GPU's
//! first read of memory new to it costs about 0.5 µs per 16 KiB page. If a kept mapping costs that again once wrapped
//! again, a wrapped buffer has to live as long as its block's mapping, not as long as the block.
//!
//! Each round takes the blocks from the allocator, fills them with bit-packed groups, wraps each, sums them on the
//! GPU twice (first run, second run) and frees them. "fresh" rounds hold the previous blocks while they allocate, so
//! the allocator maps new memory; "again" rounds free first, so it gives out the mappings it kept; "rewrap" rounds keep
//! the last round's blocks, allocated and filled, and only wrap them again.
//!
//! `cargo run --release -p pintaildb-gpu --example g1_rewrap [BLOCKS]` (default 400, 100 MiB: within what is kept).

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("g1_rewrap measures Metal over the macOS allocator's mappings");
}

#[cfg(target_os = "macos")]
#[global_allocator]
static ALLOCATOR: pintaildb_common::alloc::PintailAllocator = pintaildb_common::alloc::PintailAllocator;

#[cfg(target_os = "macos")]
fn main() {
    pintaildb_common::alloc::configure();
    if let Err(e) = rewrap::main() {
        eprintln!("g1_rewrap: {e}");
        std::process::exit(1);
    }
}

#[cfg(target_os = "macos")]
mod rewrap {
    use pintaildb_common::alloc::STORAGE_BLOCK_BYTES;
    use pintaildb_gpu::PAGE;
    use pintaildb_gpu::bitpack::{GroupRef, group_refs, segments};
    use pintaildb_gpu::metal::{Arg, Device, GpuBuffer, Grid, Result, Step, Timing};
    use std::collections::HashSet;
    use std::time::{Duration, Instant};

    /// The whole pages at the start of a block: what is wrapped, and what the segments fill.
    const WRAPPED: usize = STORAGE_BLOCK_BYTES / PAGE * PAGE;

    fn ms(d: Duration) -> String {
        format!("{:8.3} ms", d.as_secs_f64() * 1e3)
    }

    /// Blocks as the buffer manager's: each its own allocation of a storage block's size, filled with a segment.
    fn take_blocks(segments: &[(Vec<u8>, usize)]) -> Result<Vec<Vec<u8>>> {
        segments
            .iter()
            .map(|(segment, _)| {
                let mut block = vec![0u8; STORAGE_BLOCK_BYTES];
                block[..segment.len()].copy_from_slice(segment);
                if !block.as_ptr().addr().is_multiple_of(PAGE) {
                    return Err("a storage block is not a mapping of its own (not on a page)".into());
                }
                Ok(block)
            })
            .collect()
    }

    /// `sum_bitpacked` over the blocks, each wrapped on its own: the wrapping time and the first and second runs.
    fn wrap_and_sum(
        device: &Device,
        blocks: &[Vec<u8>],
        groups: &[GroupRef],
    ) -> Result<(Duration, Timing, Timing, i64)> {
        let t = Instant::now();
        let wrapped: Vec<_> = blocks
            .iter()
            .map(|b| device.wrap(&b[..WRAPPED]))
            .collect::<Result<_>>()?;
        let wrap = t.elapsed();
        let buffers: Vec<&dyn GpuBuffer> = wrapped.iter().map(|w| w as &dyn GpuBuffer).collect();
        let mut table = device.shared(buffers.len() * 8)?;
        for (slot, block) in table.as_mut_slice::<u64>().iter_mut().zip(&buffers) {
            *slot = block.gpu_address();
        }
        let mut refs = device.shared(std::mem::size_of_val(groups))?;
        refs.as_mut_slice::<GroupRef>().copy_from_slice(groups);
        let threadgroups = 1024;
        let mut partial = device.shared(threadgroups * 8)?;
        let step = Step {
            kernel: "sum_bitpacked",
            args: vec![Arg::Read(0), Arg::Read(1), Arg::Write(0), Arg::u32(groups.len() as u32)],
            grid: Grid {
                threadgroups,
                threads: 256,
            },
        };
        let first = device.run(
            std::slice::from_ref(&step),
            &[&table, &refs],
            &mut [&mut partial],
            &buffers,
        )?;
        let second = device.run(
            std::slice::from_ref(&step),
            &[&table, &refs],
            &mut [&mut partial],
            &buffers,
        )?;
        Ok((wrap, first, second, partial.as_slice::<i64>().iter().sum()))
    }

    pub fn main() -> Result<()> {
        let count: usize = std::env::args()
            .nth(1)
            .map_or(Ok(400), |a| a.parse())
            .map_err(|e| format!("{e}"))?;
        let device = Device::open()?;
        // 20-bit values: a segment of about 100k rows fills a block's wrapped pages
        let mut values = Vec::new();
        let mut segs = Vec::new();
        while segs.len() < count {
            let start = values.len() as i64;
            values.extend((start..start + 1_000_000).map(|i| ((i * 104_729 + 13) % 1_000_000) as i32));
            segs = segments(&values, WRAPPED);
        }
        segs.truncate(count);
        let mut groups = Vec::new();
        let mut expected = 0i64;
        let mut row = 0usize;
        for (block, (segment, rows)) in segs.iter().enumerate() {
            groups.extend(group_refs(segment, *rows, block as u32)?);
            expected += values[row..row + rows].iter().map(|&v| i64::from(v)).sum::<i64>();
            row += rows;
        }
        println!(
            "{} blocks of {} bytes ({:.0} MiB), {} wrapped each; {} by {}",
            count,
            STORAGE_BLOCK_BYTES,
            (count * STORAGE_BLOCK_BYTES) as f64 / (1 << 20) as f64,
            WRAPPED,
            device.info().name,
            std::env::consts::ARCH
        );
        println!(
            "{:<8} {:>14} {:>14} {:>14} {:>14}  blocks at addresses of the round before",
            "round", "allocate", "wrap", "first run", "second run"
        );
        let mut held: Option<Vec<Vec<u8>>> = None;
        let mut before: HashSet<usize> = HashSet::new();
        let rounds = [
            "fresh", "again", "rewrap", "again", "fresh", "rewrap", "again", "fresh", "rewrap", "again",
        ];
        for round in rounds {
            let t = Instant::now();
            let blocks = match round {
                "rewrap" => held.take().ok_or("no blocks to wrap again")?,
                "again" => {
                    // free the last round's blocks first: the allocator keeps their mappings for these
                    drop(held.take());
                    take_blocks(&segs)?
                }
                _ => take_blocks(&segs)?,
            };
            let allocate = t.elapsed();
            let addresses: HashSet<usize> = blocks.iter().map(|b| b.as_ptr().addr()).collect();
            let reused = addresses.intersection(&before).count();
            let (wrap, first, second, sum) = wrap_and_sum(&device, &blocks, &groups)?;
            println!(
                "{round:<8} {} {} {} {}  {reused}/{count}{}",
                ms(allocate),
                ms(wrap),
                ms(first.wall),
                ms(second.wall),
                if sum == expected { "" } else { "  DIFFERENT" }
            );
            before = addresses;
            // a fresh round's blocks are freed only after the next round allocates (or by an "again" round)
            held = Some(blocks);
        }
        drop(held);
        Ok(())
    }
}
