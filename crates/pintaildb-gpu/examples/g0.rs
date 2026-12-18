//! Step G0 of `docs/GPU_DESIGN.md`: what Metal costs and gives, measured from Rust.
//!
//! 1. the cost of a command buffer (an empty kernel);
//! 2. the cost of giving the GPU memory the process has (`newBufferWithBytesNoCopy`), per block and for a large region;
//! 3. the Swift experiment's queries (SUM and GROUP BY over 100M `INT32`s), on memory the process allocated;
//! 4. SUM of bit-packed storage blocks, read and decoded by the GPU where they are, against the CPU doing the same;
//! 5. what the GPU's first read of memory new to it costs: blocks wrapped one by one, a region wrapped once, and
//!    memory Metal allocated, the data copied in.
//!
//! `cargo run --release -p pintaildb-gpu --example g0 [ROWS]`. Each time is the best of 5 runs after a warm-up, with
//! the median after it; "wall" is commit to completion as the CPU sees it, "GPU" the GPU's own start to end.

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("g0 measures Metal, which only macOS has");
}

#[cfg(target_os = "macos")]
fn main() {
    if let Err(e) = g0::main() {
        eprintln!("g0: {e}");
        std::process::exit(1);
    }
}

#[cfg(target_os = "macos")]
mod g0 {
    use pintaildb_gpu::bitpack::{BLOCK_SLOT, Blocks, GroupRef};
    use pintaildb_gpu::metal::{Arg, Device, GpuBuffer, Grid, Result, Shared, Step, Timing, Wrapped};
    use pintaildb_gpu::page_aligned;
    use std::time::{Duration, Instant};

    const RUNS: usize = 5;

    fn ms(d: Duration) -> String {
        format!("{:8.3} ms", d.as_secs_f64() * 1e3)
    }

    fn us(d: Duration) -> String {
        format!("{:8.1} us", d.as_secs_f64() * 1e6)
    }

    fn median(mut v: Vec<Duration>) -> Duration {
        v.sort();
        v[v.len() / 2]
    }

    /// Best and median of [`RUNS`] runs after a warm-up.
    struct Times {
        wall: Duration,
        gpu: Duration,
        wall_median: Duration,
    }

    fn time(mut f: impl FnMut() -> Result<Timing>) -> Result<Times> {
        f()?;
        let runs = (0..RUNS).map(|_| f()).collect::<Result<Vec<_>>>()?;
        Ok(Times {
            wall: runs.iter().map(|t| t.wall).min().unwrap_or_default(),
            gpu: runs.iter().map(|t| t.gpu).min().unwrap_or_default(),
            wall_median: median(runs.iter().map(|t| t.wall).collect()),
        })
    }

    /// Best of [`RUNS`] runs after a warm-up of a CPU loop, and its answer.
    fn time_cpu<T>(mut f: impl FnMut() -> T) -> (T, Duration) {
        let mut answer = f();
        let mut best = Duration::MAX;
        for _ in 0..RUNS {
            let start = Instant::now();
            answer = f();
            best = best.min(start.elapsed());
        }
        (answer, best)
    }

    fn row(name: &str, gpu: &Times, cpu: Duration, same: bool) {
        println!(
            "{name:<30} {} {} {} {}  {}",
            ms(gpu.wall),
            ms(gpu.gpu),
            ms(gpu.wall_median),
            ms(cpu),
            if same { "same" } else { "DIFFERENT" }
        );
    }

    fn threads() -> usize {
        std::thread::available_parallelism().map_or(8, |n| n.get())
    }

    /// `f(first_row, slice)` on `threads()` threads over parts of `values`, their answers in order.
    fn on_threads<T: Send>(values: &[i32], f: impl Fn(&[i32]) -> T + Sync) -> Vec<T> {
        let per = values.len().div_ceil(threads());
        std::thread::scope(|s| {
            let parts: Vec<_> = values.chunks(per).map(|part| s.spawn(|| f(part))).collect();
            parts
                .into_iter()
                .map(|p| p.join().expect("a CPU thread panicked"))
                .collect()
        })
    }

    pub fn main() -> Result<()> {
        let rows: usize = std::env::args()
            .nth(1)
            .map_or(Ok(100_000_000), |a| a.parse())
            .map_err(|e| format!("{e}"))?;
        let device = Device::open()?;
        let info = device.info();
        println!(
            "device: {}, unified memory: {}, Apple family {}, threadgroup memory {} KiB, working set {} MiB",
            info.name,
            info.unified_memory,
            info.apple_family,
            info.max_threadgroup_memory / 1024,
            info.recommended_working_set >> 20
        );
        println!(
            "rows: {rows}, CPU threads: {}, best of {RUNS} after a warm-up\n",
            threads()
        );
        command_buffer(&device)?;
        wrapping(&device)?;
        swift_queries(&device, rows)?;
        bitpacked(&device, rows)?;
        first_use(&device, rows)?;
        Ok(())
    }

    /// 1. An empty kernel, 200 times.
    fn command_buffer(device: &Device) -> Result<()> {
        let mut out = device.shared(4)?;
        let step = Step {
            kernel: "empty",
            args: vec![Arg::Write(0)],
            grid: Grid {
                threadgroups: 1,
                threads: 32,
            },
        };
        let runs = (0..200).map(|_| device.run(std::slice::from_ref(&step), &[], &mut [&mut out], &[]));
        let runs = runs.collect::<Result<Vec<_>>>()?;
        let walls: Vec<_> = runs.iter().skip(10).map(|t| t.wall).collect();
        let mut sorted = walls.clone();
        sorted.sort();
        println!("1. an empty kernel, commit to completion (190 runs after 10)");
        println!(
            "   min {}  median {}  p90 {}  max {}  (GPU busy median {})\n",
            us(sorted[0]),
            us(median(walls)),
            us(sorted[sorted.len() * 9 / 10]),
            us(sorted[sorted.len() - 1]),
            us(median(runs.iter().skip(10).map(|t| t.gpu).collect()))
        );
        Ok(())
    }

    /// 2. `newBufferWithBytesNoCopy` over 1,000 blocks of 256 KiB, and over regions of 64 MiB and 1 GiB.
    fn wrapping(device: &Device) -> Result<()> {
        println!("2. giving the GPU memory the process has (newBufferWithBytesNoCopy), no copy");
        let blocks = 1000;
        let (vec, offset, _) = page_aligned::<u8>(blocks * BLOCK_SLOT);
        let region = &vec[offset..offset + blocks * BLOCK_SLOT];
        let mut times = Vec::with_capacity(blocks);
        let mut wrapped: Vec<Wrapped<'_>> = Vec::with_capacity(blocks);
        let start = Instant::now();
        for block in region.chunks(BLOCK_SLOT) {
            let t = Instant::now();
            wrapped.push(device.wrap(block)?);
            times.push(t.elapsed());
        }
        let all = start.elapsed();
        let drop_start = Instant::now();
        drop(wrapped);
        let dropped = drop_start.elapsed();
        times.sort();
        println!(
            "   256 KiB block: median {}  p99 {}  ({} for {blocks}, freed in {})",
            us(times[blocks / 2]),
            us(times[blocks * 99 / 100]),
            ms(all),
            ms(dropped)
        );
        for mib in [64usize, 1024] {
            let (vec, offset, len) = page_aligned::<u8>(mib << 20);
            let t = Instant::now();
            let w = device.wrap(&vec[offset..offset + len])?;
            let took = t.elapsed();
            drop(w);
            println!("   {mib:>4} MiB region (pages never touched): {}", us(took));
        }
        println!();
        Ok(())
    }

    /// 3. The Swift experiment's queries, on `Vec`s the process allocated and wrapped.
    fn swift_queries(device: &Device, rows: usize) -> Result<()> {
        println!("3. the Swift experiment's queries ({rows} INT32 rows in memory the process allocated)");
        println!(
            "{:<30} {:>11} {:>11} {:>11} {:>11}  check",
            "query", "GPU wall", "GPU busy", "wall med.", "CPU loop"
        );
        let n = rows as u32;
        let (mut v_vec, v_off, v_len) = page_aligned::<i32>(rows);
        let (mut k_vec, k_off, k_len) = page_aligned::<i32>(rows);
        fill(&mut v_vec[v_off..v_off + rows], |i| {
            (i.wrapping_mul(104_729).wrapping_add(13) % 100) as i32
        });
        let v = &v_vec[v_off..v_off + v_len];
        let v_rows = &v[..rows];
        let v_buf = device.wrap(v)?;

        // SUM(v)
        let threadgroups = 1024;
        let mut partial = device.shared(threadgroups * 8)?;
        let sum = Step {
            kernel: "sum_i32",
            args: vec![Arg::Read(0), Arg::Write(0), Arg::u32(n)],
            grid: Grid {
                threadgroups,
                threads: 1024,
            },
        };
        let t = time(|| device.run(std::slice::from_ref(&sum), &[&v_buf], &mut [&mut partial], &[]))?;
        let gpu_total: u64 = partial.as_slice::<u64>().iter().sum();
        let (cpu_total, cpu) = time_cpu(|| {
            on_threads(v_rows, |part| part.iter().map(|&x| x as u64).sum::<u64>())
                .into_iter()
                .sum::<u64>()
        });
        row("SUM(v)", &t, cpu, gpu_total == cpu_total);

        for groups in [100usize, 8000, 1_000_000] {
            fill(&mut k_vec[k_off..k_off + rows], |i| {
                (i.wrapping_mul(7919) % groups) as i32
            });
            let k = &k_vec[k_off..k_off + k_len];
            let k_rows = &k[..rows];
            let k_buf = device.wrap(k)?;
            let g = groups as u32;
            let (cpu_sums, cpu) = time_cpu(|| cpu_group(k_rows, v_rows, groups));
            let (t, gpu_sums) = if groups <= 8000 {
                let threadgroups = 2048;
                let mut partial = device.shared(threadgroups * groups * 4)?;
                let mut out = device.shared(groups * 8)?;
                let steps = [
                    Step {
                        kernel: "group_local",
                        args: vec![Arg::Read(0), Arg::Read(1), Arg::Write(0), Arg::u32(n), Arg::u32(g)],
                        grid: Grid {
                            threadgroups,
                            threads: 1024,
                        },
                    },
                    Step {
                        kernel: "group_merge",
                        args: vec![Arg::Write(0), Arg::Write(1), Arg::u32(g), Arg::u32(threadgroups as u32)],
                        grid: Grid {
                            threadgroups: groups.div_ceil(256),
                            threads: groups.min(256),
                        },
                    },
                ];
                let t = time(|| device.run(&steps, &[&k_buf, &v_buf], &mut [&mut partial, &mut out], &[]))?;
                (t, out.as_slice::<u64>().to_vec())
            } else {
                let mut table: Shared = device.shared(groups * 4)?;
                let steps = [
                    Step {
                        kernel: "clear_u32",
                        args: vec![Arg::Write(0), Arg::u32(g)],
                        grid: Grid {
                            threadgroups: groups.div_ceil(256),
                            threads: 256,
                        },
                    },
                    Step {
                        kernel: "group_global",
                        args: vec![Arg::Read(0), Arg::Read(1), Arg::Write(0), Arg::u32(n)],
                        grid: Grid {
                            threadgroups: 1024,
                            threads: 1024,
                        },
                    },
                ];
                let t = time(|| device.run(&steps, &[&k_buf, &v_buf], &mut [&mut table], &[]))?;
                (t, table.as_slice::<u32>().iter().map(|&x| u64::from(x)).collect())
            };
            row(&format!("GROUP BY k, {groups} groups"), &t, cpu, gpu_sums == cpu_sums);
        }
        println!();
        Ok(())
    }

    fn fill(values: &mut [i32], f: impl Fn(usize) -> i32 + Sync) {
        let per = values.len().div_ceil(threads());
        std::thread::scope(|s| {
            for (index, part) in values.chunks_mut(per).enumerate() {
                let f = &f;
                s.spawn(move || {
                    for (j, x) in part.iter_mut().enumerate() {
                        *x = f(index * per + j);
                    }
                });
            }
        });
    }

    /// GROUP BY k, SUM(v) on all threads, each with its own table, added up after.
    fn cpu_group(k: &[i32], v: &[i32], groups: usize) -> Vec<u64> {
        let per = k.len().div_ceil(threads());
        let tables: Vec<Vec<u64>> = std::thread::scope(|s| {
            let parts: Vec<_> = k
                .chunks(per)
                .zip(v.chunks(per))
                .map(|(k, v)| {
                    s.spawn(move || {
                        let mut table = vec![0u64; groups];
                        for (&key, &value) in k.iter().zip(v) {
                            table[key as usize] += value as u64;
                        }
                        table
                    })
                })
                .collect();
            parts
                .into_iter()
                .map(|p| p.join().expect("a CPU thread panicked"))
                .collect()
        });
        let mut merged = vec![0u64; groups];
        for table in tables {
            for (m, t) in merged.iter_mut().zip(table) {
                *m += t;
            }
        }
        merged
    }

    /// 4. SUM of a bit-packed column, its blocks read where they are.
    fn bitpacked(device: &Device, rows: usize) -> Result<()> {
        println!("4. SUM of bit-packed storage blocks: each 256 KiB block wrapped on its own, the GPU decodes them");
        println!(
            "{:<30} {:>11} {:>11} {:>11} {:>11}  check  first run  GB/s (GPU busy)",
            "column", "GPU wall", "GPU busy", "wall med.", "CPU decode"
        );
        for (name, modulus) in [("(i*104729+13) % 100", 100i64), ("(i*104729+13) % 1000000", 1_000_000)] {
            let values: Vec<i32> = (0..rows as i64)
                .map(|i| ((i * 104_729 + 13) % modulus) as i32)
                .collect();
            let expected: i64 = values.iter().map(|&v| i64::from(v)).sum();
            let blocks = Blocks::new(&values)?;
            drop(values);
            let wrapped: Vec<_> = (0..blocks.count())
                .map(|i| device.wrap(blocks.block(i)))
                .collect::<Result<_>>()?;
            let mut table = device.shared(wrapped.len() * 8)?;
            for (slot, block) in table.as_mut_slice::<u64>().iter_mut().zip(&wrapped) {
                *slot = block.gpu_address();
            }
            let mut groups = device.shared(blocks.groups.len() * size_of::<GroupRef>())?;
            groups.as_mut_slice::<GroupRef>().copy_from_slice(&blocks.groups);
            let threadgroups = 1024;
            let mut partial = device.shared(threadgroups * 8)?;
            let resident: Vec<&dyn GpuBuffer> = wrapped.iter().map(|w| w as &dyn GpuBuffer).collect();
            let step = Step {
                kernel: "sum_bitpacked",
                args: vec![
                    Arg::Read(0),
                    Arg::Read(1),
                    Arg::Write(0),
                    Arg::u32(blocks.groups.len() as u32),
                ],
                grid: Grid {
                    threadgroups,
                    threads: 256,
                },
            };
            let mut run = || {
                device.run(
                    std::slice::from_ref(&step),
                    &[&table, &groups],
                    &mut [&mut partial],
                    &resident,
                )
            };
            let first = run()?;
            let t = time(&mut run)?;
            let gpu_total: i64 = partial.as_slice::<i64>().iter().sum();
            let (cpu_total, cpu) = time_cpu(|| blocks.sum(threads()));
            let width = blocks.groups.first().map_or(0, |g| {
                u32::from_le_bytes(
                    blocks.block(g.block as usize)[g.offset as usize + 4..g.offset as usize + 8]
                        .try_into()
                        .unwrap_or_default(),
                )
            });
            println!(
                "{:<30} {} {} {} {}  {}  {}  {:5.1}   ({} blocks, {} bits, {:.0} MB)",
                name,
                ms(t.wall),
                ms(t.gpu),
                ms(t.wall_median),
                ms(cpu),
                if gpu_total == expected && cpu_total? == expected {
                    "same"
                } else {
                    "DIFFERENT"
                },
                ms(first.wall),
                blocks.segment_bytes as f64 / t.gpu.as_secs_f64() / 1e9,
                blocks.count(),
                width,
                blocks.segment_bytes as f64 / 1e6
            );
        }
        Ok(())
    }

    /// One run of `sum_bitpacked` over `groups`, whose blocks are at the addresses of `buffers` (one per block, or one
    /// for all), and its sum.
    fn run_bitpacked(device: &Device, buffers: &[&dyn GpuBuffer], groups: &[GroupRef]) -> Result<(Timing, i64)> {
        let mut table = device.shared(buffers.len() * 8)?;
        for (slot, block) in table.as_mut_slice::<u64>().iter_mut().zip(buffers) {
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
        let t = device.run(&[step], &[&table, &refs], &mut [&mut partial], buffers)?;
        Ok((t, partial.as_slice::<i64>().iter().sum()))
    }

    /// 5. The first run over blocks new to the GPU, then the second, three times each on fresh memory.
    fn first_use(device: &Device, rows: usize) -> Result<()> {
        println!("\n5. the GPU's first read of memory new to it: first run, then second (3 times, fresh memory each)");
        let values: Vec<i32> = (0..rows as i64)
            .map(|i| ((i * 104_729 + 13) % 1_000_000) as i32)
            .collect();
        let expected: i64 = values.iter().map(|&v| i64::from(v)).sum();
        for how in ["each block wrapped", "region wrapped once", "Metal's own memory"] {
            for _ in 0..3 {
                let blocks = Blocks::new(&values)?;
                let setup;
                let ((first, a), (second, b)) = match how {
                    "each block wrapped" => {
                        let t = Instant::now();
                        let wrapped: Vec<_> = (0..blocks.count())
                            .map(|i| device.wrap(blocks.block(i)))
                            .collect::<Result<_>>()?;
                        setup = t.elapsed();
                        let buffers: Vec<&dyn GpuBuffer> = wrapped.iter().map(|w| w as &dyn GpuBuffer).collect();
                        (
                            run_bitpacked(device, &buffers, &blocks.groups)?,
                            run_bitpacked(device, &buffers, &blocks.groups)?,
                        )
                    }
                    _ => {
                        let groups: Vec<GroupRef> = blocks
                            .groups
                            .iter()
                            .map(|g| GroupRef {
                                block: 0,
                                offset: g.offset + g.block * BLOCK_SLOT as u32,
                                ..*g
                            })
                            .collect();
                        let t = Instant::now();
                        let own;
                        let wrapped;
                        let buffer: &dyn GpuBuffer = if how == "region wrapped once" {
                            wrapped = device.wrap(blocks.region())?;
                            &wrapped
                        } else {
                            let mut shared = device.shared(blocks.region().len())?;
                            shared.as_mut_slice::<u8>().copy_from_slice(blocks.region());
                            own = shared;
                            &own
                        };
                        setup = t.elapsed();
                        (
                            run_bitpacked(device, &[buffer], &groups)?,
                            run_bitpacked(device, &[buffer], &groups)?,
                        )
                    }
                };
                println!(
                    "   {how:<22} setup {}  first {}  second {}  ({} blocks, {:.0} MB){}",
                    ms(setup),
                    ms(first.wall),
                    ms(second.wall),
                    blocks.count(),
                    blocks.region().len() as f64 / 1e6,
                    if a == expected && b == expected {
                        ""
                    } else {
                        "  DIFFERENT"
                    }
                );
            }
        }
        Ok(())
    }
}
