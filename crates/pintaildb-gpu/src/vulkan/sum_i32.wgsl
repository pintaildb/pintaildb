// SUM(v), as Metal's `sum_i32`: each invocation sums a strided slice in 32 bits, the workgroup adds them up.
@group(0) @binding(1) var<storage, read> v: array<i32>;
@group(0) @binding(2) var<storage, read_write> partial: array<u32>;

var<workgroup> sums: array<u32, 256>;

@compute @workgroup_size(256)
fn main(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>,
        @builtin(local_invocation_index) tid: u32, @builtin(workgroup_id) wg: vec3<u32>) {
    let grid = nwg.x * 256u;
    var s = 0u;
    for (var i = gid.x; i < p.n; i += grid) {
        s += bitcast<u32>(v[i]);
    }
    sums[tid] = s;
    workgroupBarrier();
    for (var stride = 128u; stride > 0u; stride >>= 1u) {
        if (tid < stride) {
            sums[tid] += sums[tid + stride];
        }
        workgroupBarrier();
    }
    if (tid == 0u) {
        partial[wg.x] = sums[0];
    }
}
