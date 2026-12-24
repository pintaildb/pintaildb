@group(0) @binding(1) var<storage, read_write> table: array<u32>;

@compute @workgroup_size(256)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x < p.g) {
        table[gid.x] = 0u;
    }
}
