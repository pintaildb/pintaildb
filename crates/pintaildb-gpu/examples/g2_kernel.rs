//! How long the grouped-sum kernel takes for one batch as `PhysicalGpuAggregate` sends it (flat columns in one region),
//! for the programs of TPC-H Q1 and Q6, at several batch sizes: the GPU's own time, and the wall time around it.
//!
//! `cargo run --release -p pintaildb-gpu --example g2_kernel`

#[cfg(target_os = "macos")]
fn main() -> Result<(), String> {
    use pintaildb_gpu::metal::Device;
    use pintaildb_gpu::query::{Aggregate, Column, Op, Program, Query, Source, Type};

    const REPEATS: usize = 25;
    let device = Device::open()?;
    let sum = |ops: &[Op]| Aggregate::Sum(Program(ops.to_vec()));
    // column 0 the group, then quantity, price, discounted price, tax, discount
    let q1 = vec![
        Aggregate::Count,
        sum(&[Op::Column(1)]),
        sum(&[Op::Column(2)]),
        sum(&[Op::Column(3)]),
        sum(&[Op::Column(3), Op::Constant(100), Op::Column(4), Op::Add, Op::Mul]),
        sum(&[Op::Column(5)]),
    ];
    let q6 = vec![Aggregate::Count, sum(&[Op::Column(2), Op::Column(5), Op::Mul])];
    println!("{}", device.info().name);
    for log in [18, 20, 22] {
        let rows = 1usize << log;
        let mut region = device.shared(6 * rows * 8)?;
        for (i, v) in region.as_mut_slice::<i64>().iter_mut().enumerate() {
            *v = (i as i64 * 7919) % 100_000;
        }
        for (i, v) in region.as_mut_slice::<i32>()[..rows].iter_mut().enumerate() {
            *v = (i * 31 % 4) as i32;
        }
        for (name, aggregates, groups) in [("q1", &q1, 4), ("q6", &q6, 1)] {
            let columns = (0..6)
                .map(|c| Column {
                    ty: if c == 0 { Type::I32 } else { Type::I64 },
                    source: Source::Flat {
                        region: 0,
                        offset: (c * rows * 8) as u32,
                    },
                })
                .collect();
            let query = Query {
                rows: rows as u32,
                columns,
                filter: None,
                key: (groups > 1).then(|| Program(vec![Op::Column(0)])),
                groups,
                aggregates: aggregates.clone(),
            };
            let plan = query.plan()?;
            let mut times = Vec::new();
            for _ in 0..REPEATS {
                let (_, timing) = device.aggregate(&plan, &[&region])?;
                times.push((timing.gpu, timing.wall));
            }
            let first = times[0];
            times.sort();
            let (gpu, _) = times[REPEATS / 2];
            let mut walls: Vec<_> = times.iter().map(|t| t.1).collect();
            walls.sort();
            println!(
                "{name} 2^{log} rows: gpu {:.2} ms (best {:.2}, first {:.2}), wall {:.2} ms, {:.0} M rows/s on the GPU",
                gpu.as_secs_f64() * 1e3,
                times[0].0.as_secs_f64() * 1e3,
                first.0.as_secs_f64() * 1e3,
                walls[REPEATS / 2].as_secs_f64() * 1e3,
                rows as f64 / gpu.as_secs_f64() / 1e6,
            );
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("this example times Metal");
}
