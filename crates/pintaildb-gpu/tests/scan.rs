//! The generated kernels (`pintaildb_gpu::scan`) against sums the CPU makes of the same values: every width, values
//! that start anywhere in a word, deltas, lookups, masked groups and the threadgroup's table, several batches at once.

use std::collections::HashMap;
use std::sync::Arc;

use pintaildb_gpu::device::Gpu;
use pintaildb_gpu::query::{MAX_NESTED, MAX_OPS, Op, Program};
use pintaildb_gpu::scan::{
    COUNTS, DOUBLE_ROWS, Form, Largest, MAX_EXPONENT, ScanQuery, Scramble, Shape, Size, VECTOR_ROWS, decimal,
    double_key,
};
use pintaildb_gpu::scanner::{Batch, GroupTable};

/// On Linux, has storage blocks where the GPU can read them, as in the shell.
#[global_allocator]
static ALLOCATOR: pintaildb_common::alloc::PintailAllocator = pintaildb_common::alloc::PintailAllocator;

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
fn reference(query: &ScanQuery, dims: &[u64], rows: &[Vec<i64>]) -> Vec<i128> {
    let groups: usize = dims.iter().map(|&d| d as usize).product();
    let mut sums = vec![0i128; query.slots(groups)];
    let total = sums.len() - 1;
    for row in rows {
        if query
            .filter
            .as_ref()
            .is_some_and(|f| f.eval_with(row, &query.lists) == 0)
        {
            continue;
        }
        sums[total] += 1;
        let mut group = Some(0usize);
        for (key, &dim) in query.keys.iter().zip(dims) {
            let k = usize::try_from(key.eval(row)).ok().filter(|&k| k < dim as usize);
            group = group.zip(k).map(|(g, k)| g * dim as usize + k);
        }
        let Some(group) = group else { continue };
        let of = |l: &Largest| (l.valid.as_ref().is_none_or(|v| v.eval(row) != 0)).then(|| l.value.eval(row) as u64);
        let outside = |l: &Largest| of(l).is_some_and(|v| !(1..=l.size.most()).contains(&v));
        if query.largest.iter().any(outside) {
            continue;
        }
        let at = group * query.per_group();
        sums[at] += 1;
        for (a, sum) in query.sums.iter().enumerate() {
            sums[at + 1 + a] += i128::from(sum.eval_with(row, &query.lists));
        }
        for (a, l) in query.largest.iter().enumerate() {
            let slot = &mut sums[at + 1 + query.sums.len() + a];
            *slot = (*slot).max(of(l).unwrap_or(0).into());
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
        let (dims, values_of_key): (Vec<u64>, u32) = match bits % 3 {
            0 => (vec![3], 3),
            1 => (vec![40], 40),
            _ => (vec![], 4),
        };
        let stray = bits % 8 == 4;
        let query = ScanQuery {
            columns: 4,
            lookup: vec![true, false, false, false],
            doubles: Vec::new(),
            lists: Vec::new(),
            filter: (bits % 2 == 0)
                .then(|| Program(vec![Column(3), Constant(5), Ge, Column(2), Constant(3000), Lt, And])),
            keys: dims.iter().map(|_| Program(vec![Column(0)])).collect(),
            sums: sums.clone(),
            largest: Vec::new(),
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
    // once the tests beside this one are done with theirs
    #[cfg(target_os = "macos")]
    for tries in 0.. {
        scanner.forget_dead_blocks();
        if scanner.wrapped_blocks() == 0 {
            break;
        }
        assert!(tries < 1000, "no block is kept once its batch is done");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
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

/// Columns stored as runs, of every width, beside packed ones and ones of differences, and in some vectors only.
#[test]
fn runs_give_each_row_the_value_of_its_run() {
    let Some(gpu) = Gpu::get() else { return };
    let scanner = gpu.scanner();
    let mut random = Random(0x1234_5678_9ABC_DEF1);
    use Op::{Column, Constant, Lt, Mul};
    for bits in [8u32, 16, 32, 64] {
        for longest in [1u64, 5, 40, 3000] {
            let groups = if longest == 5 { 40 } else { 2 };
            let query = ScanQuery {
                columns: 3,
                lookup: vec![false; 3],
                doubles: Vec::new(),
                lists: Vec::new(),
                filter: Some(Program(vec![Column(1), Constant(200), Lt])),
                keys: vec![Program(vec![Column(2)])],
                sums: vec![Program(vec![Column(0)]), Program(vec![Column(0), Column(1), Mul])],
                largest: Vec::new(),
            };
            let mut batch = Batch::new(3);
            let mut rows = Vec::new();
            // the runs of a segment of five vectors go on from one vector to the next
            let counts = [VECTOR_ROWS, VECTOR_ROWS, VECTOR_ROWS, VECTOR_ROWS, 333];
            let total: usize = counts.iter().sum();
            let mask = if bits == 64 { u64::MAX } else { (1 << bits) - 1 };
            let (mut values, mut words, mut of_row) = (Vec::new(), vec![0i64; total.div_ceil(32)], Vec::new());
            while of_row.len() < total {
                let value = random.next() & mask;
                let row = of_row.len();
                words[row / 32] |= 1 << (row % 32);
                let run = (random.next() % longest + 1) as usize;
                of_row.extend(std::iter::repeat_n(value, run.min(total - row)));
                values.push(value);
            }
            let mut before = 0;
            for word in &mut words {
                let starts = i64::from(word.count_ones());
                *word |= before << 32;
                before += starts;
            }
            let mut block = vec![0xA5u8; (random.next() % 9) as usize];
            let at = block.len();
            block.extend(pack(&values, bits));
            let block = Arc::new(block);
            let place = scanner.block(&mut batch, &block).unwrap();
            let words = scanner.values(&mut batch, &words).unwrap();
            let differences = longest == 40;
            let mut first = 0;
            for (v, count) in counts.into_iter().enumerate() {
                let keys: Vec<u64> = (0..count).map(|_| random.next() % groups).collect();
                let other: Vec<u64> = (0..count).map(|_| random.next() % 256).collect();
                let keys_block = Arc::new(pack(&keys, 8));
                let other_block = Arc::new(pack(&other, 8));
                let keys_at = scanner.block(&mut batch, &keys_block).unwrap();
                let other_at = scanner.block(&mut batch, &other_block).unwrap();
                batch.vector(count).unwrap();
                // the column is not of runs in one of the vectors
                let packed = v == 2;
                if packed {
                    let values: Vec<i64> = of_row[first..first + count].iter().map(|&v| v as i64).collect();
                    let place = scanner.values(&mut batch, &values).unwrap();
                    batch.tile(Some(place), 0, 64, 0, 0, false, 0).unwrap();
                } else {
                    batch
                        .runs((place, at), bits, values.len() as u32, (words, first / 32 * 8))
                        .unwrap();
                }
                batch.tile(Some(other_at), 0, 8, 0, 0, differences, 0).unwrap();
                batch.tile(Some(keys_at), 0, 8, 0, 0, false, 0).unwrap();
                let mut sum = 0;
                for row in 0..count {
                    sum += other[row] as i64;
                    let other = if differences { sum } else { other[row] as i64 };
                    rows.push(vec![of_row[first + row] as i64, other, keys[row] as i64]);
                }
                first += count;
            }
            let dims = [groups];
            let mut shape = Shape::new(3);
            shape.dims = dims.to_vec();
            let (got, _) = scanner.submit(&query, &mut shape, batch).unwrap().wait().unwrap();
            let low = |sums: &[i128]| sums.iter().map(|&s| s as i64).collect::<Vec<_>>();
            let expected = reference(&query, &dims, &rows);
            assert_eq!(low(&got), low(&expected), "{bits} bits, runs of up to {longest}");
        }
    }
}

#[test]
fn runs_outside_their_block_are_refused() {
    let Some(gpu) = Gpu::get() else { return };
    let mut batch = Batch::new(1);
    let block = Arc::new(vec![0u8; 40]);
    let place = gpu.scanner().block(&mut batch, &block).unwrap();
    batch.vector(100).unwrap();
    assert!(
        batch.runs((place, 4), 32, 10, (place, 0)).is_err(),
        "a value past the end"
    );
    assert!(
        batch.runs((place, 0), 32, 10, (place, 16)).is_err(),
        "words past the end"
    );
    assert!(batch.runs((place, 0), 32, 0, (place, 0)).is_err(), "no values");
    batch.runs((place, 0), 32, 10, (place, 8)).unwrap();
}

/// The largest values of groups, under masks and in the threadgroup's table, with rows that have none, groups that have
/// none, the ends of the 32 bits, and values outside them; and wide ones, many of which share their high word.
#[test]
fn largest_values_match_the_cpus() {
    let Some(gpu) = Gpu::get() else { return };
    let scanner = gpu.scanner();
    let mut random = Random(0x0DDB_1A5E_5BAD_5EED);
    use Op::{Add, Column, Constant, Ge, Sub};
    for groups in [1u64, 2, 3, 40, 300] {
        for (what, highest, wide) in [
            ("small", 1000, false),
            ("to the end", u64::from(u32::MAX), false),
            ("outside", 1 << 33, false),
            ("small", 1000, true),
            ("wide", 1 << 39, true),
            ("outside", 1 << 39, true),
            ("too far", 1 << 39, true),
        ] {
            let below = match (what, wide) {
                ("outside", true) => highest / 2,
                // half of them from 2^62 on: so is a value far below the smallest, less that
                ("too far", _) => (1 << 62) + highest / 2,
                _ => highest,
            };
            let size = if wide { Size::Wide } else { Size::Narrow };
            let query = ScanQuery {
                columns: 3,
                lookup: vec![false; 3],
                doubles: Vec::new(),
                lists: Vec::new(),
                filter: Some(Program(vec![Column(0), Constant(5), Ge])),
                keys: vec![Program(vec![Column(1)])],
                sums: vec![Program(vec![Column(0)])],
                largest: vec![
                    Largest {
                        value: Program(vec![Column(0)]),
                        valid: None,
                        size,
                    },
                    // the smallest of column 0, and only of the rows that have one
                    Largest {
                        value: Program(vec![Constant(below as i64), Column(0), Sub, Constant(1), Add]),
                        valid: Some(Program(vec![Column(2)])),
                        size,
                    },
                ],
            };
            let mut batch = Batch::new(3);
            let mut rows = Vec::new();
            for count in [VECTOR_ROWS, 5, VECTOR_ROWS, VECTOR_ROWS, 1000, VECTOR_ROWS] {
                let values: Vec<u64> = (0..count).map(|_| random.next() % highest + 1).collect();
                let keys: Vec<u64> = (0..count).map(|_| random.next() % groups).collect();
                // no row of group 1 has a value
                let valid: Vec<u64> = keys.iter().map(|&k| u64::from(k != 1) & random.next()).collect();
                batch.vector(count).unwrap();
                for (values, bits) in [(&values, 40), (&keys, 9), (&valid, 1)] {
                    let place = scanner.block(&mut batch, &Arc::new(pack(values, bits))).unwrap();
                    batch.tile(Some(place), 0, bits, 0, 0, false, 0).unwrap();
                }
                rows.extend((0..count).map(|i| vec![values[i] as i64, keys[i] as i64, valid[i] as i64 & 1]));
            }
            let dims = [groups];
            let mut shape = Shape::new(3);
            shape.dims = dims.to_vec();
            let (got, _) = scanner.submit(&query, &mut shape, batch).unwrap().wait().unwrap();
            assert_eq!(
                got,
                reference(&query, &dims, &rows),
                "{groups} groups, {what}, wide: {wide}"
            );
            let counted: i128 = got[..got.len() - 1].iter().step_by(query.per_group()).sum();
            assert_eq!(
                counted < got[got.len() - 1],
                ["outside", "too far"].contains(&what),
                "rows outside are told"
            );
        }
    }
}

/// Numbers as the storage has them, in every form: what the kernel makes of them in integers is the CPU's `DOUBLE` to the last
/// bit, and orders them as the CPU does.
#[test]
fn doubles_are_the_cpus() {
    let Some(gpu) = Gpu::get() else { return };
    let scanner = gpu.scanner();
    let mut random = Random(0x0DDB_1A5E_5BAD_5EED);
    use Op::{And, Column, Constant, Ge, Lt, Or, Sub};
    let special = [
        f64::NAN,
        -f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        0.0,
        -0.0,
        5e-324,
        -f64::MIN_POSITIVE,
        f64::MAX,
        f64::MIN,
        1.0,
    ];
    for turn in 0..60u32 {
        // masked, in the threadgroup's table, and in one all batches share
        let (groups, shared) = [(2u64, false), (90, false), (90, true)][turn as usize % 3];
        // a column of integers comes between two of numbers, and in some turns one of differences does
        let differences = turn % 5 == 0;
        let (low, high) = (double_key(-3.25), double_key(1e9));
        let largest = |ops: Vec<Op>| Largest {
            value: Program(ops),
            valid: Some(Program(vec![Column(1), Constant(0), Op::Ne])),
            size: Size::Full,
        };
        let query = ScanQuery {
            columns: 4,
            lookup: vec![false; 4],
            doubles: vec![true, false, true],
            lists: Vec::new(),
            filter: (turn % 2 == 0).then(|| {
                let outside = vec![Column(0), Constant(low), Ge, Column(0), Constant(high), Lt, And];
                Program([outside, vec![Column(2), Constant(0), Ge, Or]].concat())
            }),
            keys: vec![Program(vec![Column(1)])],
            // of the keys, so that one that is off by a bit tells
            sums: vec![
                Program(vec![Column(0)]),
                Program(vec![Column(2)]),
                Program(vec![Column(3)]),
            ],
            largest: vec![
                largest(vec![Column(0), Constant(i64::MIN), Sub]),
                largest(vec![Constant(i64::MIN), Column(2), Sub]),
            ],
        };
        let mut batch = Batch::of(&query);
        let mut rows: Vec<Vec<i64>> = Vec::new();
        for count in [VECTOR_ROWS, 1, 1024, 1025, VECTOR_ROWS, 700] {
            let keys: Vec<u64> = (0..count).map(|_| random.next() % groups).collect();
            let steps: Vec<u64> = (0..count).map(|_| random.next() % 8).collect();
            batch.vector(count).unwrap();
            let mut columns = Vec::new();
            for c in 0..4 {
                if c == 1 || c == 3 {
                    let values = if c == 1 { &keys } else { &steps };
                    let place = scanner.block(&mut batch, &Arc::new(pack(values, 7))).unwrap();
                    let running = c == 3 && differences;
                    batch.tile(Some(place), 0, 7, 0, 0, running, 0).unwrap();
                    let mut sum = 0;
                    let value = |&v: &u64| {
                        sum += v as i64;
                        if running { sum } else { v as i64 }
                    };
                    columns.push(values.iter().map(value).collect::<Vec<i64>>());
                    continue;
                }
                let mut column = Vec::new();
                for half in 0..2 {
                    let rows = count.saturating_sub(half * DOUBLE_ROWS).min(DOUBLE_ROWS);
                    if rows == 0 {
                        batch.tile(None, 0, 0, 0, 0, false, 0).unwrap();
                        continue;
                    }
                    let any = |random: &mut Random| match random.next() % 4 {
                        0 => special[random.next() as usize % special.len()],
                        1 => (random.next() % 10_000) as f64 / 100.0,
                        _ => f64::from_bits(random.next()),
                    };
                    let mut block = vec![0xA5u8; (random.next() % 9) as usize];
                    let byte = block.len();
                    match random.next() % 6 {
                        // bits as they are, or their keys
                        form @ 0..2 => {
                            let values: Vec<f64> = (0..rows).map(|_| any(&mut random)).collect();
                            let word = |v: &f64| if form == 0 { v.to_bits() } else { double_key(*v) as u64 };
                            block.extend(values.iter().flat_map(|v| word(v).to_le_bytes()));
                            let place = scanner.block(&mut batch, &Arc::new(block)).unwrap();
                            let form = if form == 0 { Form::Bits } else { Form::Keys };
                            batch.double((Some(place), byte), 64, 0, form, None).unwrap();
                            column.extend(values.into_iter().map(double_key));
                        }
                        // runs of keys
                        2 => {
                            let runs = 1 + random.next() as usize % rows;
                            let values: Vec<i64> = (0..runs).map(|_| double_key(any(&mut random))).collect();
                            let mut words = vec![0i64; rows.div_ceil(32)];
                            for start in 0..runs {
                                words[start / 32] |= 1 << (start % 32);
                            }
                            let mut before = 0;
                            for word in &mut words {
                                let starts = i64::from(word.count_ones());
                                *word |= before << 32;
                                before += starts;
                            }
                            let values_at = scanner.values(&mut batch, &values).unwrap();
                            let words_at = scanner.values(&mut batch, &words).unwrap();
                            batch.runs((values_at, 0), 64, runs as u32, (words_at, 0)).unwrap();
                            column.extend((0..rows).map(|row| values[row.min(runs - 1)]));
                        }
                        // decimals, up to all the 64 bits, with exceptions in some
                        _ => {
                            let bits = [0, 1, 13, 24, 32, 33, 52, 53, 54, 60, 63, 64][random.next() as usize % 12];
                            let exponent = random.next() as u8 % (MAX_EXPONENT + 1);
                            let factor = random.next() as u8 % (exponent + 1);
                            let base = match random.next() % 3 {
                                0 => 0,
                                1 => -(random.next() as i64 >> (64 - bits.clamp(1, 60))).abs() / 2,
                                _ => random.next() as i64,
                            };
                            let mask = u64::MAX.checked_shr(64 - bits).unwrap_or(0);
                            let packed: Vec<u64> = (0..rows).map(|_| random.next() & mask).collect();
                            let number = |&v: &u64| double_key(decimal(base.wrapping_add(v as i64), factor, exponent));
                            let mut values: Vec<i64> = packed.iter().map(number).collect();
                            block.extend(pack(&packed, bits));
                            block.push(0x5A);
                            let place = scanner.block(&mut batch, &Arc::new(block)).unwrap();
                            let mut words = vec![0i64; DOUBLE_ROWS / 32];
                            let mut others = Vec::new();
                            let rare = 1 + random.next() % 50;
                            let some = random.next().is_multiple_of(2);
                            for (row, value) in values.iter_mut().enumerate() {
                                if row % 32 == 0 {
                                    words[row / 32] = (others.len() as i64) << 32;
                                }
                                if some && random.next().is_multiple_of(rare) {
                                    words[row / 32] |= 1 << (row % 32);
                                    *value = double_key(any(&mut random));
                                    others.push(*value);
                                }
                            }
                            let count = others.len();
                            words.append(&mut others);
                            let exceptions =
                                (count > 0).then(|| (scanner.values(&mut batch, &words).unwrap(), 0, count));
                            let form = Form::Decimals { factor, exponent };
                            let place = (bits > 0).then_some(place);
                            batch.double((place, byte), bits, base, form, exceptions).unwrap();
                            column.append(&mut values);
                        }
                    }
                }
                columns.push(column);
            }
            rows.extend((0..count).map(|row| columns.iter().map(|c| c[row]).collect()));
        }
        let expected = reference(&query, &[groups], &rows);
        let mut shape = Shape::new(4);
        shape.dims = vec![groups];
        shape.shared = shared;
        // sums of keys wrap
        let low = |sums: &[i128]| sums.iter().map(|&s| s as i64).collect::<Vec<_>>();
        if !shared {
            let (got, _) = scanner.submit(&query, &mut shape, batch).unwrap().wait().unwrap();
            assert_eq!(low(&got), low(&expected), "turn {turn}");
            continue;
        }
        let table = scanner.table(&query, &shape, 0).unwrap();
        let pending = scanner.submit_into(&query, &mut shape, batch, Some(&table)).unwrap();
        pending.wait().unwrap();
        let filled = table.filled().unwrap();
        let view = filled.view();
        assert_eq!(filled.lost(), 0);
        for (group, expected) in expected[..expected.len() - 1].chunks(query.per_group()).enumerate() {
            let mut got = vec![i128::from(view.rows(group))];
            got.extend((0..3).map(|sum| i128::from(view.sum(group, sum))));
            got.extend((0..2).map(|at| i128::from(view.largest(group, at))));
            assert_eq!(low(&got), low(expected), "turn {turn}, group {group}");
        }
    }
}

/// On Linux, blocks of the storage's size are in regions that the GPU imports once and reads where they are: as blocks come
/// and go, it reads what each holds now, from more regions than one, and beside blocks it gets as copies.
#[cfg(target_os = "linux")]
#[test]
fn storage_blocks_are_read_where_they_are() {
    use pintaildb_common::alloc::{STORAGE_BLOCK_BYTES, regions};
    let Some(gpu) = Gpu::get() else { return };
    let scanner = gpu.scanner();
    let query = ScanQuery {
        columns: 1,
        lookup: vec![false],
        doubles: Vec::new(),
        lists: Vec::new(),
        sums: vec![Program(vec![Op::Column(0)])],
        ..ScanQuery::default()
    };
    let mut random = Random(0x1234_5678_9ABC_DEF1);
    for round in 0..4 {
        let mut batch = Batch::new(1);
        let (mut rows, mut sum) = (0i128, 0i128);
        for b in 0..300 {
            // one in ten is of another size, so not in a region
            let bytes = if b % 10 == 3 { 70_000 } else { STORAGE_BLOCK_BYTES };
            let mut block = Vec::with_capacity(bytes);
            while block.len() + 8 <= bytes {
                block.extend(random.next().to_le_bytes());
            }
            let block = Arc::new(block);
            assert_eq!(regions::find(block.as_ptr()).is_some(), bytes == STORAGE_BLOCK_BYTES);
            let place = scanner.block(&mut batch, &block).unwrap();
            let byte = block.len() - VECTOR_ROWS * 4 - b % 4;
            batch.vector(VECTOR_ROWS).unwrap();
            batch.tile(Some(place), byte, 32, 0, 0, false, 0).unwrap();
            for value in block[byte..byte + VECTOR_ROWS * 4].as_chunks::<4>().0 {
                (rows, sum) = (rows + 1, sum + i128::from(u32::from_le_bytes(*value)));
            }
        }
        let got = scanner
            .submit(&query, &mut Shape::new(1), batch)
            .unwrap()
            .wait()
            .unwrap();
        assert_eq!(got.0, [rows, sum, rows], "round {round}");
    }
    let regions = scanner.imported_regions();
    assert!((2..=4).contains(&regions), "{regions} regions, imported once each");
}

/// A wide value of `column`, whose values are below 2^16: 16 high words, and the larger the value, the smaller the low one. So
/// a low word left over from a smaller value would be the larger one.
fn wide_of(column: u8) -> Program {
    use Op::{Add, Column, Constant, DivBy, Mul, Sub};
    Program(vec![
        Column(column),
        DivBy(4096),
        Constant(1 << 32),
        Mul,
        Constant(70_000),
        Column(column),
        Sub,
        Add,
    ])
}

/// Several batches that add into one table: many groups and few, sums that carry into their high word and of values below 0,
/// largest values, differences, and rows of no group.
#[test]
fn batches_add_into_one_table() {
    let Some(gpu) = Gpu::get() else { return };
    let scanner = gpu.scanner();
    let mut random = Random(0x0BAD_CAFE_F00D_1234);
    use Op::{Add, Column, Constant, Lt, Mul};
    for (groups, differences, stray) in [
        (1u64, false, false),
        (7, true, false),
        (5_000, false, false),
        (100_003, true, false),
        (100_003, false, true),
    ] {
        let query = ScanQuery {
            columns: 3,
            lookup: vec![false; 3],
            doubles: Vec::new(),
            lists: Vec::new(),
            filter: Some(Program(vec![Column(1), Constant(60_000), Lt])),
            keys: vec![Program(vec![Column(0)])],
            // the first carries after a few rows of a group
            sums: vec![
                Program(vec![Column(1), Constant(0x7000_0001), Mul]),
                Program(vec![Column(2)]),
            ],
            largest: vec![
                Largest {
                    value: wide_of(1),
                    valid: None,
                    size: Size::Wide,
                },
                Largest {
                    value: Program(vec![Column(1), Constant(1), Add]),
                    valid: None,
                    size: Size::Narrow,
                },
            ],
        };
        let dims = [groups];
        let mut shape = Shape::new(3);
        shape.dims = dims.to_vec();
        shape.shared = true;
        let table = scanner.table(&query, &shape, 0).unwrap();
        let mut rows = Vec::new();
        let mut pending = Vec::new();
        for _ in 0..3 {
            let mut batch = Batch::new(3);
            for count in [VECTOR_ROWS, VECTOR_ROWS, 100, VECTOR_ROWS, 1] {
                let range = groups + if stray { 5_000 } else { 0 };
                let keys: Vec<u64> = (0..count).map(|_| random.next() % range).collect();
                let one: Vec<u64> = (0..count).map(|_| random.next() % (1 << 16)).collect();
                let two: Vec<u64> = (0..count).map(|_| random.next() % (1 << 9)).collect();
                let mut block = pack(&keys, 17);
                let mut starts = vec![0];
                for (values, bits) in [(&one, 16), (&two, 9)] {
                    starts.push(block.len());
                    block.extend(pack(values, bits));
                }
                let block = Arc::new(block);
                let place = scanner.block(&mut batch, &block).unwrap();
                batch.vector(count).unwrap();
                batch.tile(Some(place), 0, 17, 0, 0, false, 0).unwrap();
                batch.tile(Some(place), starts[1], 16, 0, 0, false, 0).unwrap();
                batch
                    .tile(Some(place), starts[2], 9, -300_000, 0, differences, 0)
                    .unwrap();
                let mut sum = 0;
                for i in 0..count {
                    sum += two[i] as i64;
                    let two = if differences { sum } else { two[i] as i64 };
                    rows.push(vec![keys[i] as i64, one[i] as i64, two - 300_000]);
                }
            }
            pending.push(scanner.submit_into(&query, &mut shape, batch, Some(&table)).unwrap());
        }
        // not into a table of other groups, nor without one
        let mut other = shape.clone();
        other.dims[0] += 1;
        for (shape, table) in [(&mut other, Some(&table)), (&mut shape, None)] {
            let mut batch = Batch::new(3);
            batch.vector(1).unwrap();
            for _ in 0..3 {
                batch.tile(None, 0, 0, 0, 0, false, 0).unwrap();
            }
            assert!(scanner.submit_into(&query, shape, batch, table).is_err());
        }
        for batch in pending {
            let (sums, _) = batch.wait().unwrap();
            assert!(sums.is_empty());
        }
        let expected = reference(&query, &dims, &rows);
        let table = table.filled().unwrap();
        let view = table.view();
        assert_eq!(table.places(), groups as usize);
        let mut counted = 0;
        for (group, expected) in expected[..expected.len() - 1].chunks(query.per_group()).enumerate() {
            let got: [i128; 5] = [
                view.rows(group).into(),
                view.sum(group, 0).into(),
                view.sum(group, 1).into(),
                view.largest(group, 0).into(),
                view.largest(group, 1).into(),
            ];
            assert_eq!(got, expected, "group {group} of {groups}");
            counted += expected[0];
        }
        assert_eq!(i128::from(table.lost()), expected[expected.len() - 1] - counted);
        assert_eq!(table.lost() > 0, stray);
    }
}

#[test]
fn a_table_is_not_read_while_the_gpu_has_it() {
    let Some(gpu) = Gpu::get() else { return };
    let scanner = gpu.scanner();
    let query = ScanQuery {
        columns: 1,
        lookup: vec![false],
        doubles: Vec::new(),
        lists: Vec::new(),
        keys: vec![Program(vec![Op::Column(0)])],
        ..ScanQuery::default()
    };
    let mut shape = Shape::new(1);
    shape.dims = vec![10_000];
    shape.shared = true;
    let table = scanner.table(&query, &shape, 0).unwrap();
    let mut batch = Batch::new(1);
    batch.vector(5).unwrap();
    batch.tile(None, 0, 0, 77, 0, false, 0).unwrap();
    let pending = scanner.submit_into(&query, &mut shape, batch, Some(&table)).unwrap();
    assert!(table.filled().is_err());
    drop(pending);
}

#[test]
fn mixed_numbers_come_back() {
    let mut random = Random(0x1357_9BDF_0246_8ACE);
    for bits in Scramble::BITS {
        let scramble = Scramble::new(bits);
        let most = (1u64 << bits) - 1;
        let random = (0..1000).map(|_| random.next() & most);
        for number in (0..1000).chain(most - 1000..=most).chain(random) {
            let mixed = scramble.mixed(number);
            assert!(mixed <= most);
            assert_eq!(scramble.number(mixed), number, "{bits} bits");
        }
    }
}

/// Batches add into a hash table, which is moved to a larger one between two of them: numbers of as many bits as it takes and
/// of few, rows outside the keys' ranges, and a table too small for its groups.
#[test]
fn batches_add_into_a_hash_table() {
    let Some(gpu) = Gpu::get() else { return };
    let scanner = gpu.scanner();
    let mut random = Random(0x0DDB_A11D_EADB_EEF5);
    use Op::{Add, Column, Constant, Mul};
    for (dims, bits, first, then, batches) in [
        ([1u64 << 23, 1 << 23], 46, 23, 24, 2),
        ([100_003, 7], 32, 20, 22, 2),
        ([100_000, 1 << 16], 33, 20, 20, 1),
        // sixteen groups for every ten places
        ([1 << 20, 1 << 12], 32, 20, 20, 1),
    ] {
        let query = ScanQuery {
            columns: 3,
            lookup: vec![false; 3],
            doubles: Vec::new(),
            lists: Vec::new(),
            filter: None,
            keys: vec![Program(vec![Column(0)]), Program(vec![Column(1)])],
            sums: vec![
                Program(vec![Column(2), Constant(0x7000_0001), Mul]),
                Program(vec![Column(2), Constant(-300), Add]),
            ],
            largest: vec![
                Largest {
                    value: Program(vec![Column(2), Constant(1), Add]),
                    valid: None,
                    size: Size::Narrow,
                },
                Largest {
                    value: wide_of(2),
                    valid: None,
                    size: Size::Wide,
                },
            ],
        };
        let crowded = dims[0] == 1 << 20;
        let stray = dims[0] == 100_000;
        let vectors = if crowded { 820 } else { 60 };
        let mut shape = Shape::new(3);
        shape.dims = dims.to_vec();
        shape.shared = true;
        shape.hashed = Some(bits);
        assert!(scanner.table(&query, &shape, bits - 24).is_err(), "too few places");
        let bytes = GroupTable::bytes(&query, &shape, then).unwrap();
        if bytes > scanner.max_table_bytes() {
            eprintln!("{bytes} bytes are more than a buffer of this GPU has");
            continue;
        }
        let mut table = scanner.table(&query, &shape, first).unwrap();
        let mut expected: HashMap<u64, [i128; 5]> = HashMap::new();
        let (mut fresh, mut outside) = (0, 0);
        for at in 0..batches {
            if at > 0 {
                let mut larger = scanner.table(&query, &shape, then).unwrap();
                table.move_to(&mut larger, 1 + 4 * at).unwrap();
                table = larger;
            }
            let mut batch = Batch::new(3);
            for v in 0..vectors {
                let range = dims[0] + if stray { 1000 } else { 0 };
                // most groups have several rows, from several batches too
                let a: Vec<u64> = (0..VECTOR_ROWS)
                    .map(|_| {
                        if crowded {
                            random.next() % range
                        } else {
                            random.next() % 9000 * 931 % range
                        }
                    })
                    .collect();
                let b: Vec<u64> = (0..VECTOR_ROWS)
                    .map(|_| if crowded { random.next() } else { random.next() % 3 * 1_000_003 } % dims[1])
                    .collect();
                let x: Vec<u64> = (0..VECTOR_ROWS).map(|_| random.next() % (1 << 16)).collect();
                let mut block = pack(&a, 23);
                let mut starts = vec![0];
                for (values, bits) in [(&b, 23), (&x, 16)] {
                    starts.push(block.len());
                    block.extend(pack(values, bits));
                }
                let place = scanner.block(&mut batch, &Arc::new(block)).unwrap();
                let count = if v == 1 { 77 } else { VECTOR_ROWS };
                batch.vector(count).unwrap();
                for (start, bits) in starts.into_iter().zip([23, 23, 16]) {
                    batch.tile(Some(place), start, bits, 0, 0, false, 0).unwrap();
                }
                for i in 0..count {
                    if a[i] >= dims[0] {
                        outside += 1;
                        continue;
                    }
                    let x = i128::from(x[i]);
                    let group = expected.entry(a[i] * dims[1] + b[i]).or_default();
                    group[0] += 1;
                    group[1] += x * 0x7000_0001;
                    group[2] += x - 300;
                    group[3] = group[3].max(x + 1);
                    group[4] = group[4].max(((x / 4096) << 32) + 70_000 - x);
                }
            }
            let running = scanner.submit_into(&query, &mut shape, batch, Some(&table)).unwrap();
            let (counts, _) = running.wait().unwrap();
            assert_eq!(counts.len(), COUNTS);
            fresh += counts[0];
            assert_eq!(counts[1], if at + 1 == batches { outside } else { counts[1] });
            assert_eq!(counts[2] > 0, crowded, "{dims:?}");
        }
        assert_eq!(outside > 0, stray);
        if crowded {
            continue;
        }
        assert_eq!(fresh, expected.len() as i128);
        let table = table.filled().unwrap();
        assert_eq!(table.places(), 1 << if batches > 1 { then } else { first });
        let view = table.view();
        let mut met = 0;
        for place in (0..table.places()).filter(|&place| view.rows(place) > 0) {
            let got: [i128; 5] = [
                view.rows(place).into(),
                view.sum(place, 0).into(),
                view.sum(place, 1).into(),
                view.largest(place, 0).into(),
                view.largest(place, 1).into(),
            ];
            assert_eq!(expected.get(&view.number(place)), Some(&got), "{dims:?}");
            met += 1;
        }
        assert_eq!(met, expected.len());
    }
}

/// The second of three values where the last is not 0, else the first, in a sum and in a filter.
#[test]
fn select_takes_one_of_two() {
    let Some(gpu) = Gpu::get() else { return };
    let scanner = gpu.scanner();
    let mut random = Random(0x5E1E_C7ED);
    use Op::{Column, Constant, Lt, Mul, Select};
    for bits in [3, 17, 40] {
        let mut batch = Batch::new(1);
        let mut rows = Vec::new();
        for count in [VECTOR_ROWS, 777] {
            let values: Vec<u64> = (0..count).map(|_| random.next() & ((1 << bits) - 1)).collect();
            let block = Arc::new([pack(&values, bits), vec![0; 8]].concat());
            let place = scanner.block(&mut batch, &block).unwrap();
            batch.vector(count).unwrap();
            batch.tile(Some(place), 0, bits, -3, 0, false, 0).unwrap();
            rows.extend(values.iter().map(|&v| vec![v as i64 - 3]));
        }
        let half = 1i64 << (bits - 1);
        let chosen = [Constant(-7), Column(0), Column(0), Constant(half), Lt, Select];
        // any value other than 0 chooses, also one whose low 32 bits are 0
        let by_value = [
            Constant(1),
            Constant(i64::MIN),
            Column(0),
            Constant(1 << 32),
            Mul,
            Select,
        ];
        let nested = [&chosen[..], &[Constant(i64::MAX), Column(0), Select]].concat();
        let query = ScanQuery {
            columns: 1,
            lookup: vec![false],
            doubles: Vec::new(),
            lists: Vec::new(),
            filter: Some(Program(vec![
                Constant(1),
                Column(0),
                Column(0),
                Constant(half),
                Lt,
                Select,
            ])),
            keys: Vec::new(),
            sums: vec![Program(chosen.to_vec()), Program(by_value.to_vec()), Program(nested)],
            largest: Vec::new(),
        };
        let mut shape = Shape::new(1);
        let (got, _) = scanner.submit(&query, &mut shape, batch).unwrap().wait().unwrap();
        let low = |sums: &[i128]| sums.iter().map(|&s| s as i64).collect::<Vec<_>>();
        assert_eq!(low(&got), low(&reference(&query, &[], &rows)), "{bits} bits");
    }
}

/// The month of a day, and which day of its month and year it is, over the whole calendar and beyond, as the CPU computes
/// them.
#[test]
fn months_of_days() {
    let Some(gpu) = Gpu::get() else { return };
    let scanner = gpu.scanner();
    let mut random = Random(0xCA1E_DA12);
    use Op::{Column, Constant, DayOfMonth, DayOfYear, DivBy, Month, Mul};
    for (base, bits) in [(-719_162i64, 22), (0, 15), (-40_000, 17), (i64::from(i32::MIN), 32)] {
        let mut batch = Batch::new(1);
        let mask = (1u64 << bits) - 1;
        let mut rows = Vec::new();
        for count in [VECTOR_ROWS, VECTOR_ROWS, 901] {
            let mut values: Vec<u64> = (0..count).map(|_| random.next() & mask).collect();
            values[..2].copy_from_slice(&[0, mask]);
            let block = Arc::new([pack(&values, bits), vec![0; 8]].concat());
            let place = scanner.block(&mut batch, &block).unwrap();
            batch.vector(count).unwrap();
            batch.tile(Some(place), 0, bits, base, 0, false, 0).unwrap();
            rows.extend(values.iter().map(|&v| vec![base + v as i64]));
        }
        let query = ScanQuery {
            columns: 1,
            lookup: vec![false],
            doubles: Vec::new(),
            lists: Vec::new(),
            filter: None,
            keys: Vec::new(),
            sums: vec![
                Program(vec![Column(0), Month]),
                // a sum that differs if two rows have each other's months
                Program(vec![Column(0), Month, Column(0), Mul]),
                Program(vec![Column(0), Month, DivBy(12), Column(0), Mul, Constant(1), Mul]),
                Program(vec![Column(0), DayOfMonth, Column(0), Mul]),
                Program(vec![Column(0), DayOfYear, Column(0), Mul]),
            ],
            largest: Vec::new(),
        };
        let mut shape = Shape::new(1);
        let (got, _) = scanner.submit(&query, &mut shape, batch).unwrap().wait().unwrap();
        let low = |sums: &[i128]| sums.iter().map(|&s| s as i64).collect::<Vec<_>>();
        assert_eq!(low(&got), low(&reference(&query, &[], &rows)), "from {base}");
    }
}

/// Division rounds down, below 0 too, as a group key and in a sum.
/// Lists of every length up to a few, and long ones, with values at both ends of the numbers there are.
#[test]
fn lists_have_their_values() {
    let Some(gpu) = Gpu::get() else { return };
    let scanner = gpu.scanner();
    let mut random = Random(0x0715_7EED);
    use Op::{Column, In, Not, Or};
    for (length, spread) in (1..=9)
        .map(|n| (n, 12))
        .chain([(100, 300), (5000, 8000), (16_000, 1 << 40)])
    {
        let mut list: Vec<i64> = (0..length).map(|_| (random.next() % spread) as i64 - 6).collect();
        if length % 2 == 0 {
            list[..2].copy_from_slice(&[i64::MIN, i64::MAX]);
        }
        list.sort_unstable();
        list.dedup();
        let query = ScanQuery {
            columns: 1,
            lookup: vec![false],
            // the second starts where the first ends
            lists: vec![list.clone(), vec![-6, 3]],
            filter: Some(Program(vec![Column(0), In(0), Column(0), In(1), Not, Or])),
            sums: vec![Program(vec![Column(0), In(0)]), Program(vec![Column(0), In(1)])],
            ..ScanQuery::default()
        };
        let mut batch = Batch::of(&query);
        let mut rows = Vec::new();
        for count in [VECTOR_ROWS, 333] {
            // half of them from the list, and others beside its values
            let values: Vec<u64> = (0..count)
                .map(|_| {
                    let listed = list[random.next() as usize % list.len()];
                    listed.wrapping_add([0, 0, 1, -1][random.next() as usize % 4]) as u64
                })
                .collect();
            let block = Arc::new([pack(&values, 64), vec![0; 8]].concat());
            let place = scanner.block(&mut batch, &block).unwrap();
            batch.vector(count).unwrap();
            batch.tile(Some(place), 0, 64, 0, 0, false, 0).unwrap();
            rows.extend(values.iter().map(|&v| vec![v as i64]));
        }
        let mut expected = vec![0i128; 4];
        for row in &rows {
            let (first, second) = (list.contains(&row[0]), [-6, 3].contains(&row[0]));
            if first || !second {
                expected[0] += 1;
                expected[1] += i128::from(first);
                expected[2] += i128::from(second);
                expected[3] += 1;
            }
        }
        assert_eq!(reference(&query, &[], &rows), expected);
        let mut shape = Shape::new(1);
        let (got, _) = scanner.submit(&query, &mut shape, batch).unwrap().wait().unwrap();
        assert_eq!(got, expected, "{length} values");
    }
    for lists in [vec![], vec![vec![]], vec![vec![2, 1]], vec![vec![1, 1]]] {
        let query = ScanQuery {
            columns: 1,
            lookup: vec![false],
            lists,
            filter: Some(Program(vec![Column(0), In(0)])),
            ..ScanQuery::default()
        };
        assert!(query.check().is_err());
    }
}

/// Each row a group of its own, so that a decimal the kernel gets wrong is told by its parts.
#[test]
fn each_decimal_is_the_cpus() {
    let Some(gpu) = Gpu::get() else { return };
    let scanner = gpu.scanner();
    let numbers = [
        1,
        2,
        3,
        45,
        125,
        1999,
        65_536,
        999_999,
        4_294_967_297,
        (1 << 53) - 1,
        (1 << 53) + 1,
        i64::MAX as u64,
    ];
    let mut wrong = Vec::new();
    for exponent in 0..=MAX_EXPONENT {
        for factor in 0..=exponent {
            let query = ScanQuery {
                columns: 2,
                lookup: vec![false; 2],
                doubles: vec![true, false],
                keys: vec![Program(vec![Op::Column(1)])],
                sums: vec![Program(vec![Op::Column(0)])],
                ..ScanQuery::default()
            };
            let mut batch = Batch::of(&query);
            let count = numbers.len();
            batch.vector(count).unwrap();
            let place = scanner.block(&mut batch, &Arc::new(pack(&numbers, 64))).unwrap();
            let form = Form::Decimals { factor, exponent };
            batch.double((Some(place), 0), 64, 0, form, None).unwrap();
            batch.tile(None, 0, 0, 0, 0, false, 0).unwrap();
            let keys: Vec<u64> = (0..count as u64).collect();
            let place = scanner.block(&mut batch, &Arc::new(pack(&keys, 7))).unwrap();
            batch.tile(Some(place), 0, 7, 0, 0, false, 0).unwrap();
            let mut shape = Shape::new(2);
            shape.dims = vec![count as u64];
            let (got, _) = scanner.submit(&query, &mut shape, batch).unwrap().wait().unwrap();
            for (at, &number) in numbers.iter().enumerate() {
                let (got, value) = (got[at * 2 + 1] as i64, decimal(number as i64, factor, exponent));
                if got != double_key(value) {
                    let bits = value.to_bits();
                    wrong.push(format!(
                        "{number} * 10^{factor} / 10^{exponent}: {got:#x} for {bits:#x}"
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} are wrong:\n{}", wrong.len(), wrong.join("\n"));
}

/// The GPU's compiler takes the largest programs that pass the checks.
#[test]
fn the_largest_programs_run() {
    use Op::{Add, And, Column, Constant, Ge, Lt, Mul, Ne, Not, Or, Select, Sub};
    fn all(from: i64, to: i64, ops: &mut Vec<Op>) {
        if to - from == 1 {
            return ops.extend([Column(0), Constant(from * 3), Ne]);
        }
        all(from, from + (to - from) / 2, ops);
        all(from + (to - from) / 2, to, ops);
        ops.push(And);
    }
    let Some(gpu) = Gpu::get() else { return };
    let scanner = gpu.scanner();
    let mut wide = Vec::new();
    all(0, (MAX_OPS / 4) as i64, &mut wide);
    let nested = |ops: &[Op]| {
        let more = (0..MAX_NESTED).flat_map(|at| [Constant(at as i64 % 3), ops[at % ops.len()]]);
        Program([Column(0)].into_iter().chain(more).collect())
    };
    let mut sums = vec![
        Program(wide),
        nested(&[And, Or]),
        nested(&[Lt, Ge]),
        nested(&[Add, Sub, Mul, Ne]),
    ];
    sums.push(Program([vec![Column(0)], vec![Not; MAX_NESTED]].concat()));
    let selects = (0..MAX_NESTED).flat_map(|at| [Constant(at as i64), Column(0), Select]);
    sums.push(Program([Column(0)].into_iter().chain(selects).collect()));
    for sum in sums {
        let query = ScanQuery {
            columns: 1,
            lookup: vec![false],
            sums: vec![sum],
            ..ScanQuery::default()
        };
        query.check().unwrap();
        let mut batch = Batch::of(&query);
        let values: Vec<u64> = (0..VECTOR_ROWS as u64).collect();
        let block = Arc::new([pack(&values, 64), vec![0; 8]].concat());
        let place = scanner.block(&mut batch, &block).unwrap();
        batch.vector(VECTOR_ROWS).unwrap();
        batch.tile(Some(place), 0, 64, 0, 0, false, 0).unwrap();
        let rows: Vec<Vec<i64>> = values.iter().map(|&v| vec![v as i64]).collect();
        let (got, _) = scanner
            .submit(&query, &mut Shape::new(1), batch)
            .unwrap()
            .wait()
            .unwrap();
        assert_eq!(got, reference(&query, &[], &rows));
    }
}

#[test]
fn division_rounds_down() {
    let Some(gpu) = Gpu::get() else { return };
    let scanner = gpu.scanner();
    let mut random = Random(0x1CE_B00DA);
    use Op::{Add, Column, Constant, DivBy};
    for (by, base, bits) in [
        (86_400_000_000i64, -3_000_000_000_000i64, 43),
        (3_600_000_000, 1_577_836_800_000_000, 38),
        (1, -5, 4),
        (7, -100, 8),
        (1 << 40, i64::MIN, 64),
        (i64::MAX, i64::MIN, 64),
        (3, i64::MIN, 64),
        (i64::MAX - 1, 0, 63),
        (1 << 62, -1, 63),
    ] {
        let of = |row: i64| row.div_euclid(by);
        let mut batch = Batch::new(1);
        let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
        let mut rows = Vec::new();
        for count in [VECTOR_ROWS, 333] {
            let mut values: Vec<u64> = (0..count).map(|_| random.next() & mask).collect();
            values[..2].copy_from_slice(&[0, mask]);
            let block = Arc::new([pack(&values, bits), vec![0; 8]].concat());
            let place = scanner.block(&mut batch, &block).unwrap();
            batch.vector(count).unwrap();
            batch.tile(Some(place), 0, bits, base, 0, false, 0).unwrap();
            rows.extend(values.iter().map(|&v| vec![base.wrapping_add(v as i64)]));
        }
        let (least, most) = (
            rows.iter().map(|r| of(r[0])).min().unwrap(),
            rows.iter().map(|r| of(r[0])).max().unwrap(),
        );
        // where that is few groups, also by them
        let groups = most.abs_diff(least) + 1;
        let by_group = groups <= 200;
        let quotient = [Column(0), DivBy(by)];
        let query = ScanQuery {
            columns: 1,
            lookup: vec![false],
            doubles: Vec::new(),
            lists: Vec::new(),
            filter: None,
            keys: (by_group.then(|| Program([&quotient[..], &[Constant(least.wrapping_neg()), Add]].concat())))
                .into_iter()
                .collect(),
            sums: vec![Program(quotient.to_vec())],
            largest: Vec::new(),
        };
        let dims = if by_group { vec![groups] } else { Vec::new() };
        let mut shape = Shape::new(1);
        shape.dims.clone_from(&dims);
        let (got, _) = scanner.submit(&query, &mut shape, batch).unwrap().wait().unwrap();
        let low = |sums: &[i128]| sums.iter().map(|&s| s as i64).collect::<Vec<_>>();
        assert_eq!(low(&got), low(&reference(&query, &dims, &rows)), "by {by}");
    }
}
