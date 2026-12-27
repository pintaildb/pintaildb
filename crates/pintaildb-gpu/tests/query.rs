//! The G1 kernels (`aggregate`, `reduce_partials`) against the CPU, on every device there is: Metal on macOS, every
//! Vulkan device that can import memory elsewhere (none: nothing to test). Bit-packed columns are written by the
//! storage's own writer (`pintaildb_core::storage::bitpacking`), so the kernels are checked against the format as the
//! engine writes it, and the answers against sums of the values the columns were made from.

use pintaildb_core::storage::bitpacking::{self, Kind, Mode};
use pintaildb_gpu::page_aligned;
use pintaildb_gpu::query::{Aggregate, Column, GroupAt, Op, Program, Query, Source, Type};

/// Random numbers, the same in every run.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Memory for the columns of a query, one page-aligned buffer per region.
struct Regions {
    regions: Vec<(Vec<u8>, usize, usize)>,
    used: Vec<usize>,
}

impl Regions {
    fn new(count: usize, bytes: usize) -> Self {
        Self {
            regions: (0..count).map(|_| page_aligned::<u8>(bytes)).collect(),
            used: vec![0; count],
        }
    }

    /// Puts `bytes` in region `r`, on 8 bytes; where they start.
    fn put(&mut self, r: usize, bytes: &[u8]) -> u32 {
        let at = self.used[r].next_multiple_of(8);
        let (vec, offset, len) = &mut self.regions[r];
        assert!(at + bytes.len() <= *len, "region {r} is too small");
        vec[*offset + at..*offset + at + bytes.len()].copy_from_slice(bytes);
        self.used[r] = at + bytes.len();
        at as u32
    }

    fn flat(&mut self, r: usize, ty: Type, values: &[i64]) -> Column {
        let bytes: Vec<u8> = match ty {
            Type::I32 => values.iter().flat_map(|v| (*v as i32).to_le_bytes()).collect(),
            Type::I64 => values.iter().flat_map(|v| v.to_le_bytes()).collect(),
        };
        let offset = self.put(r, &bytes);
        Column {
            ty,
            source: Source::Flat {
                region: r as u32,
                offset,
            },
        }
    }

    /// `values` bit-packed by the storage, its segments in region `r`; also the modes its groups have.
    fn bitpacked(&mut self, r: usize, ty: Type, values: &[i64], mode: Mode) -> (Column, Vec<u32>) {
        let width = ty.bytes();
        let data: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()[..width].to_vec()).collect();
        let valid = vec![true; values.len()];
        let kind = Kind { width, signed: true };
        let groups = bitpacking::groups(&data, &valid, kind, mode, BLOCK).expect("bit-packs");
        let modes = groups.iter().map(|g| g.mode).collect();
        let mut at = Vec::new();
        for (segment, rows) in bitpacking::segments(groups, BLOCK) {
            let offset = self.put(r, &segment);
            at.extend(GroupAt::of_segment(&segment, rows, r as u32, offset).expect("its groups"));
        }
        (
            Column {
                ty,
                source: Source::BitPacked(at),
            },
            modes,
        )
    }

    fn slices(&self) -> Vec<&[u8]> {
        self.regions
            .iter()
            .map(|(vec, offset, len)| &vec[*offset..*offset + *len])
            .collect()
    }
}

const BLOCK: usize = 256 * 1024 - 8;

/// The query's sums on every device, each with the device's name.
#[cfg(target_os = "macos")]
fn on_devices(query: &Query, regions: &Regions) -> Vec<(String, Result<Vec<i128>, String>)> {
    use pintaildb_gpu::metal::{Device, GpuBuffer};
    let device = Device::open().expect("a Metal device");
    let plan = query.plan().expect("a plan");
    let slices = regions.slices();
    let wrapped: Vec<_> = slices.iter().map(|s| device.wrap(s).expect("wraps")).collect();
    let refs: Vec<&dyn GpuBuffer> = wrapped.iter().map(|w| w as &dyn GpuBuffer).collect();
    vec![(device.info().name, device.aggregate(&plan, &refs).map(|(sums, _)| sums))]
}

/// Held while a test has a Vulkan device: NVIDIA's driver takes about 2.6 GB to compile one kernel, and the tests run at
/// the same time.
#[cfg(not(target_os = "macos"))]
static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(not(target_os = "macos"))]
fn on_devices(query: &Query, regions: &Regions) -> Vec<(String, Result<Vec<i128>, String>)> {
    use pintaildb_gpu::vulkan::{Device, GpuBuffer, devices};
    let plan = query.plan().expect("a plan");
    let slices = regions.slices();
    // a test that failed must not fail the others
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    devices()
        .into_iter()
        .filter(|info| info.host_import.is_some() && info.int64)
        .map(|info| {
            let mut device = Device::open(info.index).expect("opens");
            let wrapped: Vec<_> = slices.iter().map(|s| device.wrap(s).expect("imports")).collect();
            let refs: Vec<&dyn GpuBuffer> = wrapped.iter().map(|w| w as &dyn GpuBuffer).collect();
            let sums = device.aggregate(&plan, &refs).map(|(sums, _)| sums);
            (info.name, sums)
        })
        .collect()
}

/// Checks the query on every device against its sums on the CPU.
fn check(what: &str, query: &Query, regions: &Regions, values: &[&[i64]]) {
    let expected = query.reference(values).expect("the CPU's sums");
    for (device, sums) in on_devices(query, regions) {
        let sums = sums.unwrap_or_else(|e| panic!("{what} on {device}: {e}"));
        assert_eq!(sums, expected, "{what} on {device}");
    }
}

/// As [`check`], for values so large that a workgroup's 64-bit partial wraps (beyond what the operator lets through):
/// the low 64 bits of the sums still depend on every bit of every value decoded.
fn check_low_bits(what: &str, query: &Query, regions: &Regions, values: &[&[i64]]) {
    let low = |sums: Vec<i128>| sums.into_iter().map(|s| s as u64).collect::<Vec<_>>();
    let expected = low(query.reference(values).expect("the CPU's sums"));
    for (device, sums) in on_devices(query, regions) {
        let sums = sums.unwrap_or_else(|e| panic!("{what} on {device}: {e}"));
        assert_eq!(low(sums), expected, "{what} on {device}");
    }
}

/// Values in which every group of 2048 is constant, a constant step, or scattered (`span` wide), in turn, so the
/// storage writes CONSTANT, CONSTANT_DELTA and FOR groups.
fn patterned(random: &mut Random, rows: usize, span: u64, ty: Type) -> Vec<i64> {
    let mut values = Vec::with_capacity(rows);
    // within half the type's range, so that a group's spread fits it and the storage can bit-pack it
    let (shift, span) = if ty == Type::I32 {
        (34, span.min(1 << 30))
    } else {
        (3, span.min(1 << 61))
    };
    let narrow = |v: i64| if ty == Type::I32 { v as i32 as i64 } else { v };
    for g in 0..rows.div_ceil(2048) {
        let n = 2048.min(rows - g * 2048);
        let base = random.next() as i64 >> shift;
        let step = random.below(1000) as i64 - 500;
        for i in 0..n as i64 {
            values.push(narrow(match g % 3 {
                0 => base,
                1 => base.wrapping_add(step * i),
                _ => base.wrapping_add(random.below(span) as i64),
            }));
        }
    }
    values
}

fn sum(column: u8) -> Aggregate {
    Aggregate::Sum(Program(vec![Op::Column(column)]))
}

#[test]
fn every_bitpacking_mode_and_width_decodes() {
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    for (rows, span) in [
        (1, 10),
        (255, 1 << 7),
        (2048, 1 << 20),
        (5000, 1 << 31),
        (70_001, u64::MAX),
    ] {
        for ty in [Type::I32, Type::I64] {
            let values = patterned(&mut random, rows, span, ty);
            let mut regions = Regions::new(1, rows * 10 + 4 * BLOCK);
            let (column, modes) = regions.bitpacked(0, ty, &values, Mode::Auto);
            if rows > 4096 {
                for mode in [2, 3, 5] {
                    assert!(modes.contains(&mode), "{rows} rows: mode {mode} in {modes:?}");
                }
            }
            let query = Query {
                rows: rows as u32,
                columns: vec![column],
                aggregates: vec![sum(0), Aggregate::Count],
                ..Default::default()
            };
            check_low_bits(
                &format!("{ty:?}, {rows} rows, span {span}"),
                &query,
                &regions,
                &[&values],
            );
        }
    }
}

#[test]
fn forced_widths_up_to_the_type_decode() {
    // FOR for every group, at the bit widths the values need; the storage stores widths close to the type's as the
    // whole type (29-31 bits of a 32-bit value as 32, 57-63 of a 64-bit one as 64), so those are read too
    let mut random = Random(7);
    for ty in [Type::I32, Type::I64] {
        let top = if ty == Type::I32 { 32 } else { 64 };
        for width in [0u32, 1, 7, 13, 28, 30, 31, 33, 47, 56, 60, 63]
            .into_iter()
            .filter(|w| *w < top)
        {
            let values: Vec<i64> = (0..4100)
                .map(|_| {
                    let bits = random.next() & ((1u64 << width) - 1);
                    (bits as i64) - (1i64 << width.saturating_sub(1)) * i64::from(width > 0)
                })
                .collect();
            let mut regions = Regions::new(1, 4 * BLOCK);
            let (column, modes) = regions.bitpacked(0, ty, &values, Mode::For);
            assert!(modes.iter().all(|m| *m == 5), "{modes:?}");
            let query = Query {
                rows: values.len() as u32,
                columns: vec![column],
                aggregates: vec![sum(0)],
                ..Default::default()
            };
            check_low_bits(&format!("{ty:?} FOR, {width} bits"), &query, &regions, &[&values]);
        }
    }
}

#[test]
fn delta_for_is_refused() {
    let values: Vec<i64> = (0..10_000).map(|i| i * 3 + i % 7).collect();
    let mut regions = Regions::new(1, 4 * BLOCK);
    let (column, modes) = regions.bitpacked(0, Type::I64, &values, Mode::Auto);
    assert!(modes.contains(&4), "sorted values are delta-FOR: {modes:?}");
    let query = Query {
        rows: values.len() as u32,
        columns: vec![column],
        aggregates: vec![sum(0)],
        ..Default::default()
    };
    assert!(query.plan().is_err());
}

/// TPC-H Q1's shape over three regions: a date filter, four groups from a flag column, and sums of products of
/// decimals as scaled integers (24 sums, kept by each thread).
#[test]
fn q1_shaped_query_over_regions() {
    let mut random = Random(42);
    let rows = 300_000;
    let ship: Vec<i64> = (0..rows).map(|_| 8000 + random.below(2600) as i64).collect();
    let flag: Vec<i64> = (0..rows).map(|_| random.below(4) as i64).collect();
    let quantity: Vec<i64> = (0..rows).map(|_| 100 * (1 + random.below(50) as i64)).collect();
    let price: Vec<i64> = (0..rows).map(|_| 90_000 + random.below(10_000_000) as i64).collect();
    let discount: Vec<i64> = (0..rows).map(|_| random.below(11) as i64).collect();
    let tax: Vec<i64> = (0..rows).map(|_| random.below(9) as i64).collect();
    let mut regions = Regions::new(3, 8 * rows as usize + 8 * BLOCK);
    let columns = vec![
        regions.bitpacked(0, Type::I32, &ship, Mode::Auto).0,
        regions.flat(1, Type::I32, &flag),
        regions.bitpacked(1, Type::I64, &quantity, Mode::Auto).0,
        regions.bitpacked(2, Type::I64, &price, Mode::Auto).0,
        regions.bitpacked(2, Type::I64, &discount, Mode::Auto).0,
        regions.flat(0, Type::I64, &tax),
    ];
    let disc_price = vec![Op::Column(3), Op::Constant(100), Op::Column(4), Op::Sub, Op::Mul];
    let mut charge = disc_price.clone();
    charge.extend([Op::Constant(100), Op::Column(5), Op::Add, Op::Mul]);
    let query = Query {
        rows: rows as u32,
        columns,
        filter: Some(Program(vec![Op::Column(0), Op::Constant(10_471), Op::Le])),
        key: Some(Program(vec![Op::Column(1)])),
        groups: 4,
        aggregates: vec![
            sum(2),
            sum(3),
            Aggregate::Sum(Program(disc_price)),
            Aggregate::Sum(Program(charge)),
            sum(4),
            Aggregate::Count,
        ],
    };
    let values: Vec<&[i64]> = vec![&ship, &flag, &quantity, &price, &discount, &tax];
    check("Q1-shaped", &query, &regions, &values);
}

/// Many groups, kept in a table in workgroup memory; a constant column; every comparison and logical op.
#[test]
fn many_groups_and_every_op() {
    let mut random = Random(3);
    let rows = 200_003;
    let a: Vec<i64> = (0..rows).map(|_| random.below(1_000_000) as i64 - 500_000).collect();
    let b: Vec<i64> = (0..rows).map(|_| random.below(1000) as i64).collect();
    let mut regions = Regions::new(1, 16 * rows as usize + 4 * BLOCK);
    let columns = vec![
        regions.bitpacked(0, Type::I32, &a, Mode::Auto).0,
        regions.flat(0, Type::I64, &b),
        Column {
            ty: Type::I64,
            source: Source::Constant(-7),
        },
    ];
    let constant = vec![-7i64; rows as usize];
    // (a < 0 or b >= 990) and not (b == 3) and (a != b) and (a > -400000 or b <= 10 or a + b == 5)
    let filter = vec![
        Op::Column(0),
        Op::Constant(0),
        Op::Lt,
        Op::Column(1),
        Op::Constant(990),
        Op::Ge,
        Op::Or,
        Op::Column(1),
        Op::Constant(3),
        Op::Eq,
        Op::Not,
        Op::And,
        Op::Column(0),
        Op::Column(1),
        Op::Ne,
        Op::And,
        Op::Column(0),
        Op::Constant(-400_000),
        Op::Gt,
        Op::Column(1),
        Op::Constant(10),
        Op::Le,
        Op::Or,
        Op::And,
    ];
    let query = Query {
        rows: rows as u32,
        columns,
        filter: Some(Program(filter)),
        key: Some(Program(vec![Op::Column(1)])),
        groups: 1000,
        aggregates: vec![Aggregate::Sum(Program(vec![
            Op::Column(0),
            Op::Neg,
            Op::Column(2),
            Op::Mul,
        ]))],
    };
    check("1000 groups", &query, &regions, &[&a, &b, &constant]);
}

#[test]
fn a_key_outside_the_groups_is_an_error() {
    let values: Vec<i64> = (0..1000).collect();
    let mut regions = Regions::new(1, 4 * BLOCK);
    let column = regions.flat(0, Type::I32, &values);
    let query = Query {
        rows: 1000,
        columns: vec![column],
        key: Some(Program(vec![Op::Column(0), Op::Constant(100), Op::Sub])),
        groups: 4,
        aggregates: vec![Aggregate::Count],
        ..Default::default()
    };
    for (device, sums) in on_devices(&query, &regions) {
        assert!(sums.is_err(), "{device}: {sums:?}");
    }
}

#[test]
fn no_rows_sum_to_zero() {
    let mut regions = Regions::new(1, BLOCK);
    let column = regions.flat(0, Type::I32, &[1, 2, 3]);
    let query = Query {
        rows: 0,
        columns: vec![column],
        aggregates: vec![sum(0), Aggregate::Count],
        ..Default::default()
    };
    check("no rows", &query, &regions, &[&[]]);
}
