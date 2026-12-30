//! The kernel of a [`ScanQuery`] in WGSL, for Vulkan (`docs/GPU_DESIGN.md`, step G4). It computes what the Metal one of
//! [`crate::scan`] does, with less to build on:
//!
//! - There are no addresses. A [`crate::scan::Tile`]'s address is a buffer (its high 32 bits) and a byte in it, and the kernel
//!   has an array of buffers. Buffer 0 holds nothing of the batch's, so address 0 is nowhere, as on Metal.
//! - How many lanes a subgroup has differs between devices (4 to 128), and can between kernels of one, so it uses none of
//!   their operations: threads add their sums into the workgroup's table, and differences are added up over a vector's rows
//!   through workgroup memory.

use std::fmt::Write;

use crate::query::{Op, Program};
use crate::scan::{
    DOUBLE_ROWS, MAX_EXPONENT, MAX_SLOTS, Running, ScanQuery, Scramble, Shape, THREADS, VECTOR_ROWS, largest_at,
    powers_of_ten, unpack_doubles,
};

/// The bindings: the tiles (vector by vector, a tile a column); how many vectors there are, then the rows of each; the
/// constants; the lookup tables; the partial sums it writes (per workgroup its slots, each as two words), or the table all
/// batches share; what it counts of a batch for a hash table (`scan::COUNTS`); and the array of buffers that tiles point into.
/// After the vectors' rows come the bits of how many places a hash table has.
pub const TILES: u32 = 0;
pub const ROWS: u32 = 1;
pub const CONSTANTS: u32 = 2;
pub const TABLES: u32 = 3;
pub const OUT: u32 = 4;
pub const COUNTS: u32 = 5;
pub const BUFFERS: u32 = 6;

/// Rows of a vector each thread takes, where differences are added up.
const ROWS_PER_THREAD: usize = VECTOR_ROWS / THREADS;

const HEAD: &str = "struct Tile { at: u32, buffer: u32, base: u64, delta: u64, bits: u32, first: u32, lookup: u32,
    form: u32, runs_at: u32, runs_buffer: u32, }
struct Words { w: array<u32>, }
@group(0) @binding(0) var<storage, read> tiles: array<Tile>;
@group(0) @binding(1) var<storage, read> rows: array<u32>;
@group(0) @binding(2) var<storage, read> k: array<u64>;
@group(0) @binding(3) var<storage, read> lookups: array<u32>;
fn mulhi(a: u64, b: u64) -> u64 {
    let half = 0xfffffffflu;
    let one = (a >> 32u) * (b & half) + (((a & half) * (b & half)) >> 32u);
    let two = (a & half) * (b >> 32u) + (one & half);
    return (a >> 32u) * (b >> 32u) + (one >> 32u) + (two >> 32u);
}
fn one_of(x: u64, first: u32, length: u32) -> u64 {
    // the last value that is not above x, of a sorted list
    var at = first; var count = length;
    while (count > 1u) {
        let half_of = count / 2u;
        if (bitcast<i64>(k[at + half_of]) <= bitcast<i64>(x)) { at = at + half_of; }
        count = count - half_of;
    }
    return select(0lu, 1lu, k[at] == x);
}
fn divided(x: u64, by: u64, inverse: u64) -> u64 {
    let below = bitcast<i64>(x) < 0li;
    let n = select(x, ~x, below);
    let less = mulhi(n, inverse);
    let q = less + select(0lu, 1lu, n - less * by >= by);
    return select(q, ~q, below);
}
fn from_march(days: u64) -> vec2<u32> {
    let z = u32(days & 0xfffffffflu) + 719468u;
    let era = z / 146097u;
    let day = z - era * 146097u;
    let year = (day - day / 1460u + day / 36524u - day / 146096u) / 365u;
    let of_year = day - (365u * year + year / 4u - year / 100u);
    return vec2<u32>(era * 400u + year, of_year);
}
fn month_of(days: u64) -> u64 {
    let at = from_march(days);
    return u64(at.x * 12u + (5u * at.y + 2u) / 153u + 2u);
}
fn day_of_month(days: u64) -> u64 {
    let of_year = from_march(days).y;
    return u64(of_year - (153u * ((5u * of_year + 2u) / 153u) + 2u) / 5u + 1u);
}
fn day_of_year(days: u64) -> u64 {
    let at = from_march(days);
    let leap = at.x % 4u == 0u && (at.x % 100u != 0u || at.x % 400u == 0u);
    return u64(select(at.y + 60u + select(0u, 1u, leap), at.y - 305u, at.y >= 306u));
}
fn narrow(t: Tile, i: u32) -> u64 {
    let at = t.first + i * t.bits; let shift = at & 31u; let p = (t.at >> 2u) + (at >> 5u);
    var x = u64(buffers[t.buffer].w[p]);
    if (shift + t.bits > 32u) { x = x | (u64(buffers[t.buffer].w[p + 1u]) << 32u); }
    return (x >> shift) & ((1lu << t.bits) - 1lu);
}
fn wide(t: Tile, i: u32) -> u64 {
    let at = t.first + i * t.bits; let shift = at & 31u; let p = (t.at >> 2u) + (at >> 5u);
    var x = u64(buffers[t.buffer].w[p]) >> shift;
    if (shift + t.bits > 32u) { x = x | (u64(buffers[t.buffer].w[p + 1u]) << (32u - shift)); }
    if (shift + t.bits > 64u) { x = x | (u64(buffers[t.buffer].w[p + 2u]) << (64u - shift)); }
    if (t.bits < 64u) { x = x & ((1lu << t.bits) - 1lu); }
    return x;
}
fn run_of(t: Tile, i: u32) -> u32 {
    if (t.runs_buffer == 0u) { return i; }
    let p = (t.runs_at >> 2u) + 2u * (i >> 5u);
    let starts = countOneBits(buffers[t.runs_buffer].w[p] << (31u - (i & 31u)));
    return min(buffers[t.runs_buffer].w[p + 1u] + starts - 1u, t.lookup);
}
fn add(at: u32, x: u64) {
    let low = u32(x);
    var high = u32(x >> 32u);
    // a row that a condition leaves out adds nothing
    if (low != 0u) {
        let old = atomicAdd(&table[at], low);
        high = high + select(0u, 1u, old + low < old);
    }
    if (high != 0u) { atomicAdd(&table[at + 1u], high); }
}
";

/// As `DOUBLES` of [`crate::scan`].
const DOUBLES: &str = "fn rounded(exponent: u64, x: u64, more: bool) -> u64 {
    let rest = x & 0x7FFlu; let q = x >> 11u;
    return (exponent << 52u) + q + select(0lu, 1lu, rest > 0x400lu || (rest == 0x400lu && (more || (q & 1lu) != 0lu)));
}
fn times(a: u64, b: u64) -> u64 {
    let x = (a << 11u) | (1lu << 63u); let y = (b << 11u) | (1lu << 63u);
    var high = mulhi(x, y); var low = x * y;
    var exponent = (a >> 52u) + (b >> 52u) - 1023lu;
    // doubled by adding: NVIDIA's compiler (595.112) makes 0 of the high word where both are shifted
    if ((high >> 63u) == 0lu) { high = high + high + (low >> 63u); low = low + low; exponent = exponent - 1lu; }
    return rounded(exponent, high, low != 0lu);
}
fn zeros_of(x: u64) -> u32 {
    let high = u32(x >> 32u);
    if (high != 0u) { return countLeadingZeros(high); }
    return 32u + countLeadingZeros(u32(x & 0xfffffffflu));
}
fn decimal(x: u64, powers: u32) -> u64 {
    if (x == 0lu) { return 0lu; }
    let below = (x >> 63u) != 0lu;
    var size = select(x, 0lu - x, below);
    let fits = size <= FITTING[powers & 0xFFu];
    if (fits) { size = size * WHOLE[powers & 0xFFu]; }
    let zeros = zeros_of(size);
    var y = rounded(1085lu - u64(zeros), size << zeros, false);
    if (!fits) { y = times(y, TENS[powers & 0xFFu]); }
    y = times(y, TENTHS[powers >> 8u]);
    return select(y, 0lu - y, below);
}
fn key_of(bits: u64) -> u64 {
    let size = (bits << 1u) >> 1u;
    if (size > 0x7FF0000000000000lu) { return 0x7FF8000000000000lu; }
    return select(size, 0lu - size, (bits >> 63u) != 0lu);
}
fn number(t: Tile, i: u32) -> u64 {
    if (t.form == 1u) {
        if (t.runs_buffer != 0u) {
            let p = t.runs_at >> 2u; let word = buffers[t.runs_buffer].w[p + 2u * (i >> 5u)];
            if ((word >> (i & 31u) & 1u) != 0u) {
                let before = buffers[t.runs_buffer].w[p + 2u * (i >> 5u) + 1u];
                let at = p + 2u * (31u + before + countOneBits(word << (31u - (i & 31u))));
                return u64(buffers[t.runs_buffer].w[at]) | (u64(buffers[t.runs_buffer].w[at + 1u]) << 32u);
            }
        }
        return decimal(t.base + UNPACK(t, i), t.lookup);
    }
    let x = t.base + UNPACK(t, run_of(t, i));
    return select(x, key_of(x), t.form == 2u);
}
";

/// `program` as an expression of `u64`s `c0`, `c1`, ... and constants `k[0]`, `k[1]`, ...
fn expression(program: &Program, constants: &mut usize) -> Result<String, String> {
    let mut stack: Vec<String> = Vec::new();
    for op in &program.0 {
        let mut pop = || stack.pop().ok_or("an op without operands");
        let truth = |condition: String| format!("select(0lu, 1lu, {condition})");
        let value = match op {
            Op::Column(c) => format!("c{c}"),
            Op::Constant(_) => {
                *constants += 1;
                format!("k[{}]", *constants - 1)
            }
            Op::Neg => format!("(0lu - {})", pop()?),
            Op::Not => truth(format!("{} == 0lu", pop()?)),
            Op::DivBy(_) => {
                *constants += 2;
                format!("divided({}, k[{}], k[{}])", pop()?, *constants - 2, *constants - 1)
            }
            Op::Month => format!("month_of({})", pop()?),
            Op::DayOfMonth => format!("day_of_month({})", pop()?),
            Op::DayOfYear => format!("day_of_year({})", pop()?),
            Op::In(_) => {
                *constants += 2;
                let of = pop()?;
                format!("one_of({of}, u32(k[{}]), u32(k[{}]))", *constants - 2, *constants - 1)
            }
            Op::Select => {
                let (chosen, then, otherwise) = (pop()?, pop()?, pop()?);
                format!("select({otherwise}, {then}, {chosen} != 0lu)")
            }
            op => {
                let (b, a) = (pop()?, pop()?);
                let compare = |sign: &str| truth(format!("bitcast<i64>({a}) {sign} bitcast<i64>({b})"));
                match op {
                    Op::Add => format!("({a} + {b})"),
                    Op::Sub => format!("({a} - {b})"),
                    Op::Mul => format!("({a} * {b})"),
                    Op::Lt => compare("<"),
                    Op::Le => compare("<="),
                    Op::Gt => compare(">"),
                    Op::Ge => compare(">="),
                    Op::Eq => truth(format!("{a} == {b}")),
                    Op::Ne => truth(format!("{a} != {b}")),
                    Op::And => truth(format!("({a} != 0lu) & ({b} != 0lu)")),
                    Op::Or => truth(format!("({a} != 0lu) | ({b} != 0lu)")),
                    Op::Column(_)
                    | Op::Constant(_)
                    | Op::Neg
                    | Op::Not
                    | Op::DivBy(_)
                    | Op::Month
                    | Op::DayOfMonth
                    | Op::DayOfYear
                    | Op::In(_)
                    | Op::Select => {
                        unreachable!("handled above")
                    }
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

/// The bytes of workgroup memory the kernel of `query` for batches of `shape` takes.
pub fn workgroup_bytes(query: &ScanQuery, shape: &Shape) -> usize {
    let running = shape.running.iter().map(|r| match r {
        Running::No => 0,
        Running::Narrow => 4,
        Running::Wide => 8,
    });
    let table = if shape.shared {
        0
    } else {
        query.slots(shape.groups()) * 8
    };
    table + running.sum::<usize>() * THREADS
}

/// The WGSL source of `query`'s kernel for batches of `shape`, over tiles that point into up to `buffers` buffers. Where they add
/// into one table, a query with wide largest values has a second kernel, `again`: it reads the rows again for the low words of
/// those, once no other kernel adds into the table.
pub fn source(query: &ScanQuery, shape: &Shape, buffers: usize, again: bool) -> Result<String, String> {
    query.check()?;
    shape.check(query)?;
    let n = query.columns;
    let running: Vec<usize> = (0..n).filter(|&c| shape.running[c] != Running::No).collect();
    let groups = shape.groups();
    let per_group = query.per_group();
    let slots = query.slots(groups);
    if groups == 0 || (!shape.shared && slots > MAX_SLOTS) {
        return Err(format!("{slots} sums"));
    }
    let shared_table = match shape.hashed {
        None => query.shared_table(groups).ok_or_else(|| format!("{groups} groups"))?,
        Some(_) => 1,
    };
    let masked = !shape.shared && query.masked(groups);
    let refines = query.refines() && !masked;
    if again && !(refines && shape.shared) {
        return Err("a second kernel where one does".into());
    }
    let mut constants = 0;
    let mut expressions = |programs: &[Program]| {
        programs
            .iter()
            .map(|p| expression(p, &mut constants))
            .collect::<Result<Vec<_>, _>>()
    };
    // in the order `ScanQuery::constants` has them
    let filter = expressions(query.filter.as_slice())?.pop();
    let keys = expressions(&query.keys)?;
    let sums = expressions(&query.sums)?;
    let mut largest = Vec::new();
    for l in &query.largest {
        let value = expressions(std::slice::from_ref(&l.value))?.remove(0);
        largest.push((value, expressions(l.valid.as_slice())?.pop(), l.size));
    }

    let mut s = format!(
        "enable wgpu_binding_array;
@group(0) @binding({BUFFERS}) var<storage, read> buffers: binding_array<Words, {buffers}>;
{}
{HEAD}",
        if shape.shared {
            format!("@group(0) @binding({OUT}) var<storage, read_write> table: array<atomic<u32>>;")
        } else {
            format!(
                "@group(0) @binding({OUT}) var<storage, read_write> results: array<u32>;
var<workgroup> table: array<atomic<u32>, {}>;",
                2 * slots
            )
        }
    );
    if (0..n).any(|c| query.is_double(c)) {
        let count = MAX_EXPONENT + 1;
        for (name, values) in powers_of_ten("lu") {
            let _ = writeln!(
                s,
                "var<private> {name}: array<u64, {count}> = array<u64, {count}>({values});"
            );
        }
        s.push_str(&DOUBLES.replace("UNPACK", unpack_doubles(query, shape)));
    }
    if shape.hashed.is_some() {
        let _ = write!(
            s,
            "@group(0) @binding({COUNTS}) var<storage, read_write> counts: array<atomic<u32>>;
var<private> taken: u32;
fn place_of(first: u32, word: u32, mask: u32) -> u32 {{
    for (var d = 0u; d < {}u; d = d + 1u) {{
        let at = ((first + d) & mask) * {}u; let own = word | d;
        var seen = atomicLoad(&table[at]);
        while (seen == 0u) {{
            let tried = atomicCompareExchangeWeak(&table[at], 0u, own);
            seen = tried.old_value;
            if (tried.exchanged) {{ taken = taken + 1u; seen = own; }}
        }}
        if (seen == own) {{ return at; }}
    }}
    return 0xFFFFFFFFu;
}}
",
            Scramble::PROBES,
            query.hashed_words()
        );
    }
    let word = |c: usize| {
        if shape.running[c] == Running::Wide {
            "u64"
        } else {
            "u32"
        }
    };
    // writing to a String does not fail
    for &c in &running {
        let _ = writeln!(s, "var<workgroup> before{c}: array<{}, {THREADS}>;", word(c));
    }
    let _ = write!(
        s,
        "@compute @workgroup_size({THREADS})
fn main(@builtin(local_invocation_index) tid: u32, @builtin(workgroup_id) group_id: vec3<u32>,
    @builtin(num_workgroups) group_count: vec3<u32>) {{
    var passed = 0u;
    var found = 0u;
    var full = 0u;
"
    );
    if masked {
        for g in 0..groups {
            let _ = writeln!(s, "    var n{g} = 0u;");
            for a in 0..sums.len() {
                let _ = writeln!(s, "    var s{g}_{a} = 0lu;");
            }
            for (a, (.., size)) in largest.iter().enumerate() {
                let _ = writeln!(s, "    var m{g}_{a} = {};", if size.is_wide() { "0lu" } else { "0u" });
            }
        }
    }
    if refines {
        s.push_str(match (shape.shared, again) {
            (true, false) => "    let refine = 0u;\n",
            (true, true) => "    let refine = 1u;\n",
            (false, _) => "    for (var refine = 0u; refine < 2u; refine = refine + 1u) {\n    workgroupBarrier();\n",
        });
    }
    s.push_str(
        "    for (var v = group_id.x; v < rows[0]; v = v + group_count.x) {
        let count = rows[v + 1u];\n",
    );
    let per_vector = query.tiles();
    for c in 0..n {
        let at = query.tile_of(c);
        let _ = writeln!(s, "        let t{c} = tiles[v * {per_vector}u + {at}u];");
        if query.is_double(c) {
            let _ = writeln!(s, "        let u{c} = tiles[v * {per_vector}u + {}u];", at + 1);
        }
    }
    let unpacked = |c: usize| {
        let unpack = if shape.wide[c] { "wide" } else { "narrow" };
        let at = if shape.runs[c] {
            format!("run_of(t{c}, i)")
        } else {
            "i".into()
        };
        format!("{unpack}(t{c}, {at})")
    };
    if running.is_empty() {
        let _ = writeln!(s, "        for (var i = tid; i < count; i = i + {THREADS}u) {{");
    } else {
        // a thread has `ROWS_PER_THREAD` rows after one another: what the threads before it add up to is what comes before
        // its own
        for &c in &running {
            let _ = writeln!(s, "        var own{c} = {}(0);", word(c));
        }
        let rows = format!(
            "        for (var i = tid * {ROWS_PER_THREAD}u; i < min(count, (tid + 1u) * {ROWS_PER_THREAD}u); i = i + 1u) {{\n"
        );
        s.push_str(&rows);
        for &c in &running {
            let _ = writeln!(s, "            own{c} = own{c} + {}({});", word(c), unpacked(c));
        }
        s.push_str("        }\n");
        for &c in &running {
            let _ = writeln!(s, "        before{c}[tid] = own{c};");
        }
        let _ = writeln!(
            s,
            "        for (var d = 1u; d < {THREADS}u; d = d << 1u) {{\n            workgroupBarrier();"
        );
        for &c in &running {
            let _ = writeln!(
                s,
                "            var x{c} = {}(0); if (tid >= d) {{ x{c} = before{c}[tid - d]; }}",
                word(c)
            );
        }
        s.push_str("            workgroupBarrier();\n");
        for &c in &running {
            let _ = writeln!(s, "            before{c}[tid] = before{c}[tid] + x{c};");
        }
        s.push_str("        }\n");
        for &c in &running {
            let _ = writeln!(s, "        var sum{c} = before{c}[tid] - own{c};");
        }
        // the next vector's is written over this one's only once all have read theirs: each reads only its own place
        s.push_str(&rows);
    }
    for c in 0..n {
        if query.is_double(c) {
            let _ = writeln!(
                s,
                // a branch, not a choice of tiles: `spirv` counts on all threads in it to read the same one
                "            var c{c}: u64;
            if (i < {DOUBLE_ROWS}u) {{ c{c} = number(t{c}, i); }} else {{ c{c} = number(u{c}, i - {DOUBLE_ROWS}u); }}"
            );
            continue;
        }
        let packed = unpacked(c);
        if query.lookup[c] {
            let _ = writeln!(s, "            let c{c} = u64(lookups[t{c}.lookup + u32({packed})]);");
            continue;
        }
        let packed = if shape.running[c] == Running::No {
            packed
        } else {
            let _ = writeln!(
                s,
                "            let d{c} = {0}({packed}); sum{c} = sum{c} + d{c};",
                word(c)
            );
            format!("u64(select(d{c}, sum{c}, t{c}.form != 0u))")
        };
        let delta = if shape.delta[c] {
            format!(" + t{c}.delta * u64(i)")
        } else {
            String::new()
        };
        let _ = writeln!(s, "            let c{c} = t{c}.base{delta} + {packed};");
    }
    let _ = writeln!(
        s,
        "            let chosen = {};",
        filter.map_or("true".into(), |f| format!("{f} != 0lu"))
    );
    // a key outside its values must not land in another group: the row then is in none, and the counts tell
    let mut stride = groups;
    let wide = shape.hashed.is_some();
    let mut group = String::from(if wide { "0lu" } else { "0u" });
    let mut inside = String::from("true");
    for (at, (key, dim)) in keys.iter().zip(&shape.dims).enumerate() {
        stride /= *dim as usize;
        let _ = writeln!(s, "            let key{at} = {key};");
        let _ = match wide {
            true => write!(group, " + key{at} * {stride}lu"),
            false => write!(group, " + u32(key{at}) * {stride}u"),
        };
        let _ = write!(inside, " && key{at} < {dim}lu");
    }
    for (a, (value, valid, size)) in largest.iter().enumerate() {
        let valid = valid.as_ref().map_or("true".into(), |v| format!("{v} != 0lu"));
        let m = match size.is_wide() {
            true => format!("select(0lu, l{a}, has{a})"),
            false => format!("select(0u, u32(l{a}), has{a})"),
        };
        // 0 wraps to far outside
        let _ = writeln!(
            s,
            "            let l{a} = {value}; let has{a} = {valid}; let m{a} = {m};"
        );
        let _ = write!(inside, " && !(has{a} && l{a} - 1lu >= {}lu)", size.most());
    }
    let first = if refines { " && refine == 0u" } else { "" };
    let _ = writeln!(
        s,
        "            passed = passed + select(0u, 1u, chosen{first});
            let within = chosen && {inside};"
    );
    if masked {
        let _ = writeln!(s, "            let g = {group};");
        for (a, sum) in sums.iter().enumerate() {
            let _ = writeln!(s, "            let v{a} = {sum};");
        }
        for g in 0..groups {
            let _ = writeln!(
                s,
                "            {{ let m = within && g == {g}u; n{g} = n{g} + select(0u, 1u, m);"
            );
            for a in 0..sums.len() {
                let _ = writeln!(s, "              s{g}_{a} = s{g}_{a} + select(0lu, v{a}, m);");
            }
            for (a, (.., size)) in largest.iter().enumerate() {
                let _ = match size.is_wide() {
                    true => writeln!(
                        s,
                        "              m{g}_{a} = select(m{g}_{a}, m{a}, m && m{a} > m{g}_{a});"
                    ),
                    false => writeln!(s, "              m{g}_{a} = max(m{g}_{a}, select(0u, m{a}, m));"),
                };
            }
            s.push_str("            }\n");
        }
    } else {
        // a workgroup's slots are all of two words
        let (words, first) = if shape.shared {
            (query.shared_words(), 1)
        } else {
            (2 * per_group, 2)
        };
        s.push_str("            if (!within) { continue; }\n");
        s.push_str(if refines {
            "            found = found + select(0u, 1u, refine == 0u);\n"
        } else {
            "            found = found + 1u;\n"
        });
        if let Some(bits) = shape.hashed {
            // a group's words come after the one that says whose they are
            let _ = writeln!(
                s,
                "            var x = {group}; {}
            let places = rows[rows[0] + 1u]; let rest = {bits}u - places;
            let word = {}u | (u32(x & ((1lu << rest) - 1lu)) << {}u);
            let place = place_of(u32(x >> rest), word, (1u << places) - 1u);
            if (place == 0xFFFFFFFFu) {{ full = full + 1u; continue; }}
            let at = place + 1u;",
                Scramble::new(bits).mixing("lu"),
                Scramble::TAKEN,
                Scramble::PROBE_BITS
            );
        } else {
            let _ = writeln!(s, "            let at = ({group}) * {words}u;");
        }
        if refines {
            // where a row's value has the high word that is the group's largest, its low word counts
            s.push_str("            if (refine != 0u) {\n");
            for a in (0..largest.len()).filter(|&a| largest[a].2.is_wide()) {
                let low = largest_at(query, shape.shared, a);
                let _ = writeln!(
                    s,
                    "              if (m{a} != 0lu && atomicLoad(&table[at + {}u]) == u32(m{a} >> 32u)) {{
                atomicMax(&table[at + {low}u], u32(m{a})); }}",
                    low + 1
                );
            }
            s.push_str("              continue;\n            }\n");
        }
        s.push_str("            atomicAdd(&table[at], 1u);\n");
        for (a, sum) in sums.iter().enumerate() {
            let _ = writeln!(s, "            add(at + {}u, {sum});", first + 2 * a);
        }
        for (a, (.., size)) in largest.iter().enumerate() {
            let low = largest_at(query, shape.shared, a);
            let _ = match size.is_wide() {
                // a batch before this one may have left the low word of a smaller value
                true => writeln!(
                    s,
                    "            {{ let high = u32(m{a} >> 32u);
              if (high != 0u && atomicMax(&table[at + {}u], high) < high) {{ atomicStore(&table[at + {low}u], 0u); }} }}",
                    low + 1
                ),
                false => writeln!(s, "            atomicMax(&table[at + {low}u], m{a});"),
            };
        }
    }
    s.push_str("        }\n    }\n");
    if refines && !shape.shared {
        s.push_str("    }\n");
    }
    if masked {
        for g in 0..groups {
            let at = 2 * g * per_group;
            let _ = writeln!(s, "    atomicAdd(&table[{at}], n{g});");
            for a in 0..sums.len() {
                let _ = writeln!(s, "    add({}u, s{g}_{a});", at + 2 * (1 + a));
            }
            for (a, (.., size)) in largest.iter().enumerate() {
                let low = at + largest_at(query, false, a);
                let _ = match size.is_wide() {
                    true => writeln!(s, "    atomicMax(&table[{}], u32(m{g}_{a} >> 32u));", low + 1),
                    false => writeln!(s, "    atomicMax(&table[{low}], m{g}_{a});"),
                };
            }
        }
        if query.refines() {
            s.push_str("    workgroupBarrier();\n");
        }
        for g in 0..groups {
            for a in (0..largest.len()).filter(|&a| largest[a].2.is_wide()) {
                let low = 2 * g * per_group + largest_at(query, false, a);
                let _ = writeln!(
                    s,
                    "    if (atomicLoad(&table[{}]) == u32(m{g}_{a} >> 32u)) {{ atomicMax(&table[{low}], u32(m{g}_{a})); }}",
                    low + 1
                );
            }
        }
    }
    if shape.hashed.is_some() {
        s.push_str(
            "    if (taken != 0u) { atomicAdd(&counts[0], taken); }
    if (passed != found) { atomicAdd(&counts[1], passed - found); }
    if (full != 0u) { atomicAdd(&counts[2], full); }
}
",
        );
        return Ok(s);
    }
    if shape.shared {
        let _ = write!(
            s,
            "    if (passed != found) {{ atomicAdd(&table[{}], passed - found); }}
}}
",
            shared_table - 1
        );
        return Ok(s);
    }
    let _ = write!(
        s,
        "    atomicAdd(&table[{}], passed);
    workgroupBarrier();
    for (var i = tid; i < {1}u; i = i + {THREADS}u) {{ results[group_id.x * {1}u + i] = atomicLoad(&table[i]); }}
}}
",
        2 * (slots - 1),
        2 * slots
    );
    Ok(s)
}

/// `source` as SPIR-V.
///
/// A thread that chooses among buffers has to say so where the threads of a workgroup may choose differently
/// (`NonUniform`), which makes drivers test each lane's choice. Here they never do: the buffer is a tile's, and the threads
/// of a workgroup are always at the same vector, whose tiles they all read (of the two of a `DOUBLE` column, each in a branch
/// of its own). naga cannot see that, as the loop over
/// vectors is a variable, so what it says of it is taken out again.
#[cfg(any(test, not(any(target_os = "macos", target_family = "wasm"))))]
pub fn spirv(source: &str) -> Result<Vec<u32>, String> {
    use naga::valid::{Capabilities, ValidationFlags, Validator};
    let wrong = |what: String| format!("a generated kernel: {what}\n{source}");
    let capabilities = Capabilities::SHADER_INT64
        | Capabilities::STORAGE_BUFFER_BINDING_ARRAY
        | Capabilities::STORAGE_BUFFER_BINDING_ARRAY_NON_UNIFORM_INDEXING;
    let mut options = naga::front::wgsl::Options::new();
    options.capabilities = capabilities;
    let module = naga::front::wgsl::Frontend::new_with_options(options)
        .parse(source)
        .map_err(|e| wrong(e.emit_to_string(source)))?;
    // not whether barriers are in uniform control flow: the loops around them are the same for all threads, as above
    let flags = ValidationFlags::all() - ValidationFlags::CONTROL_FLOW_UNIFORMITY;
    let info = Validator::new(flags, capabilities)
        .validate(&module)
        .map_err(|e| wrong(e.emit_to_string(source)))?;
    let options = naga::back::spv::Options {
        lang_version: (1, 3),
        // every loop counts up to a bound, or down to 1 by halves
        force_loop_bounding: false,
        ..Default::default()
    };
    let pipeline = naga::back::spv::PipelineOptions {
        shader_stage: naga::ShaderStage::Compute,
        entry_point: "main".to_string(),
    };
    let words =
        naga::back::spv::write_vec(&module, &info, &options, Some(&pipeline)).map_err(|e| wrong(e.to_string()))?;
    Ok(without_non_uniform(&words))
}

/// A WASM build has no Vulkan to run a kernel, so it goes without the compiler.
#[cfg(target_family = "wasm")]
pub fn spirv(_source: &str) -> Result<Vec<u32>, String> {
    Err("no Vulkan in a WASM build".to_string())
}

/// SPIR-V without its `NonUniform` decorations and the capabilities they need.
#[cfg(any(test, not(any(target_os = "macos", target_family = "wasm"))))]
fn without_non_uniform(words: &[u32]) -> Vec<u32> {
    const HEADER: usize = 5;
    const OP_CAPABILITY: u32 = 17;
    const OP_DECORATE: u32 = 71;
    const NON_UNIFORM: u32 = 5300;
    const SHADER_NON_UNIFORM: u32 = 5301;
    const STORAGE_BUFFER_ARRAY_NON_UNIFORM_INDEXING: u32 = 5308;
    let mut kept = words[..HEADER.min(words.len())].to_vec();
    let mut at = HEADER;
    while at < words.len() {
        // an instruction's first word: how many words it has, then which it is
        let len = ((words[at] >> 16) as usize).max(1);
        let instruction = &words[at..(at + len).min(words.len())];
        let dropped = match (words[at] & 0xFFFF, &instruction[1..]) {
            (OP_CAPABILITY, [capability]) => {
                [SHADER_NON_UNIFORM, STORAGE_BUFFER_ARRAY_NON_UNIFORM_INDEXING].contains(capability)
            }
            (OP_DECORATE, [_, decoration]) => *decoration == NON_UNIFORM,
            _ => false,
        };
        if !dropped {
            kept.extend_from_slice(instruction);
        }
        at += len;
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::{Largest, Size};

    /// Every shape of kernel compiles, on any platform: what they compute is `tests/scan.rs`'s.
    #[test]
    fn kernels_of_every_shape_compile() {
        use Op::{Add, And, Column, Constant, Eq, Ge, Gt, Le, Lt, Mul, Ne, Neg, Not, Or, Sub};
        let column = |c| Program(vec![Column(c)]);
        let compare = |op| vec![Column(1), Constant(3), op];
        let mut filter = compare(Lt);
        for (op, join) in [(Le, And), (Gt, Or), (Ge, And), (Eq, Or), (Ne, And)] {
            filter.extend(compare(op));
            filter.push(join);
        }
        filter.extend([Column(1), Op::In(0), And, Not]);
        for (groups, shared, hashed) in [
            (1u64, false, None),
            (3, false, None),
            (300, false, None),
            (300, true, None),
            (5_000_000, true, None),
            (1 << 32, true, Some(32)),
            (1 << 46, true, Some(46)),
        ] {
            for running in [Running::No, Running::Narrow, Running::Wide] {
                for (rich, wide) in [(false, false), (true, false), (true, true)] {
                    let query = ScanQuery {
                        columns: 4,
                        lookup: vec![true, false, false, false],
                        doubles: vec![false, false, false, rich],
                        lists: vec![vec![-7, 5]],
                        filter: rich.then(|| Program(filter.clone())),
                        keys: vec![column(0)],
                        sums: vec![Program(vec![
                            Column(1),
                            Column(2),
                            Add,
                            Neg,
                            Op::DivBy(7),
                            Constant(2),
                            Mul,
                        ])],
                        largest: Vec::from_iter(rich.then(|| Largest {
                            value: Program(vec![Column(2), Constant(1), Sub]),
                            valid: Some(column(3)),
                            size: if wide { Size::Wide } else { Size::Narrow },
                        })),
                    };
                    let mut shape = Shape::new(4);
                    shape.dims = vec![groups];
                    shape.shared = shared;
                    shape.hashed = hashed;
                    shape.running[2] = running;
                    shape.runs[1] = rich;
                    shape.delta[1] = rich;
                    shape.wide[2] = rich;
                    for again in [false, true] {
                        let source = source(&query, &shape, 16, again);
                        if again && !(wide && shared) {
                            assert!(source.is_err());
                            continue;
                        }
                        assert_eq!(spirv(&source.unwrap()).unwrap()[0], 0x0723_0203);
                    }
                    assert!(workgroup_bytes(&query, &shape) < 16 << 10);
                }
            }
        }
    }
}
