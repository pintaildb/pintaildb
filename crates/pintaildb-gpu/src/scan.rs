//! A scan, filter and grouped sums whose kernel is generated for the query (`docs/GPU_DESIGN.md`, step G3).
//!
//! A [`ScanQuery`] is the query's shape: its columns, filter, group keys and sums. [`source`] writes the Metal kernel
//! for it. The rows come in batches of *vectors* of up to 2048 rows, and each column of a vector is a [`Tile`]: where
//! its bit-packed values are in a storage block and what to add to them. Every encoding the GPU reads is the same
//! formula, `base + row * delta + packed[row]`, with no bits for constants and no delta for most, so the kernel has no
//! branch on it. Values stored as differences to the value before are the same formula with the sum of the packed values
//! up to the row's instead of the row's own ([`Running`]). Of values stored once for a run of rows, a row takes the packed
//! value of its run, which a bitmap of where runs start tells ([`Tile::runs`]). Strings of a small dictionary are their packed codes looked up in a table.
//!
//! Besides sums there are largest values ([`Largest`]), of 32 bits: an M1's threadgroups have no atomic maximum of 64.
//!
//! Three ways to add a row to its group. With few sums in all, every thread keeps those of all groups and adds the row to
//! each group under a mask. With more, they no longer fit its registers, and the kernel gets many times slower at once
//! (§12.5); then a threadgroup keeps one table of sums that its threads add into atomically. Where that does not fit the
//! threadgroup's memory either, all threads of all batches add into one table in the memory the CPU shares
//! ([`Shape::shared`], §12.12).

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
    /// what is kept the largest of per group
    pub largest: Vec<Largest>,
}

/// The largest value of a group's rows, of those that have one; 0 where none has. Values are 1 to 2^32 - 1: a row with
/// another is put in no group, as one whose key is outside its values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Largest {
    pub value: Program,
    /// whether the row has a value (not 0), if not all have
    pub valid: Option<Program>,
}

/// Whether a kernel adds up the packed values of a column before it uses them, for tiles stored as differences. Then each
/// SIMD group takes vectors of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Running {
    #[default]
    No,
    /// differences of at most [`NARROW_RUNNING_BITS`] bits, whose sums fit 32 bits
    Narrow,
    Wide,
}

/// 2048 values of so many bits add up to less than 2^32.
const NARROW_RUNNING_BITS: u32 = 21;

/// What a batch's kernel depends on besides the query.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct Shape {
    /// per key, how many values it has; their product is how many groups
    pub dims: Vec<u32>,
    /// per column, whether a tile has more than 32 bits
    pub wide: Vec<bool>,
    /// per column, whether a tile has a delta
    pub delta: Vec<bool>,
    /// per column, what its tiles of differences need
    pub running: Vec<Running>,
    /// per column, whether a tile has runs
    pub runs: Vec<bool>,
    /// whether all batches add into one table of all groups (`batch::GroupTable`), rather than each threadgroup into its own
    pub shared: bool,
}

impl Shape {
    /// Of `columns` columns, none of which has had a tile yet.
    pub fn new(columns: usize) -> Self {
        Self {
            dims: Vec::new(),
            wide: vec![false; columns],
            delta: vec![false; columns],
            running: vec![Running::No; columns],
            runs: vec![false; columns],
            shared: false,
        }
    }

    /// Makes it one for a tile of `column` too, whose packed values are differences if `running`.
    pub fn add_tile(&mut self, column: usize, bits: u32, delta: i64, running: bool) {
        // no bits add up to nothing
        if running && bits > 0 {
            let needs = if bits > NARROW_RUNNING_BITS {
                Running::Wide
            } else {
                Running::Narrow
            };
            self.running[column] = self.running[column].max(needs);
        }
        self.wide[column] |= bits > 32;
        self.delta[column] |= delta != 0;
    }

    /// Makes it one for the tiles of `other` too. The kernel of a shape also runs batches that need less of it.
    pub fn add(&mut self, other: &Shape) {
        for (own, other) in [
            (&mut self.wide, &other.wide),
            (&mut self.delta, &other.delta),
            (&mut self.runs, &other.runs),
        ] {
            for (own, other) in own.iter_mut().zip(other) {
                *own |= other;
            }
        }
        for (own, other) in self.running.iter_mut().zip(&other.running) {
            *own = (*own).max(*other);
        }
    }

    /// Vectors a threadgroup should have at least: 16 rows a thread, or reducing the sums costs more than the rows
    /// (`query::ROWS_PER_THREAD`); and where each SIMD group has its own, one for each.
    #[cfg(target_os = "macos")]
    pub(crate) fn vectors_per_threadgroup(&self) -> usize {
        if self.running.iter().all(|&r| r == Running::No) {
            2
        } else {
            SIMDS
        }
    }

    /// An error where it is not one of `query`'s batches.
    pub(crate) fn check(&self, query: &ScanQuery) -> Result<(), String> {
        let n = query.columns;
        let columns = [self.wide.len(), self.delta.len(), self.running.len(), self.runs.len()];
        if self.dims.len() != query.keys.len() || columns != [n; 4] {
            return Err("a shape of another query".into());
        }
        for c in (0..n).filter(|&c| query.lookup[c]) {
            if self.running[c] != Running::No {
                return Err("codes stored as differences".into());
            }
            if self.runs[c] {
                // their tile has one place for where the table starts and how many runs there are
                return Err("codes stored as runs".into());
            }
        }
        Ok(())
    }

    pub fn groups(&self) -> usize {
        self.dims.iter().map(|&d| d as usize).product()
    }
}

/// A column of a vector: value `row` is `base + row * delta + packed[row]`, wrapping, where `packed[row]` is the `bits`
/// bits from bit `first + row * bits` at `address`; with `running`, all of `packed[0..=row]` added up.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Tile {
    pub address: u64,
    pub base: i64,
    pub delta: i64,
    pub bits: u32,
    pub first: u32,
    /// of a lookup, where its table starts; with `runs`, the last of the packed values
    pub table: u32,
    /// 0 or 1
    pub running: u32,
    /// 0, or where words say which run each row is in, whose packed value it has: two for every 32 rows, a bit for each
    /// that starts a run and how many runs start before them
    pub runs: u64,
}

impl ScanQuery {
    /// Slots of a group: its rows, then its sums, then its largest values.
    pub fn per_group(&self) -> usize {
        1 + self.sums.len() + self.largest.len()
    }

    /// Puts together two values of slot `slot` of a group.
    pub fn combine(&self, slot: usize, a: i128, b: i128) -> i128 {
        if slot > self.sums.len() { a.max(b) } else { a + b }
    }

    /// Its programs, in the order the kernel has them.
    fn programs(&self) -> impl Iterator<Item = &Program> {
        let largest = self.largest.iter().flat_map(|l| [&l.value].into_iter().chain(&l.valid));
        self.filter.iter().chain(&self.keys).chain(&self.sums).chain(largest)
    }

    /// All slots: those of each group, then the rows that passed the filter, which the groups' rows must add up to.
    pub fn slots(&self, groups: usize) -> usize {
        groups * self.per_group() + 1
    }

    /// Words of a group in a table of [`Shape::shared`]: its rows, then two for each sum, then one for each largest value.
    pub fn shared_words(&self) -> usize {
        1 + 2 * self.sums.len() + self.largest.len()
    }

    /// Words of such a table: after the groups', how many rows that passed the filter are in none.
    pub fn shared_table(&self, groups: usize) -> Option<usize> {
        // the kernel counts them in 32 bits
        let words = groups.checked_mul(self.shared_words())?.checked_add(1)?;
        u32::try_from(words).is_ok().then_some(words)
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
        for program in self.programs() {
            program.check(self.columns)?;
        }
        Ok(())
    }

    /// The constants of its programs, in the order the kernel numbers them: they are arguments, so that the same
    /// query with other constants has the same kernel.
    pub fn constants(&self) -> Vec<i64> {
        let mut constants: Vec<i64> = self
            .programs()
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
struct Tile { device const uint *data; ulong base; ulong delta; uint bits; uint first; uint table; uint running;
    device const uint2 *runs; };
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
static inline uint run(Tile t, uint i) {
    if (t.runs == nullptr) return i;
    uint2 word = t.runs[i >> 5];
    return min(word.y + popcount(word.x << (31 - (i & 31))) - 1, t.table);
}
static inline ulong upto(ulong x) {
    return ulong(simd_prefix_inclusive_sum(uint(x) & 0x3FFFFFu))
        + (ulong(simd_prefix_inclusive_sum(uint(x >> 22) & 0x1FFFFFu)) << 22)
        + (ulong(simd_prefix_inclusive_sum(uint(x >> 43))) << 43);
}
";

/// Which of the packed values of column `c` row `i` has.
fn place_of_row(shape: &Shape, c: usize) -> String {
    if shape.runs[c] {
        format!("run(t{c}, i)")
    } else {
        "i".into()
    }
}

/// SIMD groups of a threadgroup.
const SIMDS: usize = THREADS / LANES;

/// Opens the loop over a vector's rows in a kernel with `running` columns, where each SIMD group has vectors of its own: so
/// what comes before its 32 rows is the sum it had after the 32 before. `live` are the rows `i` before `count` (the other
/// lanes read row 0). `r0`, `r1`, ... are the running sums of the columns, or the packed values alone in tiles that are of no
/// differences.
fn running_head(s: &mut String, shape: &Shape, running: &[usize]) {
    let word = |c: usize| match shape.running[c] {
        Running::Wide => "ulong",
        _ => "uint",
    };
    for &c in running {
        let _ = writeln!(s, "        {} carry{c} = 0;", word(c));
    }
    let _ = writeln!(
        s,
        "        for (uint start = 0; start < count; start += {LANES}) {{
            bool live = start + lane < count; uint i = live ? start + lane : 0;"
    );
    for &c in running {
        let unpack = if shape.wide[c] { "wide" } else { "narrow" };
        let (prefix, last) = match shape.running[c] {
            // Metal hands 32 bits from lane to lane
            Running::Wide => (
                "upto",
                format!("as_type<ulong>(simd_broadcast(as_type<uint2>(sum{c}), {}))", LANES - 1),
            ),
            _ => (
                "simd_prefix_inclusive_sum",
                format!("simd_broadcast(sum{c}, {})", LANES - 1),
            ),
        };
        let _ = writeln!(
            s,
            "            {0} d{c} = live ? {0}({unpack}(t{c}, {1})) : 0;
            {0} sum{c} = carry{c} + {prefix}(d{c}); carry{c} = {last};
            ulong r{c} = t{c}.running ? ulong(sum{c}) : ulong(d{c});",
            word(c),
            place_of_row(shape, c)
        );
    }
}

/// The name of the generated kernel.
pub const KERNEL: &str = "scan";

/// The Metal source of `query`'s kernel for batches of `shape`.
///
/// Its buffers: the tiles (vector by vector, a tile a column), the rows of each vector, the constants, the lookup
/// tables, the partial sums it writes (per threadgroup its slots, each as two words) or the table of all groups
/// ([`Shape::shared`]), how many vectors there are, and for such a table which groups to add to: the first, and how many.
pub fn source(query: &ScanQuery, shape: &Shape) -> Result<String, String> {
    query.check()?;
    let n = query.columns;
    shape.check(query)?;
    let running: Vec<usize> = (0..n).filter(|&c| shape.running[c] != Running::No).collect();
    let groups = shape.groups();
    let per_group = query.per_group();
    let slots = query.slots(groups);
    if groups == 0 || (!shape.shared && slots > MAX_SLOTS) {
        return Err(format!("{slots} sums"));
    }
    let shared_table = query.shared_table(groups).ok_or_else(|| format!("{groups} groups"))?;
    let masked = !shape.shared && query.masked(groups);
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
    let mut largest = Vec::new();
    for l in &query.largest {
        let value = expression(&l.value, &mut constants)?;
        let valid = l.valid.as_ref().map(|v| expression(v, &mut constants)).transpose()?;
        largest.push((value, valid));
    }

    let mut s = String::from(HEAD);
    // writing to a String does not fail
    let _ = write!(
        s,
        "kernel void {KERNEL}(device const Tile *tiles [[buffer(0)]], device const uint *rows [[buffer(1)]],
    constant ulong *k [[buffer(2)]], device const uint *tables [[buffer(3)]], device {} [[buffer(4)]],
    constant uint &vectors [[buffer(5)]], constant uint2 &range [[buffer(6)]], uint tid [[thread_index_in_threadgroup]],
    uint tg [[threadgroup_position_in_grid]], uint ntg [[threadgroups_per_grid]],
    uint lane [[thread_index_in_simdgroup]], uint simd [[simdgroup_index_in_threadgroup]]) {{
",
        if shape.shared {
            "atomic_uint *table"
        } else {
            "uint *out"
        }
    );
    if masked {
        s.push_str("    uint passed = 0;\n");
        for g in 0..groups {
            let _ = writeln!(s, "    uint n{g} = 0;");
            for a in 0..sums.len() {
                let _ = writeln!(s, "    ulong s{g}_{a} = 0;");
            }
            for a in 0..largest.len() {
                let _ = writeln!(s, "    uint m{g}_{a} = 0;");
            }
        }
    } else if shape.shared {
        s.push_str("    uint passed = 0, found = 0;\n");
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
    if running.is_empty() {
        s.push_str("    for (uint v = tg; v < vectors; v += ntg) {\n");
    } else {
        let _ = writeln!(
            s,
            "    for (uint v = tg * {SIMDS} + simd; v < vectors; v += ntg * {SIMDS}) {{"
        );
    }
    s.push_str("        uint count = rows[v];\n");
    for c in 0..n {
        let _ = writeln!(s, "        Tile t{c} = tiles[v * {n} + {c}];");
    }
    if running.is_empty() {
        let _ = writeln!(s, "        for (uint i = tid; i < count; i += {THREADS}) {{");
    } else {
        running_head(&mut s, shape, &running);
    }
    for c in 0..n {
        let unpack = if shape.wide[c] { "wide" } else { "narrow" };
        let at = place_of_row(shape, c);
        if query.lookup[c] {
            let _ = writeln!(
                s,
                "            ulong c{c} = ulong(tables[t{c}.table + uint({unpack}(t{c}, {at}))]);"
            );
        } else {
            let delta = if shape.delta[c] {
                format!(" + t{c}.delta * ulong(i)")
            } else {
                String::new()
            };
            let packed = match shape.running[c] {
                Running::No => format!("{unpack}(t{c}, {at})"),
                // `running_head` has it
                _ => format!("r{c}"),
            };
            let _ = writeln!(s, "            ulong c{c} = t{c}.base{delta} + {packed};");
        }
    }
    let _ = writeln!(
        s,
        "            bool pass = {}{};",
        filter.map_or("true".into(), |f| format!("{f} != 0")),
        if running.is_empty() { "" } else { " && live" }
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
    for (a, (value, valid)) in largest.iter().enumerate() {
        let valid = valid.as_ref().map_or("true".into(), |v| format!("{v} != 0"));
        // 0 wraps to far outside
        let _ = writeln!(
            s,
            "            ulong x{a} = {value}; bool has{a} = {valid}; uint m{a} = has{a} ? uint(x{a}) : 0;"
        );
        let _ = write!(inside, " && !(has{a} && x{a} - 1 >= 0xFFFFFFFFul)");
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
            for a in 0..largest.len() {
                let _ = writeln!(s, "              m{g}_{a} = max(m{g}_{a}, m{a} & uint(mask));");
            }
            s.push_str("            }\n");
        }
    } else if shape.shared {
        let _ = writeln!(
            s,
            "            if (!(pass && {inside})) continue;
            found += 1;
            uint g = {group};
            if (g - range.x >= range.y) continue;
            uint at = g * {};
            atomic_fetch_add_explicit(&table[at], 1u, memory_order_relaxed);",
            query.shared_words()
        );
        for (a, sum) in sums.iter().enumerate() {
            let low = 1 + 2 * a;
            // most sums are of small values, whose high words are 0: one atomic addition less
            let _ = writeln!(
                s,
                "            {{ ulong x = {sum}; uint low = uint(x);
              uint old = atomic_fetch_add_explicit(&table[at + {low}], low, memory_order_relaxed);
              uint high = uint(x >> 32) + (old + low < old ? 1u : 0u);
              if (high != 0) atomic_fetch_add_explicit(&table[at + {}], high, memory_order_relaxed); }}",
                low + 1
            );
        }
        for a in 0..largest.len() {
            let _ = writeln!(
                s,
                "            atomic_fetch_max_explicit(&table[at + {}], m{a}, memory_order_relaxed);",
                1 + 2 * sums.len() + a
            );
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
        for a in 0..largest.len() {
            let _ = writeln!(
                s,
                "            atomic_fetch_max_explicit(&table[at + {}], m{a}, memory_order_relaxed);",
                2 * (1 + sums.len() + a)
            );
        }
    }
    s.push_str("        }\n    }\n");
    let total = slots - 1;
    if masked {
        // each SIMD group adds its lanes up in parts of at most 22 bits, which 32 lanes cannot overflow
        let simds = SIMDS;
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
            for a in 0..largest.len() {
                let slot = g * per_group + 1 + sums.len() + a;
                let _ = writeln!(
                    s,
                    "    {{ uint x = simd_max(m{g}_{a}); if (lane == 0) sums[simd * {slots} + {slot}] = ulong(x); }}"
                );
            }
        }
        let add = if largest.is_empty() {
            "x += y".into()
        } else {
            let first = 1 + sums.len();
            format!("x = i < {total} && i % {per_group} >= {first} ? max(x, y) : x + y")
        };
        let _ = write!(
            s,
            "    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint i = tid; i < {slots}; i += {THREADS}) {{
        ulong x = 0;
        for (uint j = 0; j < {simds}; j++) {{ ulong y = sums[j * {slots} + i]; {add}; }}
        out[2 * (tg * {slots} + i)] = uint(x);
        out[2 * (tg * {slots} + i) + 1] = uint(x >> 32);
    }}
}}
"
        );
    } else if shape.shared {
        let _ = write!(
            s,
            "    if (passed != found && range.x == 0) atomic_fetch_add_explicit(&table[{}], passed - found, memory_order_relaxed);
}}
",
            shared_table - 1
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
