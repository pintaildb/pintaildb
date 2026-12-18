//! A scan, filter and grouped sums whose kernel is generated for the query (`docs/GPU_DESIGN.md`, step G3).
//!
//! A [`ScanQuery`] is the query's shape: its columns, filter, group keys and sums. [`source`] writes the Metal kernel
//! for it. The rows come in batches of *vectors* of up to 2048 rows, and each column of a vector is a [`Tile`]: where
//! its bit-packed values are in a storage block and what to add to them. Every encoding the GPU reads is the same
//! formula, `base + row * delta + packed[row]`, with no bits for constants and no delta for most, so the kernel has no
//! branch on it. Strings of a small dictionary are their packed codes looked up in a table.
//!
//! Two ways to add a row to its group. With few sums in all, every thread keeps those of all groups and adds the row to
//! each group under a mask. With more, they no longer fit its registers, and the kernel gets many times slower at once
//! (§12.5); then a threadgroup keeps one table of sums that its threads add into atomically.

use std::fmt::Write;

use crate::query::{Op, Program};

/// The most rows of a vector.
pub const VECTOR_ROWS: usize = 2048;
/// Threads of a threadgroup, and lanes of a SIMD group (the device is asked for both).
pub const THREADS: usize = 256;
pub const LANES: usize = 32;
/// Sums, of all groups together, up to which each thread keeps its own and adds a row to every group under a mask. With
/// 6 a group, on an M1 Pro, masking was 1.4 times as fast as the table at 1 group and 1.1 at 2, level at 3, 1.6 times as
/// slow at 4 and 6 times as slow at 6.
pub const MAX_MASKED_SLOTS: usize = 16;
/// Sums a threadgroup keeps (64-bit, in its 32 KiB of memory).
pub const MAX_SLOTS: usize = 2048;

/// A query's shape: what its kernel is generated from, besides the widths and group counts of a batch.
#[derive(Debug, Clone, Default)]
pub struct ScanQuery {
    /// how many columns it reads
    pub columns: usize,
    /// per column, whether its packed values are looked up in a table (dictionary codes)
    pub lookup: Vec<bool>,
    pub filter: Option<Program>,
    /// each key's place among its values, from 0
    pub keys: Vec<Program>,
    /// what is added up per group, besides its rows
    pub sums: Vec<Program>,
}

/// What a batch's kernel depends on besides the query.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct Shape {
    /// per key, how many values it has; their product is how many groups
    pub dims: Vec<u32>,
    /// per column, whether a tile has more than 32 bits
    pub wide: Vec<bool>,
    /// per column, whether a tile has a delta
    pub delta: Vec<bool>,
}

impl Shape {
    /// Of `columns` columns, none of which has had a tile yet.
    pub fn new(columns: usize) -> Self {
        Self {
            dims: Vec::new(),
            wide: vec![false; columns],
            delta: vec![false; columns],
        }
    }

    /// Makes it one for a tile of `column` too.
    pub fn add_tile(&mut self, column: usize, bits: u32, delta: i64) {
        self.wide[column] |= bits > 32;
        self.delta[column] |= delta != 0;
    }

    /// Makes it one for the tiles of `other` too. The kernel of a shape also runs batches that need less of it.
    pub fn add(&mut self, other: &Shape) {
        for (own, other) in [(&mut self.wide, &other.wide), (&mut self.delta, &other.delta)] {
            for (own, other) in own.iter_mut().zip(other) {
                *own |= other;
            }
        }
    }

    pub fn groups(&self) -> usize {
        self.dims.iter().map(|&d| d as usize).product()
    }
}

/// A column of a vector: value `row` is `base + row * delta + packed[row]`, wrapping, where `packed[row]` is the `bits`
/// bits from bit `first + row * bits` at `address`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
#[cfg_attr(
    not(target_os = "macos"),
    expect(dead_code, reason = "only Metal runs these kernels so far")
)]
pub(crate) struct Tile {
    pub address: u64,
    pub base: i64,
    pub delta: i64,
    pub bits: u32,
    pub first: u32,
    /// of a lookup, where its table starts
    pub table: u32,
    pub unused: u32,
}

impl ScanQuery {
    /// Slots of a group: its rows, then its sums.
    pub fn per_group(&self) -> usize {
        1 + self.sums.len()
    }

    /// All slots: those of each group, then the rows that passed the filter, which the groups' rows must add up to.
    pub fn slots(&self, groups: usize) -> usize {
        groups * self.per_group() + 1
    }

    /// Whether a thread keeps all the groups' sums.
    pub fn masked(&self, groups: usize) -> bool {
        self.slots(groups) <= MAX_MASKED_SLOTS
    }

    /// An error where the query names what is not there, or goes deeper than the interpreter would.
    pub fn check(&self) -> Result<(), String> {
        if self.columns == 0 || self.columns > 64 || self.lookup.len() != self.columns {
            return Err(format!("{} columns", self.columns));
        }
        for program in self.filter.iter().chain(&self.keys).chain(&self.sums) {
            program.check(self.columns)?;
        }
        Ok(())
    }

    /// The constants of its programs, in the order the kernel numbers them: they are arguments, so that the same
    /// query with other constants has the same kernel.
    pub fn constants(&self) -> Vec<i64> {
        let programs = self.filter.iter().chain(&self.keys).chain(&self.sums);
        let mut constants: Vec<i64> = programs
            .flat_map(|p| &p.0)
            .filter_map(|op| match op {
                Op::Constant(k) => Some(*k),
                _ => None,
            })
            .collect();
        if constants.is_empty() {
            // a buffer has to have something in it
            constants.push(0);
        }
        constants
    }
}

/// `program` as an expression of `ulong`s `c0`, `c1`, ... and constants `k[0]`, `k[1]`, ...
fn expression(program: &Program, constants: &mut usize) -> Result<String, String> {
    let mut stack: Vec<String> = Vec::new();
    for op in &program.0 {
        let value = match op {
            Op::Column(c) => format!("c{c}"),
            Op::Constant(_) => {
                *constants += 1;
                format!("k[{}]", *constants - 1)
            }
            Op::Neg => format!("(0ul - {})", stack.pop().ok_or("an op without operands")?),
            Op::Not => format!("ulong({} == 0)", stack.pop().ok_or("an op without operands")?),
            op => {
                let b = stack.pop().ok_or("an op without operands")?;
                let a = stack.pop().ok_or("an op without operands")?;
                let compare = |sign: &str| format!("ulong(as_type<long>({a}) {sign} as_type<long>({b}))");
                match op {
                    Op::Add => format!("({a} + {b})"),
                    Op::Sub => format!("({a} - {b})"),
                    Op::Mul => format!("({a} * {b})"),
                    Op::Lt => compare("<"),
                    Op::Le => compare("<="),
                    Op::Gt => compare(">"),
                    Op::Ge => compare(">="),
                    Op::Eq => format!("ulong({a} == {b})"),
                    Op::Ne => format!("ulong({a} != {b})"),
                    Op::And => format!("ulong(({a} != 0) & ({b} != 0))"),
                    Op::Or => format!("ulong(({a} != 0) | ({b} != 0))"),
                    Op::Column(_) | Op::Constant(_) | Op::Neg | Op::Not => unreachable!("handled above"),
                }
            }
        };
        stack.push(value);
    }
    match (stack.pop(), stack.is_empty()) {
        (Some(value), true) => Ok(value),
        _ => Err("a program that leaves more or less than a value".into()),
    }
}

const HEAD: &str = "#include <metal_stdlib>
using namespace metal;
struct Tile { device const uint *data; ulong base; ulong delta; uint bits; uint first; uint table; uint unused; };
static inline ulong narrow(Tile t, uint i) {
    uint at = t.first + i * t.bits, shift = at & 31;
    device const uint *p = t.data + (at >> 5);
    ulong x = ulong(p[0]);
    if (shift + t.bits > 32) x |= ulong(p[1]) << 32;
    return (x >> shift) & ((1ul << t.bits) - 1);
}
static inline ulong wide(Tile t, uint i) {
    uint at = t.first + i * t.bits, shift = at & 31;
    device const uint *p = t.data + (at >> 5);
    ulong x = ulong(p[0]) >> shift;
    if (shift + t.bits > 32) x |= ulong(p[1]) << (32 - shift);
    if (shift + t.bits > 64) x |= ulong(p[2]) << (64 - shift);
    return t.bits < 64 ? x & ((1ul << t.bits) - 1) : x;
}
";

/// The name of the generated kernel.
pub const KERNEL: &str = "scan";

/// The Metal source of `query`'s kernel for batches of `shape`.
///
/// Its buffers: the tiles (vector by vector, a tile a column), the rows of each vector, the constants, the lookup
/// tables, the partial sums it writes (per threadgroup its slots, each as two words), and how many vectors there are.
pub fn source(query: &ScanQuery, shape: &Shape) -> Result<String, String> {
    query.check()?;
    let n = query.columns;
    if shape.dims.len() != query.keys.len() || shape.wide.len() != n || shape.delta.len() != n {
        return Err("a shape of another query".into());
    }
    let groups = shape.groups();
    let per_group = query.per_group();
    let slots = query.slots(groups);
    if groups == 0 || slots > MAX_SLOTS {
        return Err(format!("{slots} sums"));
    }
    let masked = query.masked(groups);
    let mut constants = 0;
    let filter = query
        .filter
        .as_ref()
        .map(|f| expression(f, &mut constants))
        .transpose()?;
    let keys = query
        .keys
        .iter()
        .map(|k| expression(k, &mut constants))
        .collect::<Result<Vec<_>, _>>()?;
    let sums = query
        .sums
        .iter()
        .map(|s| expression(s, &mut constants))
        .collect::<Result<Vec<_>, _>>()?;

    let mut s = String::from(HEAD);
    // writing to a String does not fail
    let _ = write!(
        s,
        "kernel void {KERNEL}(device const Tile *tiles [[buffer(0)]], device const uint *rows [[buffer(1)]],
    constant ulong *k [[buffer(2)]], device const uint *tables [[buffer(3)]], device uint *out [[buffer(4)]],
    constant uint &vectors [[buffer(5)]], uint tid [[thread_index_in_threadgroup]],
    uint tg [[threadgroup_position_in_grid]], uint ntg [[threadgroups_per_grid]],
    uint lane [[thread_index_in_simdgroup]], uint simd [[simdgroup_index_in_threadgroup]]) {{
"
    );
    if masked {
        s.push_str("    uint passed = 0;\n");
        for g in 0..groups {
            let _ = writeln!(s, "    uint n{g} = 0;");
            for a in 0..sums.len() {
                let _ = writeln!(s, "    ulong s{g}_{a} = 0;");
            }
        }
    } else {
        let _ = write!(
            s,
            "    threadgroup atomic_uint table[{}];
    for (uint i = tid; i < {0}; i += {THREADS}) atomic_store_explicit(&table[i], 0, memory_order_relaxed);
    threadgroup_barrier(mem_flags::mem_threadgroup);
    uint passed = 0;
",
            2 * slots
        );
    }
    s.push_str("    for (uint v = tg; v < vectors; v += ntg) {\n        uint count = rows[v];\n");
    for c in 0..n {
        let _ = writeln!(s, "        Tile t{c} = tiles[v * {n} + {c}];");
    }
    let _ = writeln!(s, "        for (uint i = tid; i < count; i += {THREADS}) {{");
    for c in 0..n {
        let unpack = if shape.wide[c] { "wide" } else { "narrow" };
        if query.lookup[c] {
            let _ = writeln!(
                s,
                "            ulong c{c} = ulong(tables[t{c}.table + uint({unpack}(t{c}, i))]);"
            );
        } else {
            let delta = if shape.delta[c] {
                format!(" + t{c}.delta * ulong(i)")
            } else {
                String::new()
            };
            let _ = writeln!(s, "            ulong c{c} = t{c}.base{delta} + {unpack}(t{c}, i);");
        }
    }
    let _ = writeln!(
        s,
        "            bool pass = {};",
        filter.map_or("true".into(), |f| format!("{f} != 0"))
    );
    // a key outside its values must not land in another group: the row then is in none, and the counts tell
    let mut stride = groups;
    let mut group = String::from("0u");
    let mut inside = String::from("true");
    for (at, (key, dim)) in keys.iter().zip(&shape.dims).enumerate() {
        stride /= *dim as usize;
        let _ = writeln!(s, "            ulong key{at} = {key};");
        let _ = write!(group, " + uint(key{at}) * {stride}u");
        let _ = write!(inside, " && key{at} < {dim}ul");
    }
    s.push_str("            passed += uint(pass);\n");
    if masked {
        let _ = writeln!(
            s,
            "            bool in = pass && {inside};\n            uint g = {group};"
        );
        for (a, sum) in sums.iter().enumerate() {
            let _ = writeln!(s, "            ulong v{a} = {sum};");
        }
        for g in 0..groups {
            let _ = writeln!(
                s,
                "            {{ bool m = in && g == {g}u; ulong mask = m ? ~0ul : 0ul; n{g} += uint(m);"
            );
            for a in 0..sums.len() {
                let _ = writeln!(s, "              s{g}_{a} += v{a} & mask;");
            }
            s.push_str("            }\n");
        }
    } else {
        let _ = writeln!(
            s,
            "            if (!(pass && {inside})) continue;
            uint at = ({group}) * {};
            atomic_fetch_add_explicit(&table[at], 1u, memory_order_relaxed);",
            2 * per_group
        );
        for (a, sum) in sums.iter().enumerate() {
            let low = 2 * (1 + a);
            let _ = writeln!(
                s,
                "            {{ ulong x = {sum}; uint low = uint(x);
              uint old = atomic_fetch_add_explicit(&table[at + {low}], low, memory_order_relaxed);
              atomic_fetch_add_explicit(&table[at + {}], uint(x >> 32) + (old + low < old ? 1u : 0u), \
                 memory_order_relaxed); }}",
                low + 1
            );
        }
    }
    s.push_str("        }\n    }\n");
    let total = slots - 1;
    if masked {
        // each SIMD group adds its lanes up in parts of at most 22 bits, which 32 lanes cannot overflow
        let simds = THREADS / LANES;
        let _ = writeln!(s, "    threadgroup ulong sums[{}];", simds * slots);
        let mut count = |name: &str, slot: usize| {
            let _ = writeln!(
                s,
                "    {{ uint x = simd_sum({name}); if (lane == 0) sums[simd * {slots} + {slot}] = ulong(x); }}"
            );
        };
        count("passed", total);
        for g in 0..groups {
            count(&format!("n{g}"), g * per_group);
        }
        for g in 0..groups {
            for a in 0..sums.len() {
                let slot = g * per_group + 1 + a;
                let _ = writeln!(
                    s,
                    "    {{ ulong x = s{g}_{a}; uint p = simd_sum(uint(x) & 0x3FFFFFu), q = simd_sum(uint(x >> 22) & \
                     0x1FFFFFu), r = simd_sum(uint(x >> 43));
      if (lane == 0) sums[simd * {slots} + {slot}] = ulong(p) + (ulong(q) << 22) + (ulong(r) << 43); }}"
                );
            }
        }
        let _ = write!(
            s,
            "    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint i = tid; i < {slots}; i += {THREADS}) {{
        ulong x = 0;
        for (uint j = 0; j < {simds}; j++) x += sums[j * {slots} + i];
        out[2 * (tg * {slots} + i)] = uint(x);
        out[2 * (tg * {slots} + i) + 1] = uint(x >> 32);
    }}
}}
"
        );
    } else {
        let _ = write!(
            s,
            "    atomic_fetch_add_explicit(&table[{}], passed, memory_order_relaxed);
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint i = tid; i < {}; i += {THREADS})
        out[tg * {1} + i] = atomic_load_explicit(&table[i], memory_order_relaxed);
}}
",
            2 * total,
            2 * slots
        );
    }
    Ok(s)
}
