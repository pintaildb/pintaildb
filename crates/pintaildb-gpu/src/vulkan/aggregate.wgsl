// The scan, filter and grouped sums of a plan (`query.rs`, whose doc gives the plan's words), as Metal's `aggregate`:
// the rows a grid stride apart; those that pass the filter add their aggregates into their group's sums, kept by each
// invocation (few sums) or in a table in workgroup memory (64-bit adds of two 32-bit atomics). One 64-bit partial per
// workgroup and sum. Needs 64-bit integers (`shaderInt64`).
@group(0) @binding(1) var<storage, read> plan: array<u32>;
@group(0) @binding(2) var<storage, read_write> partials: array<i64>;
@group(0) @binding(3) var<storage, read_write> results: array<atomic<u32>>;
@group(0) @binding(4) var<storage, read> r0: array<u32>;
@group(0) @binding(5) var<storage, read> r1: array<u32>;
@group(0) @binding(6) var<storage, read> r2: array<u32>;
@group(0) @binding(7) var<storage, read> r3: array<u32>;

const ERROR_KEY: u32 = 1u;
const ERROR_MODE: u32 = 2u;
const ERROR_GROUP: u32 = 4u;
const ERROR_OP: u32 = 8u;
const THREADS: u32 = 256u;
const MAX_PRIVATE_SLOTS: u32 = 32u;
const MAX_SHARED_SLOTS: u32 = 1024u;

var<workgroup> table: array<atomic<u32>, 2048>;
var<workgroup> sums: array<i64, 256>;

fn region_word(r: u32, i: u32) -> u32 {
    switch r {
        case 0u: { return r0[i]; }
        case 1u: { return r1[i]; }
        case 2u: { return r2[i]; }
        default: { return r3[i]; }
    }
}

fn long_of(low: u32, high: u32) -> i64 {
    return bitcast<i64>(u64(low) | (u64(high) << 32u));
}

fn fail(bit: u32) {
    atomicOr(&results[0], bit);
}

// Column `c`'s value in `row`, decoded where it is (as Metal's `column_value`).
fn column_value(c: u32, row: u32) -> i64 {
    let col = plan[9] + c * 8u;
    let is_long = plan[col] == 1u;
    let kind = plan[col + 1u];
    if (kind == 1u) {
        return long_of(plan[col + 5u], plan[col + 6u]);
    }
    if (kind == 0u) {
        let r = plan[col + 2u];
        let base = plan[col + 3u] / 4u;
        if (is_long) {
            return long_of(region_word(r, base + 2u * row), region_word(r, base + 2u * row + 1u));
        }
        return i64(bitcast<i32>(region_word(r, base + row)));
    }
    let g = row / 2048u;
    let i = row % 2048u;
    if (g >= plan[col + 7u]) {
        fail(ERROR_GROUP);
        return 0li;
    }
    let entry = plan[col + 4u] + 2u * g;
    let r = plan[entry + 1u] & 0xFFu;
    let d = plan[entry] / 4u;
    let mode = plan[entry + 1u] >> 8u;
    if (!is_long) {
        let first = region_word(r, d);
        if (mode == 2u) {
            return i64(bitcast<i32>(first));
        }
        if (mode == 3u) {
            return i64(bitcast<i32>(first + region_word(r, d + 1u) * i));
        }
        if (mode == 5u) {
            let w = region_word(r, d + 1u);
            if (w == 0u) {
                return i64(bitcast<i32>(first));
            }
            let bit = i * w;
            let p = d + 2u + (bit >> 5u);
            let shift = bit & 31u;
            var x = region_word(r, p) >> shift;
            if (shift + w > 32u) {
                x |= region_word(r, p + 1u) << (32u - shift);
            }
            if (w < 32u) {
                x &= (1u << w) - 1u;
            }
            return i64(bitcast<i32>(first + x));
        }
    } else {
        let first = u64(region_word(r, d)) | (u64(region_word(r, d + 1u)) << 32u);
        if (mode == 2u) {
            return bitcast<i64>(first);
        }
        if (mode == 3u) {
            let delta = u64(region_word(r, d + 2u)) | (u64(region_word(r, d + 3u)) << 32u);
            return bitcast<i64>(first + delta * u64(i));
        }
        if (mode == 5u) {
            let w = region_word(r, d + 2u);
            if (w == 0u) {
                return bitcast<i64>(first);
            }
            let bit = i * w;
            let p = d + 4u + (bit >> 5u);
            let shift = bit & 31u;
            var x = u64(region_word(r, p)) >> shift;
            if (shift + w > 32u) {
                x |= u64(region_word(r, p + 1u)) << (32u - shift);
            }
            if (shift + w > 64u) {
                x |= u64(region_word(r, p + 2u)) << (64u - shift);
            }
            if (w < 64u) {
                x &= (1lu << w) - 1lu;
            }
            return bitcast<i64>(first + x);
        }
    }
    fail(ERROR_MODE);
    return 0li;
}

// A program of the plan (`query::Op`) on a row: a stack machine on 64-bit integers that wrap.
fn eval(start: u32, len: u32, row: u32) -> i64 {
    var stack: array<i64, 8>;
    var top = 0u;
    var k = 0u;
    loop {
        if (k >= len) {
            break;
        }
        let op = plan[start + k];
        let code = op & 0xFFu;
        k += 1u;
        if (code == 1u) {
            stack[top] = column_value(op >> 8u, row);
            top += 1u;
            continue;
        }
        if (code == 2u) {
            stack[top] = long_of(plan[start + k], plan[start + k + 1u]);
            top += 1u;
            k += 2u;
            continue;
        }
        if (code == 6u) {
            stack[top - 1u] = -stack[top - 1u];
            continue;
        }
        if (code == 15u) {
            stack[top - 1u] = select(0li, 1li, stack[top - 1u] == 0li);
            continue;
        }
        top -= 1u;
        let b = stack[top];
        let a = stack[top - 1u];
        var r = 0li;
        switch code {
            case 3u: { r = a + b; }
            case 4u: { r = a - b; }
            case 5u: { r = a * b; }
            case 7u: { r = select(0li, 1li, a < b); }
            case 8u: { r = select(0li, 1li, a <= b); }
            case 9u: { r = select(0li, 1li, a > b); }
            case 10u: { r = select(0li, 1li, a >= b); }
            case 11u: { r = select(0li, 1li, a == b); }
            case 12u: { r = select(0li, 1li, a != b); }
            case 13u: { r = select(0li, 1li, a != 0li && b != 0li); }
            case 14u: { r = select(0li, 1li, a != 0li || b != 0li); }
            default: { fail(ERROR_OP); }
        }
        stack[top - 1u] = r;
    }
    return stack[0];
}

@compute @workgroup_size(256)
fn main(@builtin(local_invocation_index) tid: u32, @builtin(workgroup_id) wg: vec3<u32>,
        @builtin(num_workgroups) nwg: vec3<u32>) {
    let rows = plan[0];
    let groups = plan[2];
    let aggregates = plan[3];
    let slots = groups * aggregates;
    let in_table = plan[8] != 0u;
    var own: array<i64, 32>;
    for (var s = tid; s < 2u * MAX_SHARED_SLOTS; s += THREADS) {
        atomicStore(&table[s], 0u);
    }
    workgroupBarrier();
    for (var row = wg.x * THREADS + tid; row < rows; row += nwg.x * THREADS) {
        if (plan[5] != 0u && eval(plan[4], plan[5], row) == 0li) {
            continue;
        }
        var group = 0u;
        if (plan[7] != 0u) {
            let key = eval(plan[6], plan[7], row);
            if (key < 0li || key >= i64(groups)) {
                fail(ERROR_KEY);
                continue;
            }
            group = u32(key);
        }
        for (var a = 0u; a < aggregates; a += 1u) {
            let agg = plan[10] + 2u * a;
            var v = 1li;
            if (plan[agg + 1u] != 0u) {
                v = eval(plan[agg], plan[agg + 1u], row);
            }
            let s = group * aggregates + a;
            if (in_table) {
                let u = bitcast<u64>(v);
                let low = u32(u & 0xFFFFFFFFlu);
                let old = atomicAdd(&table[2u * s], low);
                let carry = select(0u, 1u, old + low < old);
                atomicAdd(&table[2u * s + 1u], u32(u >> 32u) + carry);
            } else {
                own[s] += v;
            }
        }
    }
    workgroupBarrier();
    // every invocation takes both paths' barriers, as WGSL wants them in uniform control flow
    for (var s = tid; s < MAX_SHARED_SLOTS; s += THREADS) {
        if (in_table && s < slots) {
            partials[wg.x * slots + s] = long_of(atomicLoad(&table[2u * s]), atomicLoad(&table[2u * s + 1u]));
        }
    }
    for (var s = 0u; s < MAX_PRIVATE_SLOTS; s += 1u) {
        sums[tid] = own[s];
        workgroupBarrier();
        for (var stride = THREADS / 2u; stride > 0u; stride >>= 1u) {
            if (tid < stride) {
                sums[tid] += sums[tid + stride];
            }
            workgroupBarrier();
        }
        if (tid == 0u && !in_table && s < slots) {
            partials[wg.x * slots + s] = sums[0];
        }
        workgroupBarrier();
    }
}
