// Each sum's partials of `p.g` workgroups added up in order into 128 bits (low, high words), from word 4 of the
// results; one invocation a sum, `p.n` sums. Needs 64-bit integers.
@group(0) @binding(1) var<storage, read> partials: array<i64>;
@group(0) @binding(2) var<storage, read_write> results: array<u32>;

@compute @workgroup_size(256)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let s = id.x;
    if (s >= p.n) {
        return;
    }
    var low = 0lu;
    var high = 0li;
    for (var w = 0u; w < p.g; w += 1u) {
        let v = partials[w * p.n + s];
        let sum = low + bitcast<u64>(v);
        high += select(0li, -1li, v < 0li) + select(0li, 1li, sum < low);
        low = sum;
    }
    let h = bitcast<u64>(high);
    let at = 4u + 4u * s;
    results[at] = u32(low & 0xFFFFFFFFlu);
    results[at + 1u] = u32(low >> 32u);
    results[at + 2u] = u32(h & 0xFFFFFFFFlu);
    results[at + 3u] = u32(h >> 32u);
}
