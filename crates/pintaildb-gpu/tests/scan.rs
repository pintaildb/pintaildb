//! The generated kernels (`pintaildb_gpu::scan`) against sums the CPU makes of the same values: every width, values
//! that start anywhere in a word, deltas, lookups, masked groups and the threadgroup's table, several batches at once.
#![cfg(target_os = "macos")]

use std::sync::Arc;

use pintaildb_gpu::device::Gpu;
use pintaildb_gpu::metal_scan::Batch;
use pintaildb_gpu::query::{Op, Program};
use pintaildb_gpu::scan::{ScanQuery, Shape, VECTOR_ROWS};

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// `values`' low `bits` bits one after another, lowest first.
fn pack(values: &[u64], bits: u32) -> Vec<u8> {
    let mut bytes = vec![0u8; (values.len() * bits as usize).div_ceil(8)];
    for (i, value) in values.iter().enumerate() {
        for bit in 0..bits as usize {
            let at = i * bits as usize + bit;
            bytes[at / 8] |= ((value >> bit & 1) as u8) << (at % 8);
        }
    }
    bytes
}

/// What the kernel has to give: per group its rows and sums, then the rows that passed.
fn reference(query: &ScanQuery, dims: &[u32], rows: &[Vec<i64>]) -> Vec<i128> {
    let groups: usize = dims.iter().map(|&d| d as usize).product();
    let mut sums = vec![0i128; query.slots(groups)];
    let total = sums.len() - 1;
    for row in rows {
        if query.filter.as_ref().is_some_and(|f| f.eval(row) == 0) {
            continue;
        }
        sums[total] += 1;
        let mut group = Some(0usize);
        for (key, &dim) in query.keys.iter().zip(dims) {
            let k = usize::try_from(key.eval(row)).ok().filter(|&k| k < dim as usize);
            group = group.zip(k).map(|(g, k)| g * dim as usize + k);
        }
        let Some(group) = group else { continue };
        let at = group * query.per_group();
        sums[at] += 1;
        for (a, sum) in query.sums.iter().enumerate() {
            sums[at + 1 + a] += i128::from(sum.eval(row));
        }
    }
    sums
}

#[test]
fn generated_kernels_give_the_cpus_sums() {
    let Some(gpu) = Gpu::get() else {
        eprintln!("no GPU");
        return;
    };
    let scanner = gpu.scanner();
    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    use Op::{Add, And, Column, Constant, Ge, Lt, Mul, Sub};
    // column 0: key codes looked up; 1: values of `bits` bits; 2: a delta; 3: another width
    let sums = vec![
        Program(vec![Column(1)]),
        Program(vec![Column(2), Constant(7), Sub]),
        Program(vec![Column(3), Constant(100), Column(2), Add, Mul]),
    ];
    for bits in 0..=64u32 {
        // 3 groups (masked), 40 (the threadgroup's table), and one with no keys; and codes that are in no group
        let (dims, values_of_key): (Vec<u32>, u32) = match bits % 3 {
            0 => (vec![3], 3),
            1 => (vec![40], 40),
            _ => (vec![], 4),
        };
        let stray = bits % 8 == 4;
        let query = ScanQuery {
            columns: 4,
            lookup: vec![true, false, false, false],
            filter: (bits % 2 == 0)
                .then(|| Program(vec![Column(3), Constant(5), Ge, Column(2), Constant(3000), Lt, And])),
            keys: dims.iter().map(|_| Program(vec![Column(0)])).collect(),
            sums: sums.clone(),
        };
        let other = (bits * 7) % 33;
        let mut batch = Batch::new(4);
        let mut rows = Vec::new();
        let mut blocks = Vec::new();
        // codes 0..64, shuffled onto the groups
        let table: Vec<u32> = (0..64)
            .map(|c| {
                if stray && c == 5 {
                    u32::MAX
                } else {
                    (c * 7 + 3) % values_of_key
                }
            })
            .collect();
        let at = batch.table(&[9; 3]);
        assert_eq!(at, 0);
        let table_at = batch.table(&table);
        for count in [VECTOR_ROWS, 1, VECTOR_ROWS, 777, VECTOR_ROWS, 31] {
            let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
            let codes: Vec<u64> = (0..count).map(|_| random.next() % 64).collect();
            let one: Vec<u64> = (0..count).map(|_| random.next() & mask).collect();
            let three: Vec<u64> = (0..count).map(|_| random.next() & ((1u64 << other) - 1)).collect();
            // each column's values start at some byte of one block
            let mut block = vec![0xA5u8; (random.next() % 9) as usize];
            let mut starts = Vec::new();
            for (values, bits) in [(&codes, 6), (&one, bits), (&three, other)] {
                starts.push(block.len());
                block.extend(pack(values, bits));
                block.extend(std::iter::repeat_n(0x5Au8, (random.next() % 5) as usize));
            }
            let block = Arc::new(block);
            let place = scanner.block(&mut batch, &block).unwrap();
            let base = random.next() as i32 as i64;
            let delta = (random.next() % 5) as i64 - 2;
            // columns stored as differences to the value before, in some vectors, and never in some kernels
            let sum_one = bits % 4 != 1 && !random.next().is_multiple_of(3);
            let sum_three = bits % 4 == 2 && random.next().is_multiple_of(2);
            let step = if sum_one { random.next() as i8 as i64 } else { 0 };
            let (mut before_one, mut before_three) = (0i64, 0i64);
            batch.vector(count).unwrap();
            batch.tile(Some(place), starts[0], 6, 0, 0, false, table_at).unwrap();
            batch
                .tile(Some(place), starts[1], bits, base, step, sum_one, 0)
                .unwrap();
            batch.tile(None, 0, 0, 1000, delta, false, 0).unwrap();
            batch.tile(Some(place), starts[2], other, -3, 0, sum_three, 0).unwrap();
            for i in 0..count {
                let (mut one, mut three) = (one[i] as i64, three[i] as i64);
                if sum_one {
                    before_one = before_one.wrapping_add(one);
                    one = before_one.wrapping_add(step * i as i64);
                }
                if sum_three {
                    before_three = before_three.wrapping_add(three);
                    three = before_three;
                }
                rows.push(vec![
                    i64::from(table[codes[i] as usize]),
                    base.wrapping_add(one),
                    1000 + delta * i as i64,
                    three - 3,
                ]);
            }
            blocks.push(block);
        }
        // a partial sum is of 64 bits and wraps as the CPU's 128-bit one does not: compare the low 64 of the widest
        let expected = reference(&query, &dims, &rows);
        let mut shape = Shape::new(4);
        shape.dims.clone_from(&dims);
        // a kernel for more than the batch needs gives the same
        shape.wide[3] = bits % 5 == 0;
        shape.delta[1] = bits % 7 == 0;
        let pending = scanner.submit(&query, &mut shape, batch).unwrap();
        assert!(scanner.is_compiled(&query, &shape).unwrap());
        // the batch holds the blocks until it is done
        drop(blocks);
        let (got, _) = pending.wait().unwrap();
        let low = |sums: &[i128]| sums.iter().map(|&s| s as i64).collect::<Vec<_>>();
        if bits < 32 {
            assert_eq!(got, expected, "{bits} bits");
        } else {
            assert_eq!(low(&got), low(&expected), "{bits} bits");
        }
    }
    scanner.forget_dead_blocks();
    assert_eq!(scanner.wrapped_blocks(), 0, "no block is kept once its batch is done");
}

#[test]
fn values_outside_their_block_are_refused() {
    let Some(gpu) = Gpu::get() else { return };
    let mut batch = Batch::new(1);
    let block = Arc::new(vec![0u8; 100]);
    let place = gpu.scanner().block(&mut batch, &block).unwrap();
    batch.vector(100).unwrap();
    assert!(
        batch.tile(Some(place), 1, 8, 0, 0, false, 0).is_err(),
        "a byte past the end"
    );
    assert!(batch.tile(None, 0, 8, 0, 0, false, 0).is_err(), "bits from nowhere");
    assert!(batch.tile(Some(place), 0, 65, 0, 0, false, 0).is_err(), "65 bits");
    batch.tile(Some(place), 0, 8, 0, 0, false, 0).unwrap();
    assert!(
        batch.tile(Some(place), 0, 8, 0, 0, false, 0).is_err(),
        "more tiles than columns"
    );
    assert!(batch.vector(VECTOR_ROWS + 1).is_err());
}
