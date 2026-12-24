// GROUP BY k (k < g <= 8000), as Metal's `group_local`: a table per workgroup in workgroup memory.
@group(0) @binding(1) var<storage, read> k: array<i32>;
@group(0) @binding(2) var<storage, read> v: array<i32>;
@group(0) @binding(3) var<storage, read_write> partial: array<u32>;

var<workgroup> table: array<atomic<u32>, 8000>;

@compute @workgroup_size(256)
fn main(@builtin(local_invocation_index) tid: u32, @builtin(workgroup_id) wg: vec3<u32>,
        @builtin(num_workgroups) nwg: vec3<u32>) {
    for (var j = tid; j < p.g; j += 256u) {
        atomicStore(&table[j], 0u);
    }
    workgroupBarrier();
    let block = (p.n + nwg.x - 1u) / nwg.x;
    let start = wg.x * block;
    let end = min(p.n, start + block);
    for (var i = start + tid; i < end; i += 256u) {
        atomicAdd(&table[bitcast<u32>(k[i])], bitcast<u32>(v[i]));
    }
    workgroupBarrier();
    for (var j = tid; j < p.g; j += 256u) {
        partial[wg.x * p.g + j] = atomicLoad(&table[j]);
    }
}
