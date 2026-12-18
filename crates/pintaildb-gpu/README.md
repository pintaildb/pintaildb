# pintaildb-gpu

Kernels that run parts of queries on a GPU that shares memory with the CPU (Apple silicon with Metal; Intel and AMD
integrated GPUs with Vulkan), reading the engine's data where it is, without a copy. The design and its steps are in
[`docs/GPU_DESIGN.md`](../../docs/GPU_DESIGN.md). This is step G0: the Metal and Vulkan backends and their
measurements. Nothing in the engine uses the crate yet, and it is not published.

It depends on no other PintailDB crate. `unsafe` is allowed here at the FFI boundary only (Metal and Vulkan calls,
buffers over memory the process has, reading what the GPU wrote); see `CLAUDE.md` §3.

| File | What it holds |
|---|---|
| `src/lib.rs` | the page size, and page-aligned memory from an ordinary `Vec` |
| `src/bitpack.rs` | the storage's bit-packed segments of 32-bit integers: writing them, finding their groups as the CPU hands them to the GPU, decoding and summing them on the CPU |
| `src/metal.rs` | the Metal device, buffers it shares with the CPU (wrapped or its own), and running kernels in one command buffer |
| `src/kernels.metal` | the Metal kernels, compiled when the device is opened |
| `src/vulkan.rs` | Vulkan (`ash`, opened at run time): devices, memory imported with `VK_EXT_external_memory_host` or the driver's own, and running kernels in one command buffer (Linux, Windows) |
| `src/vulkan/*.wgsl` | the Vulkan kernels, the same as the Metal ones; `common.wgsl` goes before each |
| `build.rs` | compiles the WGSL kernels to SPIR-V with naga: no shader tool needed on any machine |
| `tests/metal.rs`, `tests/vulkan.rs` | the kernels against the CPU's answers, on every device there is (none: nothing to test) |
| `examples/g0.rs`, `examples/g0_vulkan.rs` | the G0 measurements: `cargo run --release -p pintaildb-gpu --example g0 [ROWS]` (macOS), `--example g0_vulkan [ROWS [DEVICE]...]` (elsewhere) |
