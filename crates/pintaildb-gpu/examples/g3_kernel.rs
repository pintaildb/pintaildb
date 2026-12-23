//! The generated kernels of TPC-H Q1 and Q6 over bit-packed blocks of random values, timed by the GPU's clock
//! (`docs/GPU_DESIGN.md` §12.5): `cargo run --release -p pintaildb-gpu --example g3_kernel`.

#[cfg(target_os = "macos")]
fn main() {
    use std::sync::Arc;

    use pintaildb_gpu::device::Gpu;
    use pintaildb_gpu::metal_scan::Batch;
    use pintaildb_gpu::query::Op::{Add, And, Column, Constant, Ge, Le, Lt, Mul, Sub};
    use pintaildb_gpu::query::Program;
    use pintaildb_gpu::scan::{ScanQuery, Shape, VECTOR_ROWS};

    const VECTORS: usize = 1920;
    const BLOCK: usize = 262_136;
    const RUNS: usize = 15;

    // ship date, quantity, extended price, discount, tax, return flag, line status
    let disc_price = vec![Column(2), Constant(100), Column(3), Sub, Mul];
    let mut charge = disc_price.clone();
    charge.extend([Constant(100), Column(4), Add, Mul]);
    let q1 = ScanQuery {
        columns: 7,
        lookup: vec![false, false, false, false, false, true, true],
        doubles: Vec::new(),
        lists: Vec::new(),
        filter: Some(Program(vec![Column(0), Constant(2400), Le])),
        keys: vec![Program(vec![Column(5)]), Program(vec![Column(6)])],
        largest: Vec::new(),
        sums: vec![
            Program(vec![Column(1)]),
            Program(vec![Column(2)]),
            Program(disc_price),
            Program(charge),
            Program(vec![Column(3)]),
        ],
    };
    let mut q6_filter = vec![Column(0), Constant(700), Ge, Column(0), Constant(1100), Lt, And];
    q6_filter.extend([Column(3), Constant(5), Ge, And, Column(3), Constant(7), Le, And]);
    q6_filter.extend([Column(1), Constant(2400), Lt, And]);
    let q6 = ScanQuery {
        columns: 4,
        lookup: vec![false; 4],
        doubles: Vec::new(),
        lists: Vec::new(),
        filter: Some(Program(q6_filter)),
        keys: Vec::new(),
        largest: Vec::new(),
        sums: vec![Program(vec![Column(2), Column(3), Mul])],
    };
    let Some(gpu) = Gpu::get() else {
        println!("no GPU");
        return;
    };
    let scanner = gpu.scanner();
    let bits = [12u32, 13, 24, 4, 4, 2, 2];
    let mut x = 88_172_645_463_325_252u64;
    let mut random = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let size = |bits: u32| VECTOR_ROWS / 8 * bits as usize;
    let columns: Vec<Vec<Arc<Vec<u8>>>> = bits
        .iter()
        .map(|&b| {
            let blocks = VECTORS.div_ceil(BLOCK / size(b));
            (0..blocks)
                .map(|_| Arc::new((0..BLOCK / 8).flat_map(|_| random().to_le_bytes()).collect()))
                .collect()
        })
        .collect();
    let shapes = [
        ("Q1, 1 group", &q1, vec![1, 1]),
        ("Q1, 2 groups", &q1, vec![2, 1]),
        ("Q1, 3 groups", &q1, vec![3, 1]),
        ("Q1, 6 groups", &q1, vec![3, 2]),
        ("Q1, 16 groups", &q1, vec![4, 4]),
        ("Q6", &q6, vec![]),
        // columns of which the packed values are taken as differences: `running`, from the first on
        ("Q6, 1 column of differences", &q6, vec![]),
        ("Q6, 2 columns of differences", &q6, vec![]),
        ("Q6, 4 columns of differences", &q6, vec![]),
        ("Q1, 6 groups, 1 column of differences", &q1, vec![3, 2]),
    ];
    for (name, query, dims) in shapes {
        let running = name
            .find(" column")
            .and_then(|end| name[..end].rsplit(' ').next()?.parse().ok())
            .unwrap_or(0);
        let mut times = Vec::new();
        let mut last = None;
        let mut shape = Shape::new(query.columns);
        shape.dims.clone_from(&dims);
        for _ in 0..RUNS {
            let mut batch = Batch::new(query.columns);
            let flag = batch.table(&[0, 1, 2, 1].map(|g: u32| g.min(dims.first().map_or(0, |d| d - 1) as u32)));
            let status = batch.table(&[0, 1, 1, 0].map(|g: u32| g.min(dims.get(1).map_or(0, |d| d - 1) as u32)));
            let places: Vec<Vec<_>> = columns[..query.columns]
                .iter()
                .map(|blocks| blocks.iter().map(|b| scanner.block(&mut batch, b).unwrap()).collect())
                .collect();
            for v in 0..VECTORS {
                batch.vector(VECTOR_ROWS).unwrap();
                for (c, places) in places.iter().enumerate() {
                    let per_block = BLOCK / size(bits[c]);
                    let place = Some(places[v / per_block]);
                    let base = if c == 2 { 90_000 } else { 0 };
                    let table = if c == 6 { status } else { flag };
                    batch
                        .tile(
                            place,
                            v % per_block * size(bits[c]),
                            bits[c],
                            base,
                            0,
                            c < running,
                            table,
                        )
                        .unwrap();
                }
            }
            let (sums, seconds) = scanner.submit(query, &mut shape, batch).unwrap().wait().unwrap();
            assert!(last.is_none_or(|l| l == sums), "the same rows give the same sums");
            last = Some(sums);
            times.push(seconds);
        }
        times.sort_by(f64::total_cmp);
        let seconds = times[RUNS / 2];
        let rows = (VECTORS * VECTOR_ROWS) as f64;
        println!("{name}: {:.2} ms, {:.2} G rows/s", seconds * 1e3, rows / seconds / 1e9);
    }
}

#[cfg(not(target_os = "macos"))]
fn main() {
    println!("only Metal runs the generated kernels so far");
}
