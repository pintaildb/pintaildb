// GROUP BY k (k < g, g large), as Metal's `group_global`: one table in device memory, atomics there.
@group(0) @binding(1) var<storage, read> k: array<i32>;
@group(0) @binding(2) var<storage, read> v: array<i32>;
@group(0) @binding(3) var<storage, read_write> table: array<atomic<u32>>;

@compute @workgroup_size(256)
fn main(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
    let grid = nwg.x * 256u;
    for (var i = gid.x; i < p.n; i += grid) {
        atomicAdd(&table[bitcast<u32>(k[i])], bitcast<u32>(v[i]));
    }
}
