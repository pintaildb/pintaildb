# pintaildb-gpu

Kernels that run parts of queries on a GPU that shares memory with the CPU (Apple silicon now; Intel and AMD integrated
GPUs later), reading the engine's data where it is, without a copy. The design and its steps are in
[`docs/GPU_DESIGN.md`](../../docs/GPU_DESIGN.md). This is step G0: the Metal backend and measurements. Nothing in the
engine uses the crate yet, and it is not published.

It depends on no other PintailDB crate. `unsafe` is allowed here at the FFI boundary only (Metal calls, buffers over
memory the process has, reading what the GPU wrote); see `CLAUDE.md` §3.

| File | What it holds |
|---|---|
| `src/lib.rs` | the page size, and page-aligned memory from an ordinary `Vec` |
| `src/bitpack.rs` | the storage's bit-packed segments of 32-bit integers: writing them, finding their groups as the CPU hands them to the GPU, decoding and summing them on the CPU |
| `src/metal.rs` | the Metal device, buffers it shares with the CPU (wrapped or its own), and running kernels in one command buffer |
| `src/kernels.metal` | the kernels, compiled when the device is opened |
| `tests/metal.rs` | the kernels against the CPU's answers (macOS) |
| `examples/g0.rs` | the G0 measurements: `cargo run --release -p pintaildb-gpu --example g0 [ROWS]` |
