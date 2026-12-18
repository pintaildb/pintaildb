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
