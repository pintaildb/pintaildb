// Put before every Vulkan kernel by build.rs. A step's parameters are at binding 0; its buffers at bindings 1-4.
// Kernels of 256 invocations, except `empty`.
struct Params {
    n: u32,
    g: u32,
    ntg: u32,
    count: u32,
}
@group(0) @binding(0) var<storage, read> p: Params;

// A 64-bit sum as (low, high) words: WGSL has no 64-bit integers without an extension.
fn add64(a: vec2<u32>, b: vec2<u32>) -> vec2<u32> {
    let lo = a.x + b.x;
    return vec2<u32>(lo, a.y + b.y + select(0u, 1u, lo < a.x));
}

// A signed 32-bit value as a 64-bit one.
fn wide(x: u32) -> vec2<u32> {
    return vec2<u32>(x, select(0u, 0xffffffffu, bitcast<i32>(x) < 0));
}
