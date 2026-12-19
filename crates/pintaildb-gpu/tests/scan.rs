//! The generated kernels (`pintaildb_gpu::scan`) against sums the CPU makes of the same values: every width, values
//! that start anywhere in a word, deltas, lookups, masked groups and the threadgroup's table, several batches at once.

use std::sync::Arc;

use pintaildb_gpu::device::Gpu;
use pintaildb_gpu::query::{Op, Program};
use pintaildb_gpu::scan::{Largest, ScanQuery, Shape, VECTOR_ROWS};
use pintaildb_gpu::scanner::Batch;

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
        let of = |l: &Largest| (l.valid.as_ref().is_none_or(|v| v.eval(row) != 0)).then(|| l.value.eval(row));
        let outside = |l: &Largest| of(l).is_some_and(|v| !(1..1 << 32).contains(&v));
        if query.largest.iter().any(outside) {
            continue;
        }
        let at = group * query.per_group();
        sums[at] += 1;
        for (a, sum) in query.sums.iter().enumerate() {
            sums[at + 1 + a] += i128::from(sum.eval(row));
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
            let dims = [groups as u32];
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
/// none, the ends of the 32 bits, and values outside them.
#[test]
fn largest_values_match_the_cpus() {
    let Some(gpu) = Gpu::get() else { return };
    let scanner = gpu.scanner();
    let mut random = Random(0x0DDB_1A5E_5BAD_5EED);
    use Op::{Add, Column, Constant, Ge, Sub};
    for groups in [1u64, 2, 3, 40, 300] {
        for (what, highest) in [
            ("small", 1000),
            ("to the end", u64::from(u32::MAX)),
            ("outside", 1 << 33),
        ] {
            let query = ScanQuery {
                columns: 3,
                lookup: vec![false; 3],
                filter: Some(Program(vec![Column(0), Constant(5), Ge])),
                keys: vec![Program(vec![Column(1)])],
                sums: vec![Program(vec![Column(0)])],
                largest: vec![
                    Largest {
                        value: Program(vec![Column(0)]),
                        valid: None,
                    },
                    // the smallest of column 0, and only of the rows that have one
                    Largest {
                        value: Program(vec![Constant(highest as i64), Column(0), Sub, Constant(1), Add]),
                        valid: Some(Program(vec![Column(2)])),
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
            let dims = [groups as u32];
            let mut shape = Shape::new(3);
            shape.dims = dims.to_vec();
            let (got, _) = scanner.submit(&query, &mut shape, batch).unwrap().wait().unwrap();
            assert_eq!(got, reference(&query, &dims, &rows), "{groups} groups, {what}");
            let counted: i128 = got[..got.len() - 1].iter().step_by(query.per_group()).sum();
            assert_eq!(counted < got[got.len() - 1], what == "outside", "rows outside are told");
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
            filter: Some(Program(vec![Column(1), Constant(60_000), Lt])),
            keys: vec![Program(vec![Column(0)])],
            // the first carries after a few rows of a group
            sums: vec![
                Program(vec![Column(1), Constant(0x7000_0001), Mul]),
                Program(vec![Column(2)]),
            ],
            largest: vec![Largest {
                value: Program(vec![Column(1), Constant(1), Add]),
                valid: None,
            }],
        };
        let dims = [groups as u32];
        let mut shape = Shape::new(3);
        shape.dims = dims.to_vec();
        shape.shared = true;
        let table = scanner.table(&query, shape.groups()).unwrap();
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
        assert_eq!(table.groups(), groups as usize);
        let mut counted = 0;
        for (group, expected) in expected[..expected.len() - 1].chunks(query.per_group()).enumerate() {
            let got: [i128; 4] = [
                view.rows(group).into(),
                view.sum(group, 0).into(),
                view.sum(group, 1).into(),
                view.largest(group, 0).into(),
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
        keys: vec![Program(vec![Op::Column(0)])],
        ..ScanQuery::default()
    };
    let mut shape = Shape::new(1);
    shape.dims = vec![10_000];
    shape.shared = true;
    let table = scanner.table(&query, 10_000).unwrap();
    let mut batch = Batch::new(1);
    batch.vector(5).unwrap();
    batch.tile(None, 0, 0, 77, 0, false, 0).unwrap();
    let pending = scanner.submit_into(&query, &mut shape, batch, Some(&table)).unwrap();
    assert!(table.filled().is_err());
    drop(pending);
}
