// The tables of `group_local` added up, each group's sum 64-bit (low, high).
@group(0) @binding(1) var<storage, read> partial: array<u32>;
@group(0) @binding(2) var<storage, read_write> out: array<u32>;

@compute @workgroup_size(256)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let j = gid.x;
    if (j >= p.g) {
        return;
    }
    var s = vec2<u32>(0u, 0u);
    for (var t = 0u; t < p.ntg; t++) {
        s = add64(s, vec2<u32>(partial[t * p.g + j], 0u));
    }
    out[2u * j] = s.x;
    out[2u * j + 1u] = s.y;
}
