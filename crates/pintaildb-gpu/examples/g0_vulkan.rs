//! Step G0 of `docs/GPU_DESIGN.md` on Vulkan: the measurements of `g0.rs`, on every Vulkan device of the machine that
//! can import memory the process has (an integrated GPU, lavapipe; a discrete GPU too, which reads that memory over
//! PCIe and is not the design's target).
//!
//! `cargo run --release -p pintaildb-gpu --example g0_vulkan [ROWS [DEVICE]...]`. Each time is the best of 5 runs after
//! a warm-up, with the median after it; "wall" is submission to fence as the CPU sees it, "GPU" the GPU's timestamps.

#[cfg(target_os = "macos")]
fn main() {
    eprintln!("g0_vulkan measures Vulkan, which this build does not have on macOS: run g0 for Metal");
}

#[cfg(not(target_os = "macos"))]
fn main() {
    if let Err(e) = g0::main() {
        eprintln!("g0_vulkan: {e}");
        std::process::exit(1);
    }
}

#[cfg(not(target_os = "macos"))]
mod g0 {
    use pintaildb_gpu::bitpack::{BLOCK_SLOT, Blocks, GroupRef};
    use pintaildb_gpu::page_aligned;
    use pintaildb_gpu::vulkan::{Arg, Device, GpuBuffer, Result, Shared, Step, Timing, devices};
    use std::time::{Duration, Instant};

    const RUNS: usize = 5;

    fn ms(d: Duration) -> String {
        format!("{:9.3} ms", d.as_secs_f64() * 1e3)
    }

    fn us(d: Duration) -> String {
        format!("{:8.1} us", d.as_secs_f64() * 1e6)
    }

    fn median(mut v: Vec<Duration>) -> Duration {
        v.sort();
        v[v.len() / 2]
    }

    struct Times {
        wall: Duration,
        gpu: Option<Duration>,
        wall_median: Duration,
    }

    fn time(mut f: impl FnMut() -> Result<Timing>) -> Result<Times> {
        f()?;
        let runs = (0..RUNS).map(|_| f()).collect::<Result<Vec<_>>>()?;
        Ok(Times {
            wall: runs.iter().map(|t| t.wall).min().unwrap_or_default(),
            gpu: runs.iter().filter_map(|t| t.gpu).min(),
            wall_median: median(runs.iter().map(|t| t.wall).collect()),
        })
    }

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

    fn gpu_ms(t: &Times) -> String {
        t.gpu.map_or(format!("{:>12}", "-"), ms)
    }

    fn row(name: &str, gpu: &Times, cpu: Duration, same: bool) {
        println!(
            "{name:<30} {} {} {} {}  {}",
            ms(gpu.wall),
            gpu_ms(gpu),
            ms(gpu.wall_median),
            ms(cpu),
            if same { "same" } else { "DIFFERENT" }
        );
    }

    fn threads() -> usize {
        std::thread::available_parallelism().map_or(8, |n| n.get())
    }

    pub fn main() -> Result<()> {
        let mut args = std::env::args().skip(1);
        let rows: usize = args
            .next()
            .map_or(Ok(100_000_000), |a| a.parse())
            .map_err(|e| format!("{e}"))?;
        let only: Vec<usize> = args.filter_map(|a| a.parse().ok()).collect();
        let found = devices();
        if found.is_empty() {
            return Err("no Vulkan devices".into());
        }
        println!(
            "rows: {rows}, CPU threads: {}, best of {RUNS} after a warm-up",
            threads()
        );
        for info in &found {
            println!(
                "device {}: {} ({}, {}), shared memory: {}, import: {:?}, largest storage buffer {} MiB, \
                 shared memory {} KiB, timestamps: {}",
                info.index,
                info.name,
                info.device_type,
                info.driver.trim(),
                info.shared_memory,
                info.host_import,
                info.max_storage_buffer_range >> 20,
                info.max_shared_memory / 1024,
                info.timestamp_period.is_some()
            );
        }
        for info in found {
            if info.host_import.is_none() || !(only.is_empty() || only.contains(&info.index)) {
                continue;
            }
            println!("\n==== device {}: {} ({})\n", info.index, info.name, info.device_type);
            let mut device = Device::open(info.index)?;
            command_buffer(&mut device)?;
            importing(&device)?;
            swift_queries(&mut device, rows)?;
            bitpacked(&mut device, rows)?;
            first_use(&mut device, rows)?;
        }
        Ok(())
    }

    /// 1. An empty kernel, 200 times.
    fn command_buffer(device: &mut Device) -> Result<()> {
        let mut out = device.shared(4)?;
        let step = Step {
            kernel: "empty",
            args: vec![Arg::Write(0)],
            params: [0; 4],
            workgroups: 1,
        };
        let runs = (0..200)
            .map(|_| device.run(std::slice::from_ref(&step), &[], &mut [&mut out]))
            .collect::<Result<Vec<_>>>()?;
        let mut walls: Vec<_> = runs.iter().skip(10).map(|t| t.wall).collect();
        walls.sort();
        let gpu: Vec<_> = runs.iter().skip(10).filter_map(|t| t.gpu).collect();
        println!("1. an empty kernel, submission to fence (190 runs after 10)");
        println!(
            "   min {}  median {}  p90 {}  max {}  (GPU median {})\n",
            us(walls[0]),
            us(walls[walls.len() / 2]),
            us(walls[walls.len() * 9 / 10]),
            us(walls[walls.len() - 1]),
            if gpu.is_empty() {
                "-".to_string()
            } else {
                us(median(gpu))
            }
        );
        Ok(())
    }

    /// 2. Importing memory the process has: 1,000 blocks of 256 KiB, and regions of 64 MiB and 1 GiB.
    fn importing(device: &Device) -> Result<()> {
        println!("2. giving the GPU memory the process has (VK_EXT_external_memory_host), no copy");
        let blocks = 1000;
        let (vec, offset, _) = page_aligned::<u8>(blocks * BLOCK_SLOT);
        let region = &vec[offset..offset + blocks * BLOCK_SLOT];
        let mut times = Vec::with_capacity(blocks);
        let mut wrapped = Vec::with_capacity(blocks);
        let start = Instant::now();
        for block in region.chunks(BLOCK_SLOT) {
            let t = Instant::now();
            wrapped.push(device.wrap(block)?);
            times.push(t.elapsed());
        }
        let all = start.elapsed();
        let t = Instant::now();
        drop(wrapped);
        let freed = t.elapsed();
        times.sort();
        println!(
            "   256 KiB block: median {}  p99 {}  ({} for {blocks}, freed in {})",
            us(times[blocks / 2]),
            us(times[blocks * 99 / 100]),
            ms(all),
            ms(freed)
        );
        for mib in [64usize, 1024] {
            let (vec, offset, len) = page_aligned::<u8>(mib << 20);
            let t = Instant::now();
            match device.wrap(&vec[offset..offset + len]) {
                Ok(w) => {
                    let took = t.elapsed();
                    drop(w);
                    println!("   {mib:>4} MiB region (pages never touched): {}", us(took));
                }
                Err(e) => println!("   {mib:>4} MiB region: {e}"),
            }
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

    fn cpu_sum(v: &[i32]) -> u64 {
        let per = v.len().div_ceil(threads());
        std::thread::scope(|s| {
            let parts: Vec<_> = v
                .chunks(per)
                .map(|p| s.spawn(|| p.iter().map(|&x| x as u64).sum::<u64>()))
                .collect();
            parts
                .into_iter()
                .map(|p| p.join().expect("a CPU thread panicked"))
                .sum()
        })
    }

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

    /// 3. The Swift experiment's queries on imported memory.
    fn swift_queries(device: &mut Device, rows: usize) -> Result<()> {
        println!("3. the Swift experiment's queries ({rows} INT32 rows in memory the process allocated)");
        println!(
            "{:<30} {:>12} {:>12} {:>12} {:>12}  check",
            "query", "GPU wall", "GPU busy", "wall med.", "CPU loop"
        );
        let n = rows as u32;
        let (mut v_vec, v_off, v_len) = page_aligned::<i32>(rows);
        let (mut k_vec, k_off, k_len) = page_aligned::<i32>(rows);
        fill(&mut v_vec[v_off..v_off + rows], |i| {
            (i.wrapping_mul(104_729).wrapping_add(13) % 100) as i32
        });
        let v = &v_vec[v_off..v_off + v_len];
        let v_buf = device.wrap(v)?;

        let workgroups = 4096u32;
        let mut partial = device.shared(workgroups as usize * 4)?;
        let sum = Step {
            kernel: "sum_i32",
            args: vec![Arg::Read(0), Arg::Write(0)],
            params: [n, 0, 0, 0],
            workgroups,
        };
        let t = time(|| device.run(std::slice::from_ref(&sum), &[&v_buf], &mut [&mut partial]))?;
        let gpu_total: u64 = partial.as_slice::<u32>().iter().map(|&x| u64::from(x)).sum();
        let (cpu_total, cpu) = time_cpu(|| cpu_sum(&v[..rows]));
        row("SUM(v)", &t, cpu, gpu_total == cpu_total);

        for groups in [100usize, 8000, 1_000_000] {
            fill(&mut k_vec[k_off..k_off + rows], |i| {
                (i.wrapping_mul(7919) % groups) as i32
            });
            let k = &k_vec[k_off..k_off + k_len];
            let k_buf = device.wrap(k)?;
            let g = groups as u32;
            let (cpu_sums, cpu) = time_cpu(|| cpu_group(&k[..rows], &v[..rows], groups));
            let (t, gpu_sums) = if groups <= 8000 {
                let ntg = 2048u32;
                let mut tables = device.shared(ntg as usize * groups * 4)?;
                let mut out = device.shared(groups * 8)?;
                let steps = [
                    Step {
                        kernel: "group_local",
                        args: vec![Arg::Read(0), Arg::Read(1), Arg::Write(0)],
                        params: [n, g, 0, 0],
                        workgroups: ntg,
                    },
                    Step {
                        kernel: "group_merge",
                        args: vec![Arg::Write(0), Arg::Write(1)],
                        params: [n, g, ntg, 0],
                        workgroups: g.div_ceil(256),
                    },
                ];
                let t = time(|| device.run(&steps, &[&k_buf, &v_buf], &mut [&mut tables, &mut out]))?;
                (t, out.as_slice::<u64>().to_vec())
            } else {
                let mut table: Shared = device.shared(groups * 4)?;
                let steps = [
                    Step {
                        kernel: "clear_u32",
                        args: vec![Arg::Write(0)],
                        params: [0, g, 0, 0],
                        workgroups: g.div_ceil(256),
                    },
                    Step {
                        kernel: "group_global",
                        args: vec![Arg::Read(0), Arg::Read(1), Arg::Write(0)],
                        params: [n, g, 0, 0],
                        workgroups: 4096,
                    },
                ];
                let t = time(|| device.run(&steps, &[&k_buf, &v_buf], &mut [&mut table]))?;
                (t, table.as_slice::<u32>().iter().map(|&x| u64::from(x)).collect())
            };
            row(&format!("GROUP BY k, {groups} groups"), &t, cpu, gpu_sums == cpu_sums);
        }
        println!();
        Ok(())
    }

    /// The groups of `blocks` with their offsets counted from the region's start.
    fn region_groups(blocks: &Blocks) -> Vec<GroupRef> {
        blocks
            .groups
            .iter()
            .map(|g| GroupRef {
                block: 0,
                offset: g.offset + g.block * BLOCK_SLOT as u32,
                ..*g
            })
            .collect()
    }

    /// One run of `sum_bitpacked` over the region in `region`, and its sum.
    fn run_bitpacked(device: &mut Device, region: &dyn GpuBuffer, groups: &[GroupRef]) -> Result<(Timing, i64)> {
        let mut refs = device.shared(std::mem::size_of_val(groups))?;
        refs.as_mut_slice::<GroupRef>().copy_from_slice(groups);
        let workgroups = 1024u32;
        let mut partial = device.shared(workgroups as usize * 8)?;
        let step = Step {
            kernel: "sum_bitpacked",
            args: vec![Arg::Read(0), Arg::Read(1), Arg::Write(0)],
            params: [0, 0, 0, groups.len() as u32],
            workgroups,
        };
        let t = device.run(&[step], &[region, &refs], &mut [&mut partial])?;
        Ok((
            t,
            partial
                .as_slice::<u64>()
                .iter()
                .map(|&x| x as i64)
                .fold(0, i64::wrapping_add),
        ))
    }

    /// 4. SUM of a bit-packed column, its blocks in one region imported once.
    fn bitpacked(device: &mut Device, rows: usize) -> Result<()> {
        println!("4. SUM of bit-packed storage blocks: the region of blocks imported once, the GPU decodes them");
        println!(
            "{:<30} {:>12} {:>12} {:>12} {:>12}  check  {:>12}  GB/s (GPU)",
            "column", "GPU wall", "GPU busy", "wall med.", "CPU decode", "first run"
        );
        for (name, modulus) in [("(i*104729+13) % 100", 100i64), ("(i*104729+13) % 1000000", 1_000_000)] {
            let values: Vec<i32> = (0..rows as i64)
                .map(|i| ((i * 104_729 + 13) % modulus) as i32)
                .collect();
            let expected: i64 = values.iter().map(|&v| i64::from(v)).sum();
            let blocks = Blocks::new(&values)?;
            drop(values);
            let groups = region_groups(&blocks);
            let region = device.wrap(blocks.region())?;
            let (first, _) = run_bitpacked(device, &region, &groups)?;
            let mut total = 0;
            let t = time(|| {
                let (t, sum) = run_bitpacked(device, &region, &groups)?;
                total = sum;
                Ok(t)
            })?;
            let (cpu_total, cpu) = time_cpu(|| blocks.sum(threads()));
            let rate = t
                .gpu
                .map_or(0.0, |g| blocks.segment_bytes as f64 / g.as_secs_f64() / 1e9);
            println!(
                "{name:<30} {} {} {} {}  {}  {}  {rate:5.1}   ({} blocks, {:.0} MB)",
                ms(t.wall),
                gpu_ms(&t),
                ms(t.wall_median),
                ms(cpu),
                if total == expected && cpu_total? == expected {
                    "same"
                } else {
                    "DIFFERENT"
                },
                ms(first.wall),
                blocks.count(),
                blocks.segment_bytes as f64 / 1e6
            );
        }
        Ok(())
    }

    /// 5. The first run over memory new to the GPU, then the second, three times each on fresh memory.
    fn first_use(device: &mut Device, rows: usize) -> Result<()> {
        println!("\n5. the GPU's first read of memory new to it: first run, then second (3 times, fresh memory each)");
        let values: Vec<i32> = (0..rows as i64)
            .map(|i| ((i * 104_729 + 13) % 1_000_000) as i32)
            .collect();
        let expected: i64 = values.iter().map(|&v| i64::from(v)).sum();
        for imported in [true, false] {
            for _ in 0..3 {
                let blocks = Blocks::new(&values)?;
                let groups = region_groups(&blocks);
                let t = Instant::now();
                let ((first, a), (second, b), setup) = if imported {
                    let region = device.wrap(blocks.region())?;
                    let setup = t.elapsed();
                    (
                        run_bitpacked(device, &region, &groups)?,
                        run_bitpacked(device, &region, &groups)?,
                        setup,
                    )
                } else {
                    let mut own = device.shared(blocks.region().len())?;
                    own.as_mut_slice::<u8>().copy_from_slice(blocks.region());
                    let setup = t.elapsed();
                    (
                        run_bitpacked(device, &own, &groups)?,
                        run_bitpacked(device, &own, &groups)?,
                        setup,
                    )
                };
                println!(
                    "   {:<22} setup {}  first {}  second {}  ({:.0} MB){}",
                    if imported {
                        "region imported once"
                    } else {
                        "driver's own memory"
                    },
                    ms(setup),
                    ms(first.wall),
                    ms(second.wall),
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
