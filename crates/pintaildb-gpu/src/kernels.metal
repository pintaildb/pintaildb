// The Metal kernels of step G0 (docs/GPU_DESIGN.md). `sum_i32` to `clear_u32` are those of the Swift experiment of
// 2026-12-17 (../gpu-experiment), unchanged, so that Rust can be compared with it; `sum_bitpacked` reads the storage's
// bit-packed groups (src/bitpack.rs) where they are.
#include <metal_stdlib>
using namespace metal;

// Nothing: the cost of a command buffer.
kernel void empty(device uint *out [[buffer(0)]], uint gid [[thread_position_in_grid]]) {
    if (gid == 0) out[0] = 1;
}

// SUM(v): each thread sums a strided slice, the threadgroup adds its threads up, one partial per threadgroup.
kernel void sum_i32(device const int *v [[buffer(0)]], device ulong *partial [[buffer(1)]],
                    constant uint &n [[buffer(2)]], uint gid [[thread_position_in_grid]],
                    uint grid [[threads_per_grid]], uint tid [[thread_index_in_threadgroup]],
                    uint tg [[threadgroup_position_in_grid]], uint simd_lane [[thread_index_in_simdgroup]],
                    uint simd_id [[simdgroup_index_in_threadgroup]]) {
    uint s = 0;
    for (uint i = gid; i < n; i += grid) s += uint(v[i]);
    s = simd_sum(s);
    threadgroup uint sums[32];
    if (simd_lane == 0) sums[simd_id] = s;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (tid == 0) {
        ulong total = 0;
        for (uint j = 0; j < 32; j++) total += sums[j];
        partial[tg] = total;
    }
}

// GROUP BY k (k < g, g small): each threadgroup takes one block of rows and adds into its own table in threadgroup
// memory, then writes it out; group_merge adds the tables up.
kernel void group_local(device const int *k [[buffer(0)]], device const int *v [[buffer(1)]],
                        device uint *partial [[buffer(2)]], constant uint &n [[buffer(3)]],
                        constant uint &g [[buffer(4)]], uint tid [[thread_index_in_threadgroup]],
                        uint tg [[threadgroup_position_in_grid]], uint tgs [[threads_per_threadgroup]],
                        uint ntg [[threadgroups_per_grid]]) {
    threadgroup atomic_uint table[8000];
    for (uint j = tid; j < g; j += tgs) atomic_store_explicit(&table[j], 0, memory_order_relaxed);
    threadgroup_barrier(mem_flags::mem_threadgroup);
    uint block = (n + ntg - 1) / ntg;
    uint start = tg * block, end = min(n, start + block);
    for (uint i = start + tid; i < end; i += tgs)
        atomic_fetch_add_explicit(&table[k[i]], uint(v[i]), memory_order_relaxed);
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint j = tid; j < g; j += tgs) partial[tg * g + j] = atomic_load_explicit(&table[j], memory_order_relaxed);
}

kernel void group_merge(device const uint *partial [[buffer(0)]], device ulong *out [[buffer(1)]],
                        constant uint &g [[buffer(2)]], constant uint &ntg [[buffer(3)]],
                        uint j [[thread_position_in_grid]]) {
    if (j >= g) return;
    ulong s = 0;
    for (uint t = 0; t < ntg; t++) s += partial[t * g + j];
    out[j] = s;
}

// GROUP BY k (k < g, g large): one table in device memory, atomics there (each sum fits 32 bits here).
kernel void group_global(device const int *k [[buffer(0)]], device const int *v [[buffer(1)]],
                         device atomic_uint *table [[buffer(2)]], constant uint &n [[buffer(3)]],
                         uint gid [[thread_position_in_grid]], uint grid [[threads_per_grid]]) {
    for (uint i = gid; i < n; i += grid)
        atomic_fetch_add_explicit(&table[k[i]], uint(v[i]), memory_order_relaxed);
}

kernel void clear_u32(device uint *table [[buffer(0)]], constant uint &g [[buffer(1)]],
                      uint j [[thread_position_in_grid]]) {
    if (j < g) table[j] = 0;
}

// A storage block, by its address on the GPU (`Wrapped::gpu_address`).
struct Block {
    device const uint *words;
};

// `bitpack::GroupRef`.
struct GroupRef {
    uint block;
    uint offset;
    uint rows;
    uint mode;
};

constant uint MODE_CONSTANT = 2;

// SUM of the 32-bit integers of bit-packed groups, read in their blocks: each SIMD group takes a group at a time, its
// 32 lanes a value each of every run of 32. Sums are 64-bit, so no group of values overflows them; one partial per
// threadgroup, which must have 256 threads.
kernel void sum_bitpacked(device const Block *blocks [[buffer(0)]], device const GroupRef *groups [[buffer(1)]],
                          device long *partial [[buffer(2)]], constant uint &group_count [[buffer(3)]],
                          uint lane [[thread_index_in_simdgroup]], uint simd_id [[simdgroup_index_in_threadgroup]],
                          uint simds [[simdgroups_per_threadgroup]], uint tid [[thread_index_in_threadgroup]],
                          uint tg [[threadgroup_position_in_grid]], uint ntg [[threadgroups_per_grid]]) {
    long s = 0;
    for (uint g = tg * simds + simd_id; g < group_count; g += ntg * simds) {
        GroupRef r = groups[g];
        device const uint *d = blocks[r.block].words + r.offset / 4;
        uint first = d[0];
        if (r.mode == MODE_CONSTANT) {
            if (lane == 0) s += long(as_type<int>(first)) * long(r.rows);
            continue;
        }
        uint w = d[1];
        device const uint *packed = d + 2;
        ulong mask = (w >= 32) ? 0xFFFFFFFFul : ((1ul << w) - 1);
        for (uint i = lane; i < r.rows; i += 32) {
            uint bit = i * w;
            uint word = bit >> 5, shift = bit & 31;
            ulong both = packed[word];
            if (shift + w > 32) both |= ulong(packed[word + 1]) << 32;
            s += long(as_type<int>(first + uint((both >> shift) & mask)));
        }
    }
    threadgroup long sums[256];
    sums[tid] = s;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint stride = 128; stride > 0; stride >>= 1) {
        if (tid < stride) sums[tid] += sums[tid + stride];
        threadgroup_barrier(mem_flags::mem_threadgroup);
    }
    if (tid == 0) partial[tg] = sums[0];
}

// ---- G1: the scan, filter and grouped sums of a plan (`query.rs`, whose doc gives the plan's words) ----

constant uint ERROR_KEY = 1;
constant uint ERROR_MODE = 2;
constant uint ERROR_GROUP = 4;
constant uint ERROR_OP = 8;
constant uint THREADS = 256;
constant uint MAX_PRIVATE_SLOTS = 32;
constant uint MAX_SHARED_SLOTS = 1024;

// What a thread reads: the plan, the regions the columns are in, and where errors go.
struct Mem {
    device const uint *plan;
    device const uint *r0;
    device const uint *r1;
    device const uint *r2;
    device const uint *r3;
    device atomic_uint *errors;
};

static inline device const uint *region_of(thread const Mem &m, uint r) {
    switch (r & 3) {
        case 0: return m.r0;
        case 1: return m.r1;
        case 2: return m.r2;
        default: return m.r3;
    }
}

static inline long wide(uint low, uint high) {
    return as_type<long>(ulong(low) | ulong(high) << 32);
}

static inline void fail(thread const Mem &m, uint bit) {
    atomic_fetch_or_explicit(m.errors, bit, memory_order_relaxed);
}

// Column `c`'s value in `row`, decoded where it is: flat, constant, or a bit-packed group (constant, constant delta or
// frame of reference). The value wraps in the column's type, as the storage's decoder does, and is then sign-extended.
static long column_value(thread const Mem &m, uint c, uint row) {
    device const uint *col = m.plan + m.plan[9] + c * 8;
    bool is_long = col[0] == 1;
    uint kind = col[1];
    if (kind == 1) return wide(col[5], col[6]);
    if (kind == 0) {
        device const uint *d = region_of(m, col[2]) + col[3] / 4;
        return is_long ? wide(d[2 * row], d[2 * row + 1]) : long(as_type<int>(d[row]));
    }
    uint g = row / 2048, i = row % 2048;
    if (g >= col[7]) {
        fail(m, ERROR_GROUP);
        return 0;
    }
    device const uint *entry = m.plan + col[4] + 2 * g;
    device const uint *d = region_of(m, entry[1]) + entry[0] / 4;
    uint mode = entry[1] >> 8;
    if (!is_long) {
        uint first = d[0];
        if (mode == 2) return long(as_type<int>(first));
        if (mode == 3) return long(as_type<int>(first + d[1] * i));
        if (mode == 5) {
            uint w = d[1];
            uint bit = i * w, word = bit >> 5, shift = bit & 31;
            device const uint *p = d + 2 + word;
            ulong both = w == 0 ? 0 : ulong(p[0]);
            if (shift + w > 32) both |= ulong(p[1]) << 32;
            uint x = uint((both >> shift) & ((1ul << w) - 1));
            return long(as_type<int>(first + x));
        }
    } else {
        ulong first = ulong(d[0]) | ulong(d[1]) << 32;
        if (mode == 2) return as_type<long>(first);
        if (mode == 3) return as_type<long>(first + (ulong(d[2]) | ulong(d[3]) << 32) * ulong(i));
        if (mode == 5) {
            uint w = d[2];
            uint bit = i * w, word = bit >> 5, shift = bit & 31;
            device const uint *p = d + 4 + word;
            ulong x = 0;
            if (w > 0) {
                x = ulong(p[0]) >> shift;
                if (shift + w > 32) x |= ulong(p[1]) << (32 - shift);
                if (shift + w > 64) x |= ulong(p[2]) << (64 - shift);
                if (w < 64) x &= (1ul << w) - 1;
            }
            return as_type<long>(first + x);
        }
    }
    fail(m, ERROR_MODE);
    return 0;
}

// A program of the plan (`query::Op`) on a row: a stack machine on 64-bit integers that wrap.
static long eval(thread const Mem &m, uint start, uint len, uint row) {
    long stack[8];
    int top = 0;
    device const uint *ops = m.plan + start;
    for (uint k = 0; k < len; k++) {
        uint op = ops[k], code = op & 0xFF;
        if (code == 1) {
            stack[top++] = column_value(m, op >> 8, row);
            continue;
        }
        if (code == 2) {
            stack[top++] = wide(ops[k + 1], ops[k + 2]);
            k += 2;
            continue;
        }
        if (code == 6) {
            stack[top - 1] = as_type<long>(0ul - as_type<ulong>(stack[top - 1]));
            continue;
        }
        if (code == 15) {
            stack[top - 1] = stack[top - 1] == 0 ? 1 : 0;
            continue;
        }
        long b = stack[--top], a = stack[top - 1];
        ulong ua = as_type<ulong>(a), ub = as_type<ulong>(b);
        long r = 0;
        switch (code) {
            case 3: r = as_type<long>(ua + ub); break;
            case 4: r = as_type<long>(ua - ub); break;
            case 5: r = as_type<long>(ua * ub); break;
            case 7: r = a < b; break;
            case 8: r = a <= b; break;
            case 9: r = a > b; break;
            case 10: r = a >= b; break;
            case 11: r = a == b; break;
            case 12: r = a != b; break;
            case 13: r = a != 0 && b != 0; break;
            case 14: r = a != 0 || b != 0; break;
            default: fail(m, ERROR_OP);
        }
        stack[top - 1] = r;
    }
    return stack[0];
}

// The rows of the plan, a grid stride apart: those that pass the filter add their aggregates into their group's sums,
// kept by each thread (few sums) or in a table in threadgroup memory (64-bit adds of two 32-bit atomics). One 64-bit
// partial per threadgroup and sum, as (low, high) words: storing a `long` made of two atomically loaded words crashes
// the M1's shader compiler (macOS 27.3, XPC_ERROR_CONNECTION_INTERRUPTED). Threadgroups of 256 threads.
kernel void aggregate(device const uint *plan [[buffer(0)]], device uint *partials [[buffer(1)]],
                      device atomic_uint *results [[buffer(2)]], device const uint *r0 [[buffer(3)]],
                      device const uint *r1 [[buffer(4)]], device const uint *r2 [[buffer(5)]],
                      device const uint *r3 [[buffer(6)]], uint tid [[thread_index_in_threadgroup]],
                      uint tg [[threadgroup_position_in_grid]], uint ntg [[threadgroups_per_grid]]) {
    Mem m;
    m.plan = plan;
    m.r0 = r0;
    m.r1 = r1;
    m.r2 = r2;
    m.r3 = r3;
    m.errors = results;
    uint rows = plan[0], groups = plan[2], aggregates = plan[3];
    uint slots = groups * aggregates;
    bool shared = plan[8] != 0;
    threadgroup atomic_uint table[2 * MAX_SHARED_SLOTS];
    threadgroup long sums[THREADS];
    long own[MAX_PRIVATE_SLOTS];
    for (uint s = 0; s < MAX_PRIVATE_SLOTS; s++) own[s] = 0;
    for (uint s = tid; s < 2 * slots; s += THREADS) atomic_store_explicit(&table[s], 0, memory_order_relaxed);
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint row = tg * THREADS + tid; row < rows; row += ntg * THREADS) {
        if (plan[5] != 0 && eval(m, plan[4], plan[5], row) == 0) continue;
        uint group = 0;
        if (plan[7] != 0) {
            long key = eval(m, plan[6], plan[7], row);
            if (key < 0 || key >= long(groups)) {
                fail(m, ERROR_KEY);
                continue;
            }
            group = uint(key);
        }
        for (uint a = 0; a < aggregates; a++) {
            device const uint *agg = plan + plan[10] + 2 * a;
            long v = agg[1] == 0 ? 1 : eval(m, agg[0], agg[1], row);
            uint s = group * aggregates + a;
            if (shared) {
                ulong u = as_type<ulong>(v);
                uint low = uint(u), old = atomic_fetch_add_explicit(&table[2 * s], low, memory_order_relaxed);
                uint carry = old + low < old ? 1 : 0;
                atomic_fetch_add_explicit(&table[2 * s + 1], uint(u >> 32) + carry, memory_order_relaxed);
            } else {
                own[s] = as_type<long>(as_type<ulong>(own[s]) + as_type<ulong>(v));
            }
        }
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (shared) {
        for (uint s = tid; s < slots; s += THREADS) {
            uint low = atomic_load_explicit(&table[2 * s], memory_order_relaxed);
            uint high = atomic_load_explicit(&table[2 * s + 1], memory_order_relaxed);
            partials[2 * (tg * slots + s)] = low;
            partials[2 * (tg * slots + s) + 1] = high;
        }
        return;
    }
    for (uint s = 0; s < slots; s++) {
        sums[tid] = own[s];
        threadgroup_barrier(mem_flags::mem_threadgroup);
        for (uint stride = THREADS / 2; stride > 0; stride >>= 1) {
            if (tid < stride) sums[tid] = as_type<long>(as_type<ulong>(sums[tid]) + as_type<ulong>(sums[tid + stride]));
            threadgroup_barrier(mem_flags::mem_threadgroup);
        }
        if (tid == 0) {
            ulong u = as_type<ulong>(sums[0]);
            partials[2 * (tg * slots + s)] = uint(u);
            partials[2 * (tg * slots + s) + 1] = uint(u >> 32);
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
    }
}

// Each sum's partials of `workgroups` threadgroups added up in order into 128 bits (low, high words), from word 4 of
// the results; one thread a sum.
kernel void reduce_partials(device const uint *partials [[buffer(0)]], device uint *results [[buffer(1)]],
                            constant uint &slots [[buffer(2)]], constant uint &workgroups [[buffer(3)]],
                            uint s [[thread_position_in_grid]]) {
    if (s >= slots) return;
    ulong low = 0;
    long high = 0;
    for (uint w = 0; w < workgroups; w++) {
        long v = wide(partials[2 * (w * slots + s)], partials[2 * (w * slots + s) + 1]);
        ulong sum = low + as_type<ulong>(v);
        high += (v < 0 ? -1 : 0) + (sum < low ? 1 : 0);
        low = sum;
    }
    device uint *out = results + 4 + 4 * s;
    out[0] = uint(low);
    out[1] = uint(low >> 32);
    out[2] = uint(as_type<ulong>(high));
    out[3] = uint(as_type<ulong>(high) >> 32);
}
