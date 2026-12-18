# pintaildb-gpu

Kernels that run parts of queries on a GPU that shares memory with the CPU (Apple silicon with Metal; Intel and AMD
integrated GPUs with Vulkan), reading the engine's data where it is, without a copy. The design and its steps are in
[`docs/GPU_DESIGN.md`](../../docs/GPU_DESIGN.md). Steps G0 to G2: the Metal and Vulkan backends, their
measurements, a scan, filter and grouped sums that both run, and the process's GPU as the engine's `GPU_AGGREGATE`
operator uses it (only where `PINTAILDB_GPU=force`). The crate is not published.

It depends on no other PintailDB crate. `unsafe` is allowed here at the FFI boundary only (Metal and Vulkan calls,
buffers over memory the process has, reading what the GPU wrote); see `CLAUDE.md` §3.

| File | What it holds |
|---|---|
| `src/lib.rs` | the page size, and page-aligned memory from an ordinary `Vec` |
| `src/bitpack.rs` | the storage's bit-packed segments of 32-bit integers: writing them, finding their groups as the CPU hands them to the GPU, decoding and summing them on the CPU |
| `src/query.rs` | a query as the kernels read it: columns and where they are, filter, group key and sums as small stack programs; the plan of words both backends' kernels read, and the same query on the CPU |
| `src/device.rs` | the process's GPU for the engine, whichever backend it has: opened once, behind one lock, with regions to write batches of rows into |
| `src/metal.rs` | the Metal device, buffers it shares with the CPU (wrapped or its own), and running kernels in one command buffer |
| `src/kernels.metal` | the Metal kernels, compiled when the device is opened |
| `src/vulkan.rs` | Vulkan (`ash`, opened at run time): devices, memory imported with `VK_EXT_external_memory_host` or the driver's own, and running kernels in one command buffer (Linux, Windows) |
| `src/vulkan/*.wgsl` | the Vulkan kernels, the same as the Metal ones; `common.wgsl` goes before each |
| `build.rs` | compiles the WGSL kernels to SPIR-V with naga: no shader tool needed on any machine |
| `tests/metal.rs`, `tests/vulkan.rs` | the G0 kernels against the CPU's answers, on every device there is (none: nothing to test) |
| `tests/query.rs` | the scan, filter and grouped sums against the CPU, on every device, over columns the storage's own writer bit-packed |
| `examples/g0.rs`, `examples/g0_vulkan.rs` | the G0 measurements: `cargo run --release -p pintaildb-gpu --example g0 [ROWS]` (macOS), `--example g0_vulkan [ROWS [DEVICE]...]` (elsewhere) |
| `examples/g1_rewrap.rs` | whether a storage block wrapped again costs the GPU's first read again (macOS) |
| `examples/g2_kernel.rs` | the grouped sums of TPC-H Q1 and Q6 over batches of flat rows, timed on the GPU (macOS) |
