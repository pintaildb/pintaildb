// SUM of the 32-bit integers of bit-packed groups, as Metal's `sum_bitpacked`, but all blocks in one region (one
// buffer; Vulkan without buffer addresses), each group's `offset` counted from the region's start. Groups are four
// words each (`bitpack::GroupRef`). Each 32 invocations take a group at a time, a value each of every run of 32.
// One 64-bit (low, high) partial per workgroup.
@group(0) @binding(1) var<storage, read> region: array<u32>;
@group(0) @binding(2) var<storage, read> groups: array<u32>;
@group(0) @binding(3) var<storage, read_write> partial: array<u32>;

var<workgroup> lows: array<u32, 256>;
var<workgroup> highs: array<u32, 256>;

@compute @workgroup_size(256)
fn main(@builtin(local_invocation_index) tid: u32, @builtin(workgroup_id) wg: vec3<u32>,
        @builtin(num_workgroups) nwg: vec3<u32>) {
    let lane = tid % 32u;
    var s = vec2<u32>(0u, 0u);
    for (var g = wg.x * 8u + tid / 32u; g < p.count; g += nwg.x * 8u) {
        let base = groups[4u * g + 1u] / 4u;
        let rows = groups[4u * g + 2u];
        let first = region[base];
        if (groups[4u * g + 3u] == 2u) {
            for (var i = lane; i < rows; i += 32u) {
                s = add64(s, wide(first));
            }
            continue;
        }
        let w = region[base + 1u];
        let mask = select((1u << min(w, 31u)) - 1u, 0xffffffffu, w >= 32u);
        let packed = base + 2u;
        for (var i = lane; i < rows; i += 32u) {
            let bit = i * w;
            let word = bit >> 5u;
            let shift = bit & 31u;
            var x = region[packed + word] >> shift;
            if (shift + w > 32u) {
                x |= region[packed + word + 1u] << (32u - shift);
            }
            s = add64(s, wide(first + (x & mask)));
        }
    }
    lows[tid] = s.x;
    highs[tid] = s.y;
    workgroupBarrier();
    for (var stride = 128u; stride > 0u; stride >>= 1u) {
        if (tid < stride) {
            let t = add64(vec2<u32>(lows[tid], highs[tid]), vec2<u32>(lows[tid + stride], highs[tid + stride]));
            lows[tid] = t.x;
            highs[tid] = t.y;
        }
        workgroupBarrier();
    }
    if (tid == 0u) {
        partial[2u * wg.x] = lows[0];
        partial[2u * wg.x + 1u] = highs[0];
    }
}
