# GPUs that share memory with the CPU: design draft

Status, 2026-12-22: the steps G0 to G4 of §6 are done, and of G5 what §12.12 to §12.21 describe. On Apple silicon (Metal) the GPU decodes
the storage's blocks itself, with kernels generated for the query, and `gpu = 'auto'` sends a query there where it is expected to be
faster (§12.6, §12.21). TPC-H Q1 at scale 10 runs 4.8 times and Q6 1.8 times as fast as on the CPU's 8 threads (§12.5). The same scan runs on Vulkan,
with the CPU's results on every device at hand, for `gpu = 'force'` only (§12.11). §12 has the results of each step, in the order they were made.
The design covers
Apple silicon (Metal) first, then Intel and AMD integrated GPUs (Vulkan). Discrete GPUs (an NVIDIA or AMD card with its
own memory) are out of scope: §10 says what the design leaves open for them. Figures marked *(unverified)* come from
vendor pages or memory and need checking before anything depends on them.

## 1. Goal

Run the scan, filter and aggregation of large analytical queries on the GPU of the machine PintailDB runs on, when
that GPU reads the same memory as the CPU, so that no data is copied to it. The first targets are pipelines of the
shape of TPC-H Q1 and Q6: a scan of one large table, filters on numbers and dates, arithmetic, and `SUM`, `COUNT`,
`MIN`, `MAX` and `AVG` with no groups or a few small integer groups.

Not goals for now: joins, sorts, strings, window functions, and data larger than memory.

## 2. Why shared memory only

A discrete GPU has its own memory (VRAM) behind PCIe. Data has to cross PCIe, at 25–60 GB/s, before the GPU can read
it at 1–3 TB/s. For a scan that reads each byte once, the copy takes longer than the CPU takes to do the whole query.
Discrete GPUs win only when the data stays in VRAM across queries, or when each byte needs a lot of work.

An integrated GPU (Apple M-series, Intel Iris Xe and Arc, AMD Radeon in Ryzen APUs) reads the same DRAM as the
CPU. Nothing is copied: the GPU is handed the address of data the CPU already has. It cannot read faster than
the memory gives, so it wins only where the CPU cores do not use all of that bandwidth, or where the work per byte is
high enough that the CPU runs out of compute first.

### 2.1 What the experiment measured (2026-12-17, M1 Pro, 10 cores)

100M rows of two `INT32` columns in Metal buffers shared by CPU and GPU (`../gpu-experiment/`, outside this
repository; best of 5 after a warm-up, answers checked equal):

| Query | GPU (Metal) | CPU loop (hand-written, 10 threads) | PintailDB |
|---|---|---|---|
| `SUM(v)` | 2.6 ms | 7.4 ms | 12 ms |
| `GROUP BY k`, 100 groups | 5.2 ms | 9.6 ms | 41 ms |
| `GROUP BY k`, 8,000 groups | 5.7 ms | 10.0 ms | 108 ms |
| `GROUP BY k`, 1,000,000 groups | 37.5 ms | 59.2 ms | 1,308 ms |

- The GPU read about 170 GB/s, close to the M1 Pro's memory bandwidth; the CPU loop got about 55 GB/s. So on Apple
  silicon the GPU has about 3x the bandwidth the CPU cores can use. That is the opening this design is for.
- The engine is 4–20x slower than the hand-written loop. It reads compressed columns, decodes them a vector at a time,
  and runs general operators. A GPU path that only takes over the aggregation, after the CPU has decoded the scan,
  keeps most of that cost. The GPU has to read the stored blocks and decode them itself (§6, step G3).
- From commit to completion, a command buffer took 0.2–0.4 ms longer than the GPU's own work. So the GPU needs large
  batches: millions of rows per dispatch, not one 2048-row vector.

## 3. The machines

| Machine | GPU | Memory | Driver | Role |
|---|---|---|---|---|
| Laptop: Apple M1 Pro, 16 GB | 14-core Apple GPU (family Apple7), Metal 4 | LPDDR5, ~200 GB/s *(unverified)* | macOS Metal | first target; all timings |
| Build box: AMD Ryzen 7 9700X, 14 GB | Radeon Graphics (Granite Ridge), 2 RDNA2 compute units *(unverified)*; 512 MiB carved out of RAM | DDR5, dual channel | Mesa RADV (Vulkan), `amdgpu` | correctness of the Vulkan backend; expected to be slower than its CPU |
| Build box | NVIDIA GeForce RTX 5060 Ti (discrete) | own VRAM | `nvidia-driver-595-open`, Vulkan and OpenCL | out of scope (§10) |
| Build box | lavapipe (`lvp_icd`, Mesa's Vulkan on the CPU) | — | Mesa | runs the Vulkan kernels with no GPU, as on CI runners |

The box's iGPU is small, and eight Zen 5 cores already use most of DDR5's bandwidth. It is a test bed for the Vulkan
code, not a speed target. The integrated GPUs where this design should pay are those of recent laptop chips, where the
GPU is large and the memory is wide: AMD Ryzen AI Max (40 compute units, 256-bit LPDDR5X) and Ryzen AI 300, and Intel
Lunar Lake and Arrow Lake *(all unverified)*. None of them is at hand; §9 says how to get numbers.

## 4. APIs

### 4.1 Apple: Metal

- Bindings: the `objc2-metal` and `objc2-foundation` crates. No Swift and no Objective-C source in the build.
- Shared memory: `newBufferWithBytesNoCopy:length:options:deallocator:` with `MTLResourceStorageModeShared` makes a
  buffer over memory the process already has. The address and the length must be multiples of the page size
  (16 KiB on Apple silicon).
- Shaders: Metal Shading Language, compiled when the device is first opened (`newLibraryWithSource`), as in the
  experiment. A precompiled `.metallib` would need full Xcode on every build machine; compiling a few kernels at start
  takes milliseconds and is cached by the system.
- What M1 (Apple7) does not have: 64-bit atomic adds. Sums of 64-bit values are added up in registers and threadgroup
  memory, then combined without atomics (§5.4).

### 4.2 Intel and AMD integrated GPUs: Vulkan

Choices considered:

| API | Zero copy of host memory | Installed by default | Verdict |
|---|---|---|---|
| Vulkan compute | `VK_EXT_external_memory_host`, or host-visible device memory | Mesa RADV and ANV on Linux; vendor drivers on Windows | **chosen** |
| OpenCL | `CL_MEM_USE_HOST_PTR`, SVM | Intel NEO yes; AMD iGPUs need ROCm or Mesa rusticl; deprecated on macOS | no: patchy for AMD iGPUs |
| `wgpu` (WebGPU) | no: buffers are its own, data goes through staging copies even on shared memory | — | no: the copy is what this design avoids |
| Level Zero, HIP, CUDA | vendor-specific | — | no |

- Bindings: `ash`, with its `loaded` feature, so `libvulkan` is opened at run time and a binary runs on a machine
  without Vulkan (the GPU is then not offered).
- Shared memory, two ways:
  1. Import memory the engine already has with `VK_EXT_external_memory_host`. The address and length must be multiples
     of `minImportedHostPointerAlignment` (4 KiB on RADV and ANV *(unverified)*).
  2. Allocate memory of a type that is both `DEVICE_LOCAL` and `HOST_VISIBLE` (on Intel iGPUs all memory is; on AMD
     APUs, system memory the driver maps for the GPU, "GTT"), and have the engine put its data there.
- Importing pins pages and builds GPU page tables: tens to hundreds of microseconds a call *(unverified)*. So memory
  is registered once, in large regions, and reused (§5.2), never per morsel.
- Shaders (as built in G0): WGSL, compiled to SPIR-V by `naga` in the crate's `build.rs`. Neither machine had
  `glslangValidator`, and naga is pure Rust, so the build needs no shader tool anywhere and nothing compiled is checked
  in; the macOS build compiles them too, so a broken kernel fails there. Without extensions naga's WGSL has no 64-bit
  integers or subgroup operations: 64-bit sums are pairs of 32-bit words with a carry, and reductions go through
  workgroup memory instead of `subgroupAdd`. A step's parameters go in a small buffer at binding 0 rather than push
  constants (naga 31 calls them "immediates" and needs a capability for them).

### 4.3 One kernel source or two

The kernels are written twice, in MSL and WGSL, as long as they are few (fewer than about ten). Every kernel has a
test that runs both against the CPU's answer on the same input (§8). Translating one source (WGSL with `naga`, or
Slang) is reconsidered once there are more: today `naga` lacks pieces the aggregation needs (64-bit atomics on Vulkan,
some subgroup operations) *(unverified)*. G4 kept to this: the kernels made for a query have two generators, MSL and
WGSL, over one description of the query, and naga compiles the WGSL at run time (§12.11).

## 5. Design

### 5.1 A crate of its own: `pintaildb-gpu`

- Depends only on `pintaildb-common`. It knows typed buffers, not operators or plans.
- Holds: device discovery, the memory regions the GPU can read (§5.2), the kernels and their launch code, and a
  backend trait with two implementations: `metal` (`cfg(target_os = "macos")`) and `vulkan` (Linux and Windows).
- Behind a cargo feature `gpu`, off by default until step G3 shows a gain. A build without it has no GPU code.
- `unsafe`: Metal and Vulkan calls are FFI. `CLAUDE.md` allows new `unsafe` only in named crates. This crate needs the
  same exception as `pintaildb-capi`: `unsafe` at the FFI boundary only (creating buffers over memory, encoding and
  committing commands, waiting on them), each block with its `// SAFETY:` comment, and safe Rust behind it.
  **Agreed 2026-12-18** and written into `CLAUDE.md` §3.

```rust
pub trait GpuBackend: Send + Sync {
    fn info(&self) -> &GpuInfo;                        // name, shared memory or not, limits
    fn register(&self, region: &HostRegion) -> Result<RegionId>;   // once per region (§5.2)
    fn submit(&self, batch: Batch) -> Result<Pending>;            // one command buffer
}
pub struct GpuInfo {
    pub name: String,
    pub shared_memory: bool,   // false for a discrete card: the planner does not offer it (§10)
    pub max_threadgroup_memory: usize,
    pub has_int64_atomics: bool,
    pub subgroup_size: u32,
}
```

`Pending::wait` returns the partial results. The batch holds every buffer it reads (and the pinned blocks those are
in) until it is done, so nothing is freed or evicted while the GPU reads it.

### 5.2 Memory the GPU can read

The engine's data has to be in page-aligned regions the backend has registered once.

- **macOS, storage blocks.** The allocator (`pintaildb-common/src/alloc.rs`) already maps every storage block
  (`STORAGE_BLOCK_BYTES`, 256 KiB less the checksum) as a mapping of its own on macOS, so a block the buffer manager
  pins is page-aligned and 16 pages long. One `MTLBuffer` per block, made the first time the GPU reads it and kept
  with the block's buffer-manager entry until the block is evicted, gives the GPU the compressed column data with no
  copy.
- **Linux, storage blocks.** There the allocator does not map them: blocks come from glibc's heap, not page-aligned.
  Instead, once a GPU is in use, the allocator takes storage blocks from large regions of 64 MiB, each registered with
  Vulkan once (`alloc::regions`, §12.11). It is the allocator and not a provider trait of the buffer
  manager, as the draft had it: every block comes from there anyway, and storage needs no change. Storage still does not
  import the GPU crate.
- **Results and scratch.** Partial aggregate states, selection bitmaps and per-batch parameters live in a small pool of
  registered regions the backend reuses.
- Memory the GPU reads counts against `memory_limit` as it does now: it is the same memory.

### 5.3 Where it plugs in: a GPU pipeline operator

A pipeline whose every operator the GPU can run is replaced, when the physical plan is made, by one operator,
`PhysicalGpuAggregate`, which shows in `EXPLAIN` with the scan, filters and aggregates it took over:

- Source: `PhysicalTableScan` of a table in a database file. In-memory tables and file scans (Parquet, CSV) come
  later; their data is not in storage blocks.
- Filters: comparisons and `BETWEEN` on integers, `DATE`, `TIMESTAMP` and `DECIMAL` up to 18 digits, joined by `AND`;
  `IN` lists of constants.
- Projections: `+ - *` on those types, `CAST` between them, `CASE` with such conditions.
- Sink: `PhysicalAggregate` with no groups, or with `perfect_hash` set (groups of small integer ranges, which the
  planner already finds: `PerfectHashGroup`), and only `SUM`, `COUNT`, `COUNT(*)`, `MIN`, `MAX`, `AVG` on those types.
- Columns with no NULLs, by the row group's statistics; on Metal, with NULLs too since §12.8.

Everything else stays on the CPU, and a query the GPU cannot fully run in this pipeline runs as today. The choice is
made per pipeline, so a query can mix: Q1's aggregate on the GPU, its `ORDER BY` on the CPU.

How it runs:

1. Zone maps prune row groups on the CPU, as now.
2. The CPU walks the remaining row groups' column segments and builds a list for each batch (several row groups,
   millions of rows): the block, offset, compression and its parameters (bit width, frame of reference, RLE runs) for
   each column. It pins those blocks.
3. One command buffer per batch: decode, filter, project and aggregate in one kernel, or a few, without writing the
   decoded columns to memory. Each threadgroup writes its partial states.
4. While the GPU runs batch *n*, the CPU prepares batch *n + 1*. The query's interrupt is checked between batches.
5. When all batches are done, the partial states are added up on the CPU into the aggregate's states and the
   aggregate emits its rows as today.

### 5.4 Getting the same answers as the CPU

- **Integers and DECIMAL.** `SUM` of a `DECIMAL(18)` or `BIGINT` is a 128-bit sum on the CPU. GPUs have no 128-bit
  integers, and M1 has no 64-bit atomics. Each thread adds into a 64-bit register, which cannot overflow if
  `rows per thread × max |value| < 2^63`. The planner proves that from the row groups' min and max statistics, and
  otherwise does not offer the GPU. Threadgroups add their threads' sums with subgroup adds, as two 32-bit halves with
  a carry, into 64-bit partials, and the CPU adds the partials up in 128 bits. The answer is exact.
- **DOUBLE.** Without groups, the CPU adds `DOUBLE`s in morsel order so that a query gives the same answer every time
  (`PhysicalAggregate::morsel_states`); with groups on several threads, its own last digits differ from run to run (seen
  2026-12-23). Atomics on the GPU would add in a different order on each run. So the GPU
  path adds them in a fixed tree, the same on every run. Its last bits may still differ from the CPU's, which is
  not acceptable (decided 2026-12-20, §11), so `DOUBLE` sums stay on the CPU.
- **Overflow errors.** Where the CPU raises an error on overflow (a `CAST` that does not fit; not `SUM`, which widens
  its result), the GPU sets a flag in its results and the query reruns that pipeline on the CPU to
  raise the same error.

### 5.5 Kernels, by step

| Kernel | What it does |
|---|---|
| `decode_*` (device functions, not kernels) | uncompressed, constant, bit-packed with frame of reference, RLE: the row's value from the block at a given offset. Bit-packing runs 32 values per group, a good fit for 32-wide subgroups |
| `filter_project_aggregate` | per row: decode the columns used, evaluate the filter and projections (a small expression program, interpreted from parameters, as a GPU-side stack machine; generated source per query is a later choice), add into the thread's states |
| `aggregate_perfect` | groups by slot in threadgroup memory: one table per threadgroup when the groups fit (the experiment's `group_local`), per-thread partials for a handful of groups (Q1 has 4) |
| `reduce_partials` | adds up threadgroups' partials in a fixed order |

## 6. Steps

Each step has a measurement at the end that decides whether the next one starts.

| Step | What | Where | Gate to go on |
|---|---|---|---|
| **G0** | Redo the experiment from Rust: `objc2-metal` on the laptop, `ash` on the box's iGPU and on lavapipe. Measure bandwidth, dispatch latency, the cost of `newBufferWithBytesNoCopy` and of a Vulkan import, and a kernel that decodes bit-packed blocks | laptop, box | Rust reaches the Swift numbers on Metal (**met**, §12); Vulkan gives right answers on both box devices (**met**: RADV, lavapipe and the NVIDIA card, §12) |
| **G1** | `pintaildb-gpu`: backends, registered regions, the kernels of §5.5 on flat typed buffers; tests against the CPU | laptop, box | every kernel matches the CPU on random inputs and edge cases (**met**: M1 Pro, RADV, lavapipe and the NVIDIA card, §12.2) |
| **G2** | `PhysicalGpuAggregate` fed by the CPU scan: the CPU decodes vectors as today and copies them into registered regions. Q1 and Q6 at SF1 and SF10 | laptop | none: this step is expected to give little, as the CPU still decodes. It proves the operator, planning and results (**done**: results the same, 1.2–4.4x slower than the CPU, §12.3) |
| **G3** | The GPU decodes storage blocks itself (macOS: blocks are already GPU buffers, §5.2) | laptop | Q1 and Q6 at SF10, 8 threads: at least 1.5x faster than the CPU path, with results the same. **If not, stop here** and write down why. **Met** (§12.5) |
| **G4** | Vulkan: the buffer manager's block provider (§5.2), the same operator on Linux and Windows | box (RADV, lavapipe) | right answers; times recorded but not a gate, as the box's iGPU is small. **Met** (§12.11); not run on Windows |
| **G5** | Wider coverage: NULLs (validity bitmaps), more types, hash GROUP BY with a table in device memory (the experiment's `group_global`) for groups the perfect hash does not cover | laptop, box | each piece gains on the laptop or is not merged. NULLs (§12.8), runs (§12.9), `MIN` and `MAX` (§12.10) a table with a place for every value of the keys' ranges (§12.12) and a hash table where those are too many (§12.13) **do**; left are more types |
| **G6** | CPU and GPU together: the GPU as one more worker, taking runs of row groups from the same morsel queue as the CPU threads | laptop | gains over G3 alone. They share memory bandwidth, so this may give little |

## 7. Settings and how a user sees it

- `SET gpu = 'auto' | 'off' | 'force'`, built in §12.6. `off` is the default for the first release that has it (decided
  2026-12-23; `auto` was until then). `auto` uses the GPU for a scan and its aggregate by the rules of §12.6 and §12.21.
  `force` uses it wherever it can, for tests. The environment variable `PINTAILDB_GPU`, of the same values, applies
  where `gpu` is not set.
- Not built: `pintaildb_gpus()` lists the devices found: name, API, shared memory or not, and whether PintailDB would use it.
- `EXPLAIN` shows `GPU_AGGREGATE` with the scan, filters and aggregates it covers; `EXPLAIN ANALYZE` adds GPU time and
  batches.
- A device that fails (driver error, lost device) turns `auto` off for the process, and the query runs on the CPU;
  `EXPLAIN ANALYZE` says why. There is no warning yet.

## 8. Testing

- Kernel tests in `pintaildb-gpu` compare each backend with the CPU on random data, all supported types, the minimum
  and maximum of each, and empty and one-row batches.
- A corpus mode, `PINTAILDB_GPU=force`, as the forced-exchange mode of `DISTRIBUTED.md`: the whole corpus runs with the
  GPU taking every pipeline it can, and results must match.
- Where tests run: Metal tests on the laptop (`tools/remote.sh --local`, as the box is Linux); Vulkan tests on the box
  against both the iGPU and lavapipe. CI's Ubuntu runners have no GPU but can install lavapipe (`mesa-vulkan-drivers`),
  so the Vulkan kernels and `force` mode can run there too.
- Miri does not run GPU code; the crate's own safe code is tested as usual.

## 9. Measuring

- Laptop: TPC-H Q1 and Q6 at SF1 and SF10 against the CPU path of the same build (`SET gpu = 'off'`), at 1, 4 and 8
  threads, with `tpch-timing` as for other changes.
- Box: the same with `box.sh`, as its own set of numbers. Expected: the iGPU loses to the CPU. If it does not, that is
  worth knowing.
- Laptops with large iGPUs (AMD Ryzen AI, Intel Lunar Lake): no machine at hand. When G4 is done, a cloud instance or a
  borrowed laptop runs `tpch-timing` once; until then this design claims no gain for Intel or AMD.

## 10. Discrete GPUs later

Nothing here stops a discrete card later: `GpuInfo::shared_memory` is false for one, and the planner then does not
offer it. To use one, the Vulkan backend (which runs on the box's RTX 5060 Ti too) would add copies to VRAM and, to make
them pay, keep hot columns resident there across queries, with the buffer manager knowing which blocks have a copy in
VRAM. That is a cache design of its own, and a measurement on the box would come first.

## 11. Decisions needed

1. ~~The `unsafe` exception for `crates/pintaildb-gpu`, FFI boundary only (§5.1).~~ Agreed 2026-12-18.
2. ~~Whether a `DOUBLE` sum whose last bits differ from the CPU's is acceptable (§5.4).~~ Decided 2026-12-20: it is not.
   `DOUBLE` sums stay on the CPU, so that the `gpu` setting never changes a result.
3. Whether the gate of G3 (1.5x on Q1 and Q6 at SF10) is the right bar to go on with G4 onwards.

## 12. G0 results: Metal from Rust (2026-12-18)

`crates/pintaildb-gpu` (Metal backend, `bitpack.rs`, the kernels), measured with
`cargo run --release -p pintaildb-gpu --example g0` on the M1 Pro (Apple family 7, 32 KiB of threadgroup memory).
**The laptop was loaded throughout** (load 20–27 from other builds; it did not drop below 2 in 40 minutes),
so CPU times and latencies are pessimistic; GPU times were close to the quiet Swift run of 2026-12-17. Best of 5 after
a warm-up.

**Rust reaches the Swift numbers.** The same kernels, on memory the process allocated (a `Vec`) and gave Metal with no
copy, where Swift used memory Metal allocated:

| Query, 100M `INT32` rows | Rust, GPU wall | Swift 2026-12-17 (quiet) | Swift today (loaded) |
|---|---|---|---|
| `SUM(v)` | 2.8 ms | 2.6 ms | 3.9 ms |
| `GROUP BY k`, 100 groups | 5.4 ms | 5.2 ms | 6.4 ms |
| `GROUP BY k`, 8,000 groups | 7.0 ms | 5.7 ms | 7.0 ms |
| `GROUP BY k`, 1,000,000 groups | 39.2 ms | 37.5 ms | 38.1 ms |

**The GPU decodes bit-packed blocks where they are.** `sum_bitpacked` reads the storage's bit-packed groups
(`bitpack.rs` writes them as `storage/bitpacking.rs` does; the engine stores these columns the same way, `BitPacking`
in `pragma_storage_info`) through a table of block addresses: each 256 KiB block wrapped on its own, as the buffer
manager's pinned blocks would be. Answers equal the CPU's at every width 0–32 (`tests/metal.rs`).

| `SUM` of 100M rows | Bits | Blocks | GPU busy | GPU wall | Engine `SUM` (release, today, loaded) |
|---|---|---|---|---|---|
| `(i*104729+13) % 100` | 7 | 337 (88 MB) | 1.85 ms (54G values/s) | 2.2 ms | 19–27 ms (12 ms quiet, 2026-12-17) |
| `(i*104729+13) % 1000000` | 20 | 958 (251 MB) | 1.9 ms (131 GB/s) | 2.4 ms | 19–22 ms |

So on its simplest case the GPU path is about 5x the engine's quiet time, and 8–11x its time today under the same
load, from the same compressed format. The 7-bit kernel is limited by its
decoding, not by memory (47 GB/s); a kernel that decodes from 64-bit loads should do better.

**Costs:**

| What | Cost (loaded) | Meaning for the design |
|---|---|---|
| A command buffer, commit to completion (empty kernel) | min 145 µs, median 178 µs, p90 224 µs; GPU busy 5 µs | a batch needs milliseconds of work, or batches overlap (commit the next before waiting on this one) |
| Wrapping a 256 KiB block (`newBufferWithBytesNoCopy`) | median 3 µs, p99 8 µs | cheap enough to wrap a block when it is first pinned (§5.2) |
| Wrapping a 64 MiB / 1 GiB region | 20 / 57 µs | — |
| The GPU's first read of memory new to it | 6–10 ms per 251 MB, the same for blocks wrapped one by one, a region wrapped once, or memory Metal allocated (which also costs 21–25 ms to copy into) | a cost per page (about 0.5 µs per 16 KiB), not per buffer: the GPU maps the pages. A cold scan pays it once per block; the wrapped buffer has to stay with the block while it stays in memory |

### 12.1 Vulkan on the box (2026-12-18)

`src/vulkan.rs` (`ash`; memory imported with `VK_EXT_external_memory_host`) and the same kernels in WGSL, measured with
`cargo run --release -p pintaildb-gpu --example g0_vulkan` on the box (Ryzen 7 9700X, 16 threads, DDR5) at load 2–3
(another build), right after a reboot. **Every answer matched the CPU's on all three devices**
(`tests/vulkan.rs`). Unlike Metal, the bit-packed kernel reads one imported region of blocks, with group offsets
counted from its start: plain Vulkan has no table of buffer addresses (that needs `VK_KHR_buffer_device_address`), and
on Linux the design registers large regions anyway (§5.2).

| 100M `INT32` rows | AMD iGPU (RADV, 2 CUs) | RTX 5060 Ti, reading host memory over PCIe | CPU loop, 16 threads |
|---|---|---|---|
| `SUM(v)` | 20.7 ms (~20 GB/s) | 29.9 ms (~13 GB/s) | 12.7 ms |
| `GROUP BY k`, 100 groups | 51.1 ms | 64.7 ms | 24.4 ms |
| `GROUP BY k`, 8,000 groups | 56.0 ms | 68.5 ms | 28.7 ms |
| `GROUP BY k`, 1,000,000 groups | 870 ms | 715 ms | 144 ms |
| `SUM` of the 7-bit bit-packed column (88 MB) | 14.2 ms | 8.4 ms | 14.4 ms (the scalar decoder of `bitpack.rs`) |
| `SUM` of the 20-bit bit-packed column (251 MB) | 17.1 ms | 21.6 ms | 16.6 ms |

| Cost | AMD iGPU | RTX 5060 Ti | lavapipe |
|---|---|---|---|
| A submission, to its fence (empty kernel) | median 22 µs | 32 µs | 51 µs |
| Importing a 256 KiB block | median 41 µs, p99 124 µs | 62 µs | 0.1 µs |
| Importing a 64 MiB / 1 GiB region (pages not yet touched) | 9.9 ms / 152 ms | 7.9 ms / 136 ms | 0.2 µs / over its limit |
| First run over a freshly imported 251 MB region, then the second | 28–42 ms, then 15–17 ms | 21.6 ms both | 7.8 ms both (75 MB) |
| The same in the driver's own memory: allocating and copying, then the first run | 56–63 ms, then 15–18 ms | 43–57 ms, then 21.6 ms | 15 ms, then 7.8 ms |

What it shows:

- **The box's iGPU is slower than its CPU**, as §3 expected: 2 compute units read about 20 GB/s, while 16 threads read
  31 GB/s and decode as fast. It is a correctness and driver test bed. It does not say how a large laptop iGPU would do.
- **Importing on Linux is expensive**: about 150 µs per MiB (it pins the pages), against Metal's 3 µs per 256 KiB block
  and 57 µs for a whole GiB. Per-block imports as blocks are pinned are out. The Linux design holds: the buffer manager
  takes its blocks from large regions registered once and kept (§5.2).
- **The GPU's first read of imported memory costs again** (12–26 ms per 251 MB on the iGPU), as on Metal; memory the
  driver allocated has none, but filling it is a copy. Regions registered once and reused pay it once.
- **A discrete GPU reading host memory is held to PCIe** (10–13 GB/s here): slower than the CPU on every query but the
  7-bit column, whose 88 MB cross PCIe in 8.4 ms against the scalar CPU decoder's 14.4 ms. That is §2's argument
  measured: only data kept in its VRAM, or compressed hard, would change it (§10).
- **lavapipe's largest storage buffer is 128 MiB** (RADV and NVIDIA: 4 GiB), so it ran 30M rows: right answers, CPU
  speed, and 290 ms for the first run of a kernel (its JIT). The regions of §5.2 have to stay within each device's
  `maxStorageBufferRange`.
- **Submissions are cheap**: 22 µs on the iGPU against Metal's 145–220 µs on the loaded laptop. The laptop number needs
  its quiet rerun before the batch size of §7 is set.

### 12.2 G1: the scan, filter and grouped sums (2026-12-18)

`src/query.rs` describes a query as a plan of `u32` words that both backends' kernels read: the columns of a batch
of rows and where they are (flat, constant, or the storage's bit-packed groups, in up to four registered regions),
a filter, a group key and aggregates, as small stack programs on 64-bit integers that wrap (`Op`: column, constant,
`+ - *`, negation, the six comparisons, `and`, `or`, `not`). Two kernels in one command buffer, in MSL and WGSL:

- `aggregate`: each workgroup takes rows a grid stride apart (at most 1024 workgroups of 256), decodes the columns a
  program reads where they are, and adds the row's aggregates (`SUM` of a program, `COUNT(*)`) into its group's sums:
  each thread's own when groups times aggregates are at most 32 (Q1: 4 × 6), then reduced through workgroup memory;
  otherwise a table of up to 1024 sums in workgroup memory, a 64-bit add as two 32-bit atomics (no 64-bit atomics
  needed: the M1 has none in threadgroup memory). One 64-bit partial per workgroup and sum.
- `reduce_partials`: each sum's partials added in order into 128 bits.

Decoded on the GPU: flat `INT32`/`INT64` (dates and decimals as their integers), constant columns, and bit-packed
groups in modes CONSTANT, CONSTANT_DELTA and FOR at every width the storage writes, up to the type's. A plan with a
delta-FOR group (sorted columns: `l_orderkey`) is refused when it is built, as are more sums than a workgroup keeps;
RLE, NULLs, `MIN`/`MAX`, `DOUBLE` and strings are not in G1. Sums are exact while no workgroup's partial passes
`i64` (`Plan::rows_per_workgroup` times the largest value an aggregate adds); the operator of G2 checks that with
the columns' statistics. A group key outside its groups sets an error bit, and the query fails rather than drop rows.

Vulkan needs `shaderInt64` now (the three box devices have it; a device without it still runs the G0 kernels).

**Tests** (`tests/query.rs`): bit-packed columns written by the storage's own writer
(`pintaildb_core::storage::bitpacking`, a dev-dependency), so the kernels read the format the engine writes. Every
mode the GPU decodes, 1 to 70,001 rows, `INT32` and `INT64`; FOR at widths 0–63 (with those the storage rounds up to
the whole type); delta-FOR refused; a Q1-shaped query over three regions (date filter, 4 groups, sums of products of
decimals, 24 sums); 1000 groups in workgroup memory with every comparison and logical op; a key outside its groups;
no rows. All pass on the M1 Pro and on the box's RADV iGPU, RTX 5060 Ti and lavapipe.

**A Metal compiler crash.** On the M1 (macOS 27.3) the shader compiler service died
(`XPC_ERROR_CONNECTION_INTERRUPTED`) compiling a kernel that stores a `long` made of two words it loaded atomically
from threadgroup memory. Partials are now stored as two 32-bit words. Kernels that crash the compiler fail when the
device is opened, so a later macOS cannot break results silently, but `Device::open` would then fail as a whole.

**Wrapping a block again** (`examples/g1_rewrap.rs`, M1 Pro, 400 storage blocks of 100 MiB from the engine's
allocator, each wrapped; laptop at load 30–170, so times are high but the pattern held in three runs):

| Round | First run | Second run |
|---|---|---|
| fresh mappings | 4.3–6.7 ms | 1.3–2.2 ms |
| the allocator's kept mappings (the same addresses), wrapped again | 3.0–4.1 ms | 1.2–2.2 ms |
| the same live blocks, only wrapped again | 2.8–4.2 ms | 1.2–2.2 ms |

So part of the first-read cost belongs to each wrap (the GPU maps the buffer's pages), not only to memory new to the
process: about 2 ms per 100 MiB, against about 3 for fresh memory. A block's wrapped buffer therefore has to live as
long as the block's memory, not as long as one pin: the buffer manager keeps it with the block (and the allocator's
kept mappings would need theirs kept too to save it on reuse). That is G3's to build.

Still open:

- A quiet laptop rerun of the numbers above (`tpch-timing` rules: load below 2).

### 12.3 G2: the operator, fed by the CPU scan (2026-12-18)

`PhysicalGpuAggregate` (`pintaildb-core/src/execution/gpu_aggregate.rs`, `GPU_AGGREGATE` in plans) takes the place of
an aggregate when `PINTAILDB_GPU=force` and the GPU can run all of it. `SET gpu` (§7) came in §12.6. The pipeline
below is the CPU's; each thread copies the columns the aggregates read into a region it keeps for the query, and
sends 2^18 rows at a time.

It is planned for one grouping set whose groups are none or a perfect hash's, with `count(*)`, `count` of a column,
and sums of integer and decimal `+`, `-`, `*` and widening casts. Everything else stays on the CPU. Points the design
had left open:

- **Overflow.** A sum must carry the optimizer's proof that it fits 64 bits (`proven_no_overflow`). The proof is the
  rows times the largest magnitude, so it holds for any part of the rows, and no partial can overflow. The name
  `sum_no_overflow` alone is not enough, as a query may call that function itself. Tables without that proof (empty,
  all NULL, or no statistics) stay on the CPU.
- **Groups.** Q1's 4 groups are in 2^11 perfect hash slots, more than the kernel's table holds with Q1's sums. Each
  thread numbers the groups as it meets them, and the GPU gets the numbers. A batch with more groups than the table
  holds is added up on the CPU by `Query::reference`, which is right but slow.
- **NULLs.** A batch with NULLs in a column gets a validity column of 0 and 1 that the sums are multiplied by.
- **Workgroups.** The kernel ran 1024 workgroups for any batch, so 2^18 rows gave each GPU thread one row and the
  cost was all in reducing the sums. Workgroups now have 16 rows a thread (`ROWS_PER_THREAD`): Q1's kernel over 2^18
  rows went from 2.0 to 0.63 ms (417 M rows/s; about 490 M at 2^20), Q6's from 0.59 to 0.19 ms.
  Those are from one sweep in one process; a later run on its own, at load 49, took 1.5 and 0.47 ms for this batch
  size and the same 8.6 ms for 2^22 rows, so short batches vary a lot.

`pintaildb-database/tests/gpu_aggregate.rs` runs the same queries both ways and checks from the plan which ran on the GPU.
Q1 and Q6 give the CPU's results at SF1 and SF10. Times on the M1 Pro in ms, the median of the queries after the first
in a shell, the same build both ways (one-minute load 18 falling to 12, as other builds had
just ended, so not yet a quiet laptop; the rounds agreed closely at SF1, less so at SF10):

| Query | Threads | CPU | GPU | GPU / CPU |
|---|---|---|---|---|
| Q1 SF1 | 8 | 14 | 62 | 4.4 |
| Q1 SF1 | 1 | 64 | 155 | 2.4 |
| Q6 SF1 | 8 | 3 | 10 | 3.3 |
| Q6 SF1 | 1 | 10 | 12 | 1.2 |
| Q1 SF10 | 8 | 118 | 377 | 3.2 |
| Q1 SF10 | 1 | 702 | 1706 | 2.4 |
| Q6 SF10 | 8 | 32 | 46 | 1.4 |
| Q6 SF10 | 1 | 107 | 135 | 1.3 |

The first query of a process also pays 60–100 ms more at SF1, most likely for opening the device and compiling the
kernels.

Where Q1's time goes at SF1 (a traced build, under load): the GPU computes for 37–47 ms, the calls around it take
70–95 ms, and at 8 threads the threads together wait about 500 ms for each other, as the device takes one batch at a
time and each caller holds it until its batch is done. What this means for G3:

- Decoding on the GPU removes the CPU's scan and the copy, but not the waiting: batches have to overlap (several
  command buffers in flight, the next one filled while the last runs).
- At about 490 M rows/s, Q1's 60M rows at SF10 need about 120 ms in this kernel, which is what the CPU takes for the
  whole query. The gate asks for 1.5x faster, so the programs have to be compiled into kernels rather than
  interpreted op by op, or the gate cannot be met on Q1. That is cheap to try first, with `examples/g2_kernel.rs`.
- Opening the device has to happen outside the first query, or the compiled kernels have to be cached.

Not checked: Linux. The operator's Vulkan side type-checks, but the box did not answer on 2026-12-18, so neither the
operator nor the new workgroup rule has run there. `pintaildb-core` now depends on `pintaildb-gpu`, which is not
published; that has to be settled (published, or behind a feature) before this branch can merge.

### 12.4 Before G3: kernels compiled for the query (2026-12-18)

A prototype outside this repository (`../gpu-experiment/q1_kernels.swift`) generates Metal source for Q1 and compares
it with the crate's interpreted kernel, in one process, taking turns on the same made-up rows (Q1's value ranges and
group shares), each result checked against the CPU. Million rows per second by the GPU's clock, median of 21 runs; a
second run gave the same from 2^22 rows up, and at 2^18 was about three times slower for every kernel:

| Kernel | 2^18 | 2^20 | 2^22 | 2^24 |
|---|---|---|---|---|
| G2's query (flat columns), interpreted | 434 | 479 | 528 | 598 |
| the same, compiled | 943 | 1058 | 1108 | 1143 |
| and one `simd_sum` pass in place of a barrier tree per sum | 1254 | 1112 | 1119 | 1151 |
| and every group's sums masked, with no indexing by the group | 4280 | 3145 | 3772 | 3703 |
| all of Q1 (filter, both products) over bit-packed columns, compiled, indexed by the group | 882 | 1108 | 1178 | 1251 |
| the same, masked | 1428 | 1780 | 1917 | 1529 |

- Compiling alone gives 2x. Indexing each thread's sums by the group is the next limit: adding to all four groups
  under a mask is 3x faster again on flat columns. It costs more with every group, so it suits a handful of them; where
  it stops paying was not measured.
- All of Q1 at about 1.5 G rows/s makes about 40 ms for SF10's 60M rows, against 118 ms for the CPU at 8 threads
  (§12.3). The gate (1.5x) allows 79 ms, so about 40 ms are left for submitting, mapping blocks and reading results.
  This is worked out from 2^24 rows, not measured at SF10.
- A kernel never seen before took 24 ms to compile, so compiled kernels have to be kept by the shape of the query, and
  compiling belongs in the threshold of `gpu = 'auto'`.

In `pt_sf10.db`, `l_quantity`, `l_extendedprice`, `l_discount`, `l_tax` and `l_shipdate` are all
`BitPacking`, with no NULLs. `l_returnflag` and `l_linestatus` are `DICT_FSST`: the prototype had them as bit-packed
numbers, and G3 needs their dictionary codes read on the GPU and mapped to groups. The prototype also used one width per
column, only the frame-of-reference mode, and memory the GPU had already read.

So G3 starts from generated kernels (MSL from a `Query`'s programs and column sources), with the interpreted one kept
to check them against. Generating the same for Vulkan needs WGSL compiled at run time, which puts naga in the
shipped library rather than only in `build.rs`; G4 did so, everywhere but on macOS (§12.11).

### 12.5 G3: the GPU reads the blocks (2026-12-18)

`PhysicalGpuScan` (`execution/gpu_scan.rs`, `GPU_SCAN_AGGREGATE` in a plan) takes the place of a scan, its filter,
projections and aggregate. With `PINTAILDB_GPU=force`, on macOS, over `pt_sf10.db` (59,986,052 rows, all
of it in memory). Milliseconds, later runs in a shell, 8 rounds of a shell each way in turn, the first 3
runs of each left out; the results were the same in every run:

| 8 threads, SF10 | CPU median (best) | GPU median (best) | CPU / GPU, means | per round |
|---|---|---|---|---|
| Q1 | 121.5 (110) | 25 (25) | **4.8** | 4.6–5.0 |
| Q6 | 19 (16) | 11 (10) | **1.8** | 1.6–2.1 |

The gate is 1.5, so it is met, for Q6 by little. The machine was not quiet (load 9 to 15, from other builds). In an
earlier run in which other builds started, Q6 fell to 1.2 in one round and 1.6 over all, Q1 stayed above 4.
The shell shows whole milliseconds. At 1 thread the GPU takes about 26 ms for Q1 (CPU 650) and 18 for Q6 (CPU 97).

The first run of a query in a shell is another matter: Q1 132 ms (CPU 180), Q6 115 ms (CPU 54). It has the device to
open, a kernel to compile, blocks to wrap and the GPU's first read of each. A single small query is slower on the GPU.

How it works:

- The storage says where values are and decodes nothing (`TableSource::packed_column`): per vector of 2048 rows a block,
  a byte, a width, a base and a delta. Constant, constant-delta, frame-of-reference and uncompressed integers, and the
  codes of `DICT_FSST` strings, are all `base + row * delta + packed[row]`, so the kernel has no branch on the mode.
  Columns in other forms (deltas until §12.7; RLE until §12.9) and rows in memory are decoded by the CPU into shared
  memory.
- A string group, or an expression of one string column, is worked out by the CPU once per dictionary entry; the kernel
  looks codes up in that table. Zone maps skip row groups as they do for the CPU.
- The kernel is Metal source written for the query (`pintaildb_gpu::scan`), kept by its text; constants are arguments.
- Blocks stay wrapped for as long as they are in memory. The scanner holds weak references, so it keeps none there, and
  a batch holds its blocks until the GPU is done. Up to three batches of 32 row groups are with the GPU at a time.
- The kernel counts rows that pass the filter apart from those it put in a group. Where the two differ, or a column has
  a NULL (until §12.8), or there are too many groups or dictionary entries, nothing has been given out yet and the CPU's plan runs.

What was learned on the way:

- **Masked sums have a cliff.** §12.4 measured them with 4 groups. Q1's keys span 6 here (3 flags by 2 statuses, 4 of
  them used), and 36 sums of 64 bits a thread no longer fit its registers: the kernel fell from 1.2 G rows/s at 4 groups
  to 0.38 at 6, and Q1 took 214 ms. One table per threadgroup with atomic adds, which had looked like the slow way, does
  2.3 to 2.8 G rows/s at 6 groups and 1.7 with every row in one group. Each thread now keeps its own sums only up to 16
  of them (`MAX_MASKED_SLOTS`). Q6's kernel does about 8 G rows/s (`examples/g3_kernel.rs`).
- **Finding the blocks' values cost more than adding them up.** A bit-packed segment has its headers spread over the
  block, so reading them is a cache miss or two per vector: 16 ms for Q6 on one thread, with the GPU waiting. On all
  threads Q6 went from 17 ms to 11. Keeping the descriptions between queries would save most of what is left.

Not done or not known:

- Only macOS.
- NULLs send the whole query back to the CPU, after what the GPU did by then (until §12.8). So do strings
  outside group keys.
- `MIN` and `MAX` are not taken (until §12.10), nor sums the optimizer has not proven to fit 64 bits.
- The blocks of a batch are pinned; nothing was measured with a file larger than memory, or on battery.

### 12.6 `gpu = 'auto'` (2026-12-18)

Eight shapes of query were timed on the CPU and on the GPU over tables of 0.25 to 16 million rows of `lineitem` (stored by
PintailDB; warm, 8 threads and 1; load about 7). Milliseconds, CPU / GPU, 8 threads:

| Query | 1M rows | 4M | 8M | 16M |
|---|---|---|---|---|
| one sum | 1 / 1 | 1 / 1 | 2 / 1 | 3 / 2 |
| three sums | 1.5 / 1 | 2 / 2 | 4.2 / 3 | 7.7 / 5.4 |
| count with two filters | 1 / 1 | 2 / 1 | 4 / 2 | 7 / 3 |
| Q6 | 1 / 1 | 2.9 / 3 | 4.6 / 4.1 | 7.6 / 8 |
| sum of a product of three | 2.9 / 1.4 | 6.4 / 3 | 11.2 / 4.8 | 18.5 / 8 |
| sum by a string of 3 values | 3 / 1 | 8 / 2 | 17 / 2.8 | 28.5 / 4 |
| Q1 | 5 / 2 | 12.6 / 6 | 21.7 / 6.2 | 42.5 / 8.6 |
| sum by `l_linenumber` (stored as deltas) | 2 / 11 | 4.9 / 24 | 8.8 / 41 | 14.7 / 75 |

The row count hardly matters, but how a column is stored does. Where the GPU reads the columns as they are, it is level
or faster, and under 4M rows there are only a few milliseconds to win. Where the CPU first has to decode one, the GPU is 5
times slower at any size. Q6 at SF10 with one more filter, on `l_orderkey` (deltas), took 48 ms on the GPU and 35 on the
CPU, instead of 11 and 19. At one thread the picture is the same, with more to win.

So there is no model of costs. `auto` takes the GPU where all of this holds (`Scan::where_faster`):

1. At least 4 million rows are left to scan after the zone maps. (Until §12.8 no column read could
   have a NULL, either.)
2. Eight row groups, spread over those, are looked at: the GPU can read their columns as stored (the CPU may decode one
   in 16), and their blocks are in memory. Blocks on disk go to the CPU, those on a network are not even looked at.
3. The GPU is open and the kernel for the sampled row groups is compiled. If not, the CPU runs the query and a thread
   opens the one and compiles the other, for the next time. The scan then starts from the sample's strings and widths,
   so that its batches use that kernel.

Where a check on the way still rules the GPU out (a dictionary grown too large, say), the CPU's plan runs, as in §12.5.

At SF10, 8 threads, 6 shells each way in turn, with other builds at work (load 24 to 30). The runs of a shell, medians:

| | 1st run | 2nd | 3rd | 4th | 5th | from the 13th on |
|---|---|---|---|---|---|---|
| Q1 `off` | 150 | 128 | 128 | 126 | 122 | 125 |
| Q1 `auto` | 164 | 39 | 26 | 26 | 26 | 26 |
| Q6 `off` | 78 | 31 | 30 | 38 | 36 | 36 |
| Q6 `auto` | 86 | 39 | 38 | 36 | 22 | 17 |
| Q6 `force` | 165 | 26 | 18 | 19 | 18 | 20 |

- The first run of Q6 costs 86 ms, not the 165 of `force`: opening and compiling are on no query's bill. Whether the 8 to
  14 ms over `off` are the sample or noise was not settled.
- All 22 TPC-H queries at SF10 gave the same rows with `auto` as with `off`; `auto` took the GPU for Q1 and Q6 only.
- Four processes at once, medians: Q1 1364 ms on the CPU and 132 with `auto`, Q6 196 and 60.
- 60 processes that ended while their kernel was being compiled all ended cleanly.

Not done: a query that runs once never gets the GPU, however large it is. Nothing says why a query stayed on the CPU. The
4 million rows were measured on one machine, an M1 Pro.

### 12.7 Columns stored as differences (2026-12-18)

In the mode `DELTA_FOR` a value is the one before it, a frame, and its packed bits: rising columns such as `l_orderkey`
are stored so, and `l_linenumber`. Counted from the first value, value `row` of a vector is `base + row * frame` and the sum
of `packed[0..=row]`. That is the formula of the other modes with a running sum in place of the packed value, so a tile
has one more field that says which (`PackedVector::running`, `Running` in `pintaildb-gpu/src/scan.rs`).

- **Each SIMD group takes vectors of its own** in a kernel with such a column, and reads one 32 rows at a time from the
  first to the last: `simd_prefix_inclusive_sum` adds up the 32, and the last lane's sum goes on to the next. Nothing is
  shared between SIMD groups, so there is no barrier. The first try kept the threadgroup on one vector, adding up each
  SIMD group's 256 rows first to know where the next one starts; with one such column Q6's kernel took 1.9 ms for 3.9
  million rows, instead of 0.8. With vectors of their own it took 0.46 to 0.59, instead of 0.46.
- Metal's prefix sums are of 32 bits. Differences of up to 21 bits cannot pass that in 2048 rows; wider ones are summed in
  three parts.
- Kernels without such columns stay as they were. The new way of dealing out rows made Q1's kernel about 15% faster and
  Q6's 20% slower.
- Storage gives the base in 64 bits, so that types without a sign, whose differences do have one, come out right at any
  width. `CONSTANT_DELTA` lacked that: a `UINTEGER` column falling by a constant step was read wrongly with `force` or
  `auto` in the steps of §12.5 and §12.6. A unit test now rebuilds every value of every integer type from
  what storage says.
- A small integer group column whose values start at 0 is narrowed by the optimizer with a cast, which kept such
  aggregates off the GPU. It is read through now, where no value the narrower type lacks could land in a group.

`lineitem` at SF10, milliseconds, medians of 4 shells each in turn (load 7 to 10). "Before" is §12.6 with `force`, where
the CPU decoded the differences:

| Query | CPU, 8 threads | before | now | CPU, 1 thread | before | now |
|---|---|---|---|---|---|---|
| sum by `l_linenumber` | 35 | 252 | 6 | 229 | 553 | 8 |
| Q6 and `l_orderkey < 50000000` | 33.5 | 51.5 | 14 | 133 | 118 | 15 |
| sum of `l_orderkey` | 8 | 32 | 4 | 58 | 90 | 5 |
| count, a range of `l_orderkey` and a filter | 12 | 23 | 8 | 71 | 60 | 9 |
| Q6 | 23 | 12 | 11 | 97 | 15 | 13 |
| Q1 | 119.5 | 26 | 23 | 642 | 26 | 23 |

(One thread: one shell.) `auto`'s rule stays as it is, and now takes these queries, as their columns can be read. Of TPC-H
it still takes only Q1 and Q6, the others being joins. Over tables of 1 to 16 million rows the GPU was level or faster in
all eight shapes of §12.6: by `l_linenumber`, 3 / 1 ms at 4 million and 10 / 2 at 16. So `AUTO_MIN_ROWS` could be lower,
for a gain of a few milliseconds. What the CPU still has to decode: RLE, and columns with NULLs, which `auto` left to it
until §12.8.

The whole corpus ran with `PINTAILDB_GPU=force` and with `off` (M1 Pro). 26 files failed only with `force`. 22 of them check the
text of a plan or what the CPU's scan counts. Three read damaged files on purpose and got another error: storage now checks
the segments it describes and gives the CPU's errors, and a block that is not as its header says sends the query to the
CPU, where it had counted as a failure of the GPU, after which `auto` would have left the GPU alone for the process. One
(`recursive_cte_key_finalized_values`) passed in all 33 runs after that; §12.9 has why.

### 12.8 Columns with NULLs (2026-12-19)

Until here one NULL in a column kept a query on the CPU. Now a column that can have NULLs, by the table's statistics,
comes with a second one, of 1 where it has a value and 0 where not, which is a bit-packed column of one bit. The kernels
did not change: what NULLs mean is written into the query (`execution/gpu_scan.rs`).

- **Conditions** leave 1 only where they hold: a comparison holds where both its sides have values, and `IS [NOT] NULL`
  reads the validity. Nothing the GPU takes turns a condition around, so it need not tell false from NULL.
- **Sums** add the value times the validity, and have the count of the values beside them, where 0 makes the sum NULL.
  Sums that are the same are added up once. `count(x)` needs the validity only, so it takes any numeric column.
- **Averages** of a column are taken as such. Without NULLs the optimizer writes them as a sum over a count that is there
  already, but with NULLs each has a count of its own and may stay an `avg`, which kept Q1 with NULLs on the CPU. No one
  has proven that their sums fit 64 bits, so the column's statistics have to.
- **Groups.** The NULLs of an integer column get the number after its largest value, those of a string column the number of
  the dictionary's entry for NULL.
- **Where validity is stored.** As a bitmap (`Uncompressed`), which the GPU reads in place; as a constant; inside the
  dictionary for strings; or as `Roaring`, for few NULLs or long runs, which the CPU turns into bits, with the CPU scan's
  own code, and copies to memory the GPU shares.

The 60 million rows of `lineitem` at SF10, where a tenth of `l_quantity`,
`l_discount` and `l_returnflag` was made NULL (bitmaps, dictionary) and 0.2% of `l_extendedprice` and `l_shipdate`
(`Roaring`). Milliseconds, medians of 3 shells each in turn (one thread: one shell), with other builds at work (load 14
to 21). §12.7 left the rows with NULLs to the CPU:

| Query | CPU, 8 threads | GPU | CPU, 1 thread | GPU |
|---|---|---|---|---|
| Q6, no NULLs | 19 | 11 | 95 | 13 |
| Q6, NULLs | 46 | 30 | 243 | 31 |
| Q1, no NULLs | 155 | 29 | 635 | 26 |
| Q1, NULLs | 354 | 66 | 1742 | 66 |
| sum, a tenth NULL | 36 | 5 | 211 | 6 |
| sum, 0.2% NULL | 26 | 8 | 139 | 9 |
| count, a tenth NULL | 32 | 4 | 155 | 6 |
| count where one is NULL and a filter | 42 | 5 | 220 | 10 |
| by a string with NULLs, sum and count | 152 | 10 | 855 | 11 |

NULLs cost the GPU more columns to read and more sums, about 2.5 times the time of Q1 and Q6 without them; they cost the
CPU as much. `auto`'s rule no longer asks about NULLs, and is as it was otherwise.

With `PINTAILDB_GPU=force`, the corpus fails in 24 files more than with `off`: the 22 of §12.7 that check plans and counts, and
two that read from the network and failed for that. It found one mistake on the way: `avg(x) EXPORT_STATE`, whose result is
the state, was taken for an average. Still the CPU's to decode: RLE (until §12.9). Still the CPU's whole: `MIN`, `MAX` (until §12.10), averages of expressions,
sums of a column the statistics know no bounds of (nothing but NULLs, say), strings outside group keys (until §12.14).

The test of this compares the GPU with the CPU after inserts, updates, deletes and a checkpoint, and found a bug of the
CPU's: after some checkpoints its filtered scan lost rows. The fix is work of its own, on `main`.

### 12.9 Columns stored as runs (2026-12-19)

An `RLE` segment has the value of each run of equal rows once, and after them how many rows each run has, in 16 bits. The
GPU's threads each take rows 256 apart, so none can walk the runs. What tells a thread its row's run is made by the CPU:

- **For every 32 rows, 8 bytes** (`PackedRuns`): a bit for each row that starts a run, and how many runs start before them.
  A row's run is that number plus the bits up to its own: one load and one count of bits, whatever the length of the
  runs (`run` in `pintaildb-gpu/src/scan.rs`). The CPU writes them from the lengths alone (`rle_runs`), on all threads.
- **The values stay in their block**, where the GPU reads the one at that place as it reads any packed value. They have no
  sign there, so those of a narrow type with values below 0 are copied, widened: one a run.
- The kernel's loop is as it was, and kernels of batches without runs are the same as before.

A table of the 60 million rows of `lineitem` at SF10, sorted by `l_shipdate`, `l_discount`, `l_linenumber` and `l_quantity`.
All four are `RLE`, `l_quantity` with short runs, and `neg` is a small integer made of `l_discount` with values below 0.
Milliseconds, medians of 3 shells each in turn (one thread: one shell), load 7 to 10. "Before" is §12.8 with `force`:

| Query | CPU, 8 threads | before | now | CPU, 1 thread | before | now |
|---|---|---|---|---|---|---|
| Q6 (a year of the seven, by zone maps) | 5 | 23 | 5 | 22 | 73 | 7 |
| Q6 without the dates | 20 | 99 | 13 | 120 | 346 | 32 |
| Q1 | 102 | 142 | 38 | 628 | 465 | 41 |
| sum of `l_discount` | 6 | 37 | 5 | 45 | 91 | 5 |
| sum of `l_quantity` | 18 | 56 | 7 | 121 | 220 | 24 |
| sum of `neg` | 7 | 28 | 5 | 42 | 82 | 6 |
| by `l_linenumber`, count and sum | 63 | 97 | 10 | 429 | 332 | 28 |
| count with two filters | 23 | 92 | 10 | 149 | 327 | 27 |

`auto` used to leave these to the CPU, and takes them now. Where the CPU takes 5 ms there is nothing to win. With short
runs the CPU's part shows: 24 ms on one thread, and 7 on eight. Without runs nothing changed
(§12.8's queries, two builds in turn).

Left to the CPU to decode: segments that end within a vector, runs of no rows, narrow integers below 0 that are not
compressed, and types the GPU does not read.

With `PINTAILDB_GPU=force` the corpus fails in 25 files more than with `off`: the 22 of §12.7, and three for time, on a laptop
busy with other builds, which pass alone. One of them is `recursive_cte_key_finalized_values`, whose queries may take 10
seconds: a recursive query of thousands of steps has an aggregate of a few rows in each, and `force` sends every one to the
GPU, at about 2 ms (a thousand of them: 2 s, instead of 15 ms). `auto` leaves them to the CPU.

### 12.10 `MIN` and `MAX` (2026-12-19)

A thread that keeps its own sums can keep a smallest or largest value as well, but a threadgroup's shared table needs an
atomic maximum, and an M1 has none of 64 bits. So what is kept has 32 (`Largest` in `pintaildb-gpu/src/scan.rs`):

- **For `max`, how far a value is from the column's smallest, plus 1; for `min`, how far it is from the largest, plus 1**,
  by the table's statistics. The kernel then knows one thing only, the largest value, and 0 says that there was none: so
  NULLs need no count beside them, and a group of nothing but NULLs gives NULL.
- A column whose values are 2^32 - 1 or more apart stays on the CPU (until §12.19). Dates, prices and most ids are within that.
- **A value the statistics do not know of** must not be lost or wrap around. The kernel puts such a row in no group, as it
  does a row whose key is outside its range; the counts then differ, and the CPU's plan runs.
- It takes columns of integers, decimals and dates. Expressions, strings and floating-point numbers are the CPU's.

`lineitem` at SF10, milliseconds, medians of 3 shells each in turn (one thread: one shell). Other builds were running
(load 31 to 54), so the 8-thread numbers of the CPU are worse than on a quiet machine; those of one thread suffer less:

| Query | CPU, 8 threads | GPU (`auto`) | CPU, 1 thread | GPU (`auto`) |
|---|---|---|---|---|
| `min` and `max` of a price, a filter | 58 | 12 | 230 | 9 |
| `max` of a date, a filter | 50 | 16 | 154 | 9 |
| `min` and `max` of a date, by flag | 196 | 9 | 665 | 8 |
| four, by flag and status | 134 | 12 | 747 | 21 |
| `min` and `max` of `l_orderkey`, by `l_linenumber` | 70 | 7 | 381 | 9 |
| sum, `max` and `avg`, by flag | 218 | 12 | 1056 | 14 |

With no filter or group the optimizer answers from the statistics, as before. With `PINTAILDB_GPU=force` the corpus fails in
23 files more than with `off`, all of which check plans or what the CPU's scan counts: the 22 of §12.7, and
`partition_stats_exactness`, which wants to see the CPU's scan for a `min` and `max`.

### 12.11 G4: the same scan on Vulkan (2026-12-19)

`SET gpu = 'force'` runs the aggregates of §12.5 to §12.10 on a Vulkan GPU that shares memory with the CPU, from the
storage's blocks and with the same operator and plan. Only the scanner differs (`vulkan_scan.rs` beside
`metal_scan.rs`), and the kernels' generator (`scan_wgsl.rs`).

**The kernel** is WGSL made from the query and compiled to SPIR-V by naga when the query first needs it, so the library
carries naga on every system but macOS.

- It uses no subgroup operations, as the number of lanes differs between vendors, and no 64-bit atomics. A sum is two
  words of 32 bits with a carry.
- Up to 16 groups, each thread keeps its own sums and adds them up at the end. With more, the threads of a workgroup
  add into a shared table.
- A vector of differences is summed up in workgroup memory, 8 rows to a thread.
- **There are no addresses**: the kernel gets an array of up to 256 buffers, and a column's place is the number of a
  buffer and an offset. All threads of a workgroup are in the same vector, so the index is the same for all of them. A
  device without `shaderStorageBufferArrayDynamicIndexing` is not offered.
- What does not fit a device's workgroup memory is found out before the scan starts, and the CPU's plan runs.

**The blocks.** Importing memory costs about 150 µs per MiB (§12.1), so it has to happen once. From the moment a
Vulkan scanner exists, the allocator takes storage blocks from regions of 64 MiB, and the scanner imports each region
once and keeps it.

- Regions lie in one reserved range of 256 GiB of addresses, so finding a block's region is a subtraction.
- **A region is never given back.** Freed blocks are used again, but the process keeps its highest use of blocks until it
  ends. This happens only once a GPU is in use.
- A block from anywhere else is copied into the driver's memory: one read before the GPU was opened, one of another
  size, or one in a program that does not use our allocator. So answers do not depend on regions.
- Windows has no regions, so there every block is copied. **It has not been run on Windows**, or compiled for it: the
  crate now needs `pintaildb-common`, whose zstd needs Windows' C headers.

**`auto` stays on the CPU** outside macOS. The rule of §12.6 was measured on an M1 Pro, and the one shared-memory GPU at
hand loses to its CPU's 16 threads on Q1 and Q6 and gains little elsewhere (below). A large laptop iGPU may well win, and
would need its own numbers first.
`PINTAILDB_GPU_DEVICE` picks a device by its number, also one that `gpu` would not choose, for tests.

**Results.** `tests/scan.rs` and the engine's `gpu_aggregate` tests pass on the box's three devices. The corpus with
`force` (on the iGPU) fails in the same 23 files more than with `off` as on the laptop (§12.10). One file that reads
from the network failed only with `off`.

`lineitem` on the box, milliseconds, medians of 6 runs in 2 shells each in turn, every result equal to the CPU's. Other
builds were running (load 7 to 11), which slows the CPU's 16 threads more than the GPU:

| SF10 | CPU, 16 threads | CPU, 1 thread | AMD iGPU | RTX 5060 Ti | lavapipe, 16 threads |
|---|---|---|---|---|---|
| Q1 | 85 | 567 | 170 | 70 | 863 |
| Q6 | 20 | 89 | 60 | 49 | 198 |
| `min` and `max` of a date, by flag | 53 | 415 | 37 | 10 | 169 |
| `min` and `max` of `l_orderkey`, by `l_linenumber` | 43 | 301 | 40 | 6 | 258 |

| SF1 | CPU, 16 threads | CPU, 1 thread | AMD iGPU | RTX 5060 Ti | lavapipe, 16 threads |
|---|---|---|---|---|---|
| Q1 | 9 | 53 | 19 | 7 | 44 |
| Q6 | 2 | 11 | 6 | 5 | 15 |
| `min` and `max` of a date, by flag | 6 | 40 | 3 | 2 | 7 |
| `min` and `max` of `l_orderkey`, by `l_linenumber` | 5 | 28 | 5 | 1 | 24 |

- The iGPU's 2 compute units do the work of several CPU threads, but not of 16: Q1 takes it twice as long and Q6 three
  times. It wins where the CPU has one thread.
- The discrete card reads the same blocks over PCIe, with no copy in its own memory. It wins on narrow columns and loses
  on Q6, where more bytes have to cross. It is not a target (§10); this is only what the same code does there.
- The first run of a query costs about 0.1 to 1 s on the GPUs and 3 s on lavapipe, where the driver compiles the kernel.
  The very first ones on this box took 6.5 s (iGPU) and 13.5 s (RTX); why was not looked into.

**Metal is unchanged.** On the laptop with `main` merged in, the 22 TPC-H queries at SF10 give the same results with
`auto` and `off`, and Q6 takes the same time as in §12.10's build, run in turn (12–13 ms on the GPU, 18 ms on the
CPU's 8 threads, load 8). The corpus with `force` fails in the same 23 files more than with `off` as in §12.10.

### 12.12 Groups by many values (2026-12-19)

A threadgroup has memory for 2,048 sums, so groups by a date, a supplier or a part were the CPU's. Now, where the groups
do not fit, **all batches add into one table in the memory the CPU shares** (`Shape::shared`, `GroupTable`), on Metal and on
Vulkan:

- It has a place for every combination of the values in the keys' ranges, by the columns' statistics: no hashing. There may be
  up to twice as many places as the table has rows.
- A group is its rows in one word, two words for each sum (a 64-bit addition is two atomic ones with a carry, and the
  second is left out where it would add 0), and one for each largest value.
- A row whose key is outside its range is counted in the table's last word; if there is one, the CPU's plan runs.
- The table counts against `memory_limit`. Where there is no room for it, the CPU's plan runs, which can spill.
- The CPU's threads read the groups out of it as morsels of a parallel source, 65,536 places at a time.
- Strings among the keys have room for a few more than the first batch has. If more come, the CPU's plan runs.

**Passes.** Rows of random groups in a large table are slow: 60M rows into 2M groups took 46 ms for a table of 24 MB, 97
for 40 MB, 284 for 56 MB and 478 for 72 MB. So a batch goes over its rows several times, each time for a range of groups that
takes 16 MB, in the same command buffer. The last of those took 120 ms then, and parts of 12 to 32 MB are alike. Sorted keys need one pass, and
get it: the bits of the first key's tiles say how far apart the values of a vector can be. Only Metal does this so far.

**`auto`** takes such a table for groups by two or more columns, or by one of at least 65,536 values (131,072 since §12.18), and where there are at
least two rows for every place. With fewer values of one column, the CPU's threads keep their own sums by slot,
which is faster than atomics in shared memory.

`lineitem` at SF10, milliseconds, medians of 6 runs with 8 threads and of 1 with 1, results the same in both modes, on a fairly quiet
machine (load 4 to 12):

| Groups | CPU, 8 threads | GPU | CPU, 1 thread | GPU | `auto` |
|---|---|---|---|---|---|
| 2,526 dates, 1 sum | 16 | 44 | 110 | 45 | CPU |
| 2,526 dates, 4 sums and a count | 56 | 96 | 350 | 96 | CPU |
| date, flag and status, 4 sums and a count | 266 | 105 | 1552 | 106 | GPU |
| date and line number, 1 sum | 164 | 39 | 951 | 40 | GPU |
| 100,000 suppliers, 1 sum | 35 | 41 | 563 | 45 | GPU |
| 100,000 suppliers, 4 sums and a count | 271 | 115 | 1119 | 117 | GPU |
| 2,000,000 parts, 1 sum | 399 | 50 | 1474 | 78 | GPU |
| 2,000,000 parts, 4 sums and a count | 850 | 142 | 3254 | 208 | GPU |
| 2,000,000 parts, `avg`, `min` and `max` | 894 | 92 | 3320 | 139 | GPU |
| 15,000,000 orders in a range of 60,000,000, 1 sum | 120 | 120 | 563 | 332 | CPU |

For the orders the GPU needs 35 ms, and the CPU the rest, to read 60 million places of which a quarter have rows.

Two wide keys together (`l_partkey, l_suppkey`) have a range of 2 * 10^11 and need a hash table: §12.13. **Left:** with one thread,
`auto` leaves dates to the CPU though the GPU is faster there.

### 12.13 A hash table for wide keys (2026-12-19)

Where the keys' ranges have more than twice as many combinations as the table has rows, the shared table of §12.12 becomes a
hash table (`Shape::hashed`), on Metal and on Vulkan. A group's *number* is its place among all combinations, of up to 46 bits.

**One word claims a place.** A number of more than 32 bits does not fit what an M1's GPU can exchange atomically, and two words need
threads that wait for each other, which a GPU does not promise to let finish. So the number is mixed (`Scramble`: two rounds of a shift and an
odd factor, modulo 2^bits) into another of as many bits, and nothing is lost: the mixing can be undone. Its highest bits
are the first place to look at. The rest of it (up to 23 bits) and how many places further the group lies (8 bits) fit one word
with a bit that says "taken", which a 32-bit compare-and-exchange writes. The CPU gets the number back from the place and the word.
A row that finds no place in 256 is counted, not added.

**Growth.** How many groups there are is known only at the end.

- The first batch has 4 row groups and a table that has room if every row is a group.
- Each batch counts the groups it brought. The next one's are taken to come at up to 1.25 times the last one's rate. If more than 6
  of 10 places would be taken, the CPU waits for the batches under way and moves the groups into a larger table.
- As a mixed number's highest bits choose the place, groups keep their order, so each thread moves a part of its own.
- Where a batch still had rows without a place, the scan starts again with 4 times the places.
- Both tables count against `memory_limit` while groups are moved. Without room for them the CPU's plan runs.

**Passes** are as in §12.12, 16 MB of places at a time, and always, as mixed numbers are all over the table.

**`auto`** takes hash tables, except where nearly every row is a group: if 9 of 10 rows were one after the second batch, the CPU's plan runs. For
60M groups the groups themselves are the work, and the CPU has to read them out of a table of 2 GB. That plan's rows are collected
before they go on, which costs more than the two batches did, so the process remembers the keys and the next query
by them is the CPU's from the start.

`lineitem` at SF10, milliseconds, medians of 6 runs with 8 threads and of 1 with 1, results the same in all modes (load 3 to 10):

| Groups | CPU, 8 threads | GPU | CPU, 1 thread | GPU | `auto` |
|---|---|---|---|---|---|
| part, supplier (8M), 1 sum | 880 | 225 | 3000 | 494 | GPU |
| part, supplier, 4 sums and a count | 3603 | 931 | 5009 | 1338 | GPU |
| part, supplier, of a year (Q20) | 142 | 167 | 660 | 405 | GPU |
| supplier, ship date (53M), 1 sum | 760 | 1274 | 5024 | 3312 | CPU |
| order, line number (60M), 1 sum | 566 | 1460 | 4402 | 3394 | CPU |

A table of 30M rows with sparse `BIGINT` keys, one sum, medians of 4 (load about 4):

| Groups | CPU, 8 threads | GPU | CPU, 1 thread | GPU |
|---|---|---|---|---|
| 3 | 30 | 48 | 185 | 51 |
| 100 | 38 | 31 | 222 | 31 |
| 3,000 | 38 | 27 | 214 | 27 |
| 50,000 | 60 | 25 | 277 | 28 |
| 1,000,000 | 306 | 55 | 616 | 83 |

With 8 threads `auto` loses a little in two cases it does not tell apart from the others beforehand: with a handful of groups, where the
GPU's threads wait for each other's additions (3 groups: 48 ms against 30), and where a filter leaves few rows, as the GPU decodes all of them
in each pass (Q20's year: 167 against 142).

**Vulkan** gives the CPU's results on the box's three devices, and is slower than its 16 threads in most cases, so `auto` stays with the CPU
there (load 4 to 16): part and supplier took 1341 ms on the integrated Radeon and 2137 on the GeForce, against 1229 and 1178 on the CPU. The
Radeon was faster with 2 million parts (607 against 845). The GeForce adds into memory of the host across PCIe, which is worst where few groups are met often: 15 s
for 2,526 dates, 1.2 s for 2 million parts. It would need its table in its own memory.

**Left:**

- Keys of more than 46 bits together, which need a second word.
- A plan for the CPU that streams its rows when it takes over.
- Growing the table on the GPU.
- More passes than one on Vulkan, and a table in the memory of a GPU that has its own.

### 12.14 More types (2026-12-19)

- **Conditions on a string column.** Any expression of one string column that is true or false (`=`, `IN`, `LIKE`, `length(s) = 2`,
  `s IS NULL OR s > 'x'`) is worked out by the CPU once per entry of the dictionary, as a group key was already, and the kernel looks
  up 1 or 0. `count(s)` is the same with `s IS NOT NULL`. It needs `DICT_FSST` with at most 256 entries in a segment, as string
  groups do; else the CPU's plan runs.
- **An expression that fails for an entry** sends the query to the CPU: the entry may be in no row the filter leaves, as in
  `WHERE s <> 'x' GROUP BY s::INTEGER`.
- **`BOOLEAN`, `ENUM`, `TIME` and all `TIMESTAMP`s** are read as the integers the storage has: in comparisons, as group keys where the
  range allows, in `count`. `BOOLEAN`s stored as Roaring are made into bits by the CPU, as validity is (§12.8).
- **`ts::DATE` and `date_trunc` by day, hour, minute or second** of a `TIMESTAMP` as group keys: the value divided by the unit, rounded
  down. The group's number gives the date or timestamp back. The statistics give the range; a column that has infinity in it
  is the CPU's, as that is in no day.

**A GPU divides 64-bit integers slowly.** With a division in the kernel, 30M rows by day took 37 ms of the GPU's time, where other
groupings took 4 to 8. The kernel now multiplies by 2^64 / divisor, which the CPU passes as a constant, and adds 1 where the rest is
still the divisor or more: 8 ms, and exact for every 64-bit number.

`auto` used to leave one key of few groups to the CPU, which has a place for each value of an integer column. It has none for an
expression, so groups by a time go to the GPU from any number of groups on.

Milliseconds with 8 threads, medians of 9 runs, results the same in all modes (load 4 to 6). The first four rows are `lineitem` at SF10
(60M rows), the others a table of 30M rows:

| Query | CPU | GPU | CPU / GPU |
|---|---|---|---|
| ship mode `=` | 19 | 12 | 1.6 |
| ship mode `IN`, instruction `=`, quantity `<` | 38 | 15 | 2.5 |
| return flag `=`, by supplier | 36 | 15 | 2.4 |
| ship mode `LIKE`, by return flag | 86 | 9 | 9.6 |
| `WHERE` a boolean, half of the rows | 11 | 5 | 2.2 |
| `WHERE` a boolean, few rows | 7 | 4 | 1.8 |
| by boolean | 27 | 6 | 4.5 |
| by boolean and enum | 76 | 8 | 9.5 |
| a range of timestamps, half of the rows | 10 | 5 | 2.0 |
| by day, rows in order of time | 39 | 8 | 4.9 |
| by day, rows in any order | 44 | 15 | 2.9 |
| by hour | 105 | 20 | 5.2 |
| by hour and page | 498 | 50 | 10.0 |
| by day and enum, where page `<>` | 129 | 20 | 6.5 |
| by minute (1M groups) | 301 | 25 | 12.0 |

`auto` takes the GPU for all of them once the kernel is compiled. Measured apart, it was level with the CPU for the boolean that few rows
have (6 to 7 ms) and little faster for the range of timestamps (8 to 9).

**Checks.** The corpus with the GPU off fails in the same files as before. With `PINTAILDB_GPU=force` seven more fail, all of
which look for the row groups scanned in the plan, which the GPU's operator does not print; without those checks they pass. On the box the
GPU tests pass on all three devices; nothing was timed there.

**Left:**

- ~~`DOUBLE` in comparisons, `min` and `max`~~ Done in §12.24; its sums stay on the CPU (§11).
- `HUGEINT`, `UBIGINT` and decimals of more than 18 digits, whose values do not fit a signed 64-bit integer.
- ~~`min` and `max` of timestamps more than 71 minutes apart, which need more than 32 bits.~~ Done in §12.19.
- ~~`year(d)`, `date_trunc('month', d)` and other expressions of a date.~~ Done in §12.16.

### 12.15 FILTER and CASE (2026-12-19)

- **`FILTER (WHERE ...)`** of `count`, `sum`, `avg`, `min` and `max`: the condition becomes part of whether the row has a value, as
  validity is (§12.8). A group no row of which passes has a count of 0, and so NULL or 0 as the CPU gives.
- **`CASE`** in what `sum` and `avg` add up, also within arithmetic and widening casts, and in what `count`, `min` and `max` take, if its
  branches are columns or constants. A program for the value and one for whether it is not NULL are made side by side. A new op, `Select`,
  takes one of two values.
- **Every branch is computed for every row**, and wraps where the CPU would fail. That is right as long as the branches the CPU takes do
  not overflow: the optimizer proves so of a `sum_no_overflow`, whose `CASE` has the bounds of all its branches. Other sums are the CPU's.
- **A condition on a string that fails for an entry** sends the query to the CPU, also if it is in a branch no row reaches.
- **Conditions** can be `IN`, `NOT IN`, and `NOT` of others, in `WHERE` too: `NOT` is moved inwards, down to a comparison, as 0 in the
  kernel stands for both false and NULL.

**A row that adds 0 to a group in a shared table is not added.** Three sums with a `FILTER` by supplier, each with its count, are seven
atomic additions a row, though a row passes one of the filters: 157 ms, where the CPU takes 122. With a test for 0 before each addition it is
71 ms, and two counts by hour are 16 ms instead of 31. Sums without a condition pay for the test: by minute 28 ms instead of 26.

Milliseconds with 8 threads, medians of 9 runs (the sixth row: of 6), results the same in all modes (load 5 to 7). The first
four rows are `lineitem` at SF10 (60M rows), the others a table of 30M rows:

| Query | CPU | GPU | CPU / GPU |
|---|---|---|---|
| share of two ship modes in the revenue (`CASE`, as in Q14) | 131 | 12 | 10.9 |
| two counts by ship mode (`CASE`, as in Q12) | 89 | 8 | 11.1 |
| two sums and a count, each of some years (`FILTER`) | 61 | 10 | 6.1 |
| three sums by supplier, one per return flag (`FILTER`) | 120 | 71 | 1.7 |
| a sum where a boolean holds (`CASE`), and one of all | 14 | 6 | 2.3 |
| two counts by hour (`FILTER`) | 115 | 16 | 7.2 |
| by enum: `max` with a `FILTER`, `avg` of a `CASE` | 43 | 8 | 5.4 |

`auto` takes the GPU for all of them once the kernel is compiled. Sums of columns with NULLs take as long as before.

**Checks.** On the laptop all GPU tests pass, and the corpus, with the GPU forced and off, fails in the files it failed in before,
and in some that read from the internet, which did not answer in time. On the box the GPU tests pass on all three
devices; nothing was timed there.

**Left:** a `CASE` of strings, `x IS NOT DISTINCT FROM y` and a condition that is itself added up (`sum((x > 3)::INTEGER)`), arithmetic in
conditions, and all that §12.14 lists.

### 12.16 Groups by the calendar (2026-12-20)

Groups of a `DATE` or `TIMESTAMP` column whose bounds the statistics know:

- **`date_trunc`** to the year, quarter, month, week and day, of both types, and a cast of that to `DATE`. Down to the second it was there
  for timestamps (§12.14).
- **Parts:** `year`, `quarter`, `month`, `dayofweek` and `isodow`, and of timestamps `hour` and `minute`. `extract` and `date_part` with a
  constant part are bound as these functions.

**A month is computed, not looked up.** A new op, `Month`, gives a day's month counted from January of the year 0, in 32-bit integers,
with the years starting in March so that the leap day comes last. Years and quarters are that divided by 12 and 3. A lookup table by the
date, which §12.14 had in mind, would need an entry per day of the column's range. Weeks and weekdays are divisions by 7. A unit test
compares the op with the CPU's calendar for every day of the years 1 to 9999, and a kernel test runs it on the GPU.

A part that starts over again (month, weekday, hour) always has all its groups, so it needs few places in the table whatever the
column's range.

**The CPU keeps** columns with an infinite value or, for the calendar, one outside the years 1 to 9999; `TIMESTAMPTZ`, `TIME`, `decade`,
`week`, `day`, `dayofyear`, `yearweek`; and expressions of a part, such as `year(d) + 1`.

Milliseconds with 8 threads, medians of 6 runs, results the same in all modes (load 8 to 11). The first four rows are `lineitem` at
SF10 (60M rows), the others a table of 30M rows:

| Query | CPU | GPU | CPU / GPU |
|---|---|---|---|
| revenue by month (`date_trunc` of a `DATE`) | 1,362 (540) | 13 | 105 (about 40) |
| revenue by year | 130 | 16 | 7.9 |
| by year, month and ship mode | 354 | 23 | 15.4 |
| by week (`date_trunc` of a `DATE`) | 1,134 (270) | 16 | 73 (about 17) |
| timestamps by month | 310 | 10 | 29.6 |
| by weekday and hour | 124 | 12 | 9.9 |
| by hour of the day | 32 | 12 | 2.8 |

**Two of these say more about the CPU than about the GPU:** its `date_trunc` of a `DATE` column goes one `Value` at a time, as only
timestamps have a typed kernel. In brackets is the CPU with the column cast to `TIMESTAMP` first, which takes that kernel.
Main has since given dates a typed kernel too: about 240 ms by month and 170 by week, measured apart.

`auto` takes the GPU for all of them once the kernel is compiled.

**Checks.** On the laptop all GPU tests and clippy pass, and the corpus, with the GPU forced and off, fails in the files it failed in before,
and in files that read from the internet, which did not answer in time.
On the box clippy is clean and the GPU tests pass on all three devices; nothing was timed there.

**Left:** ~~`day`, `dayofyear`, `week` and `decade`~~ (done in §12.23), and conditions on parts that the optimizer does not turn into ranges.

### 12.17 With main's faster CPU code (2026-12-20)

Main at 7a7e465d is merged in: 13 changes, among them faster GROUP BY, open streams that others can write beside, and a faster `date_trunc` of dates.

**Snapshots.** Others can now change a table while a SELECT streams its result, and the query reads on from a copy of the catalog.
The GPU scan held the database's table. That gave wrong sums in one case: a correlated subquery that stays an expression plans and runs again
while rows are read, and added up rows changed since. The scan now has a `ScannedTable`, as the CPU's has.
`gpu_reads_what_its_query_does_beside_others` has 32 such subqueries run on the GPU, and fails without this.

Milliseconds with 8 threads, medians of 6 runs, `lineitem` at SF10 (60M rows) or a table of 30M timestamps (load 4 to 6). "CPU before" is from
the sections above, on other days. All results are the same in all modes; the sum of 2,000,000 averages differs in its last digits with the order
of adding, while a hash of the averages themselves is the same.

| Query | CPU before | CPU now | GPU | CPU now / GPU | `auto` |
|---|---|---|---|---|---|
| 2,526 dates, 1 sum | 16 | 15 | 44 | 0.3 | CPU, 17 |
| 2,526 dates, 4 sums and a count | 56 | 54 | 96 | 0.6 | CPU, 54 |
| date, flag and status, 4 sums and a count | 266 | 240 | 105 | 2.3 | GPU, 109 |
| date and line number, 1 sum | 164 | 148 | 42 | 3.5 | GPU, 44 |
| 100,000 suppliers, 1 sum | 35 | 31 | 46 | 0.7 | GPU, 52 |
| 100,000 suppliers, 4 sums and a count | 271 | 100 | 116 | 0.9 | GPU, 125 |
| 2,000,000 parts, 1 sum | 399 | 153 | 53 | 2.9 | GPU, 57 |
| 2,000,000 parts, 4 sums and a count | 850 | 373 | 131 | 2.8 | GPU, 134 |
| 2,000,000 parts, `avg`, `min` and `max` | 894 | 344 | 100 | 3.4 | GPU, 101 |
| 15,000,000 orders, 1 sum | 120 | 94 | 109 | 0.9 | CPU, 94 |
| part and supplier (8M), 1 sum | 880 | 427 | 218 | 2.0 | GPU, 218 |
| part and supplier, 4 sums and a count | 3,603 | 780 | 932 | 0.8 | GPU, 959 |
| part and supplier, of a year | 142 | 148 | 172 | 0.9 | GPU, 172 |
| Q1 |  | 105 | 24 | 4.4 | GPU, 25 |
| Q6 |  | 16 | 12 | 1.3 | GPU, 16 |
| revenue by month | 1,362 | 148 | 14 | 11.0 | GPU, 14 |
| by year | 130 | 60 | 12 | 5.0 | GPU, 12 |
| by week | 1,134 | 129 | 15 | 8.6 | GPU, 16 |
| by year, month and ship mode | 354 | 231 | 23 | 10.0 | GPU, 24 |
| 100,000 suppliers, 3 sums with `FILTER` |  | 104 | 70 | 1.5 | GPU, 75 |
| share of two ship modes (`CASE`) |  | 91 | 12 | 7.9 | GPU, 11 |
| timestamps by month | 310 | 134 | 9 | 14.9 | GPU, 10 |
| timestamps by hour |  | 71 | 22 | 3.2 | GPU, 24 |
| timestamps by minute (1M) |  | 136 | 27 | 5.0 | GPU, 30 |
| timestamps by hour of the day | 32 | 30 | 11 | 2.7 | GPU, 11 |
| timestamps by weekday and hour | 124 | 96 | 12 | 8.0 | GPU, 13 |

The GPU's times are what they were. The CPU's GROUP BY of many groups is 2 to 5 times as fast as before, and `date_trunc` of dates about 9 times,
so the GPU gains less there: 2 to 3.4 times for millions of groups, and nothing for part and supplier with 4 sums. Its best cases are now groups
by the calendar and few groups.

**`auto` took the slower one in four rows,** three of which §12.18 put right: 100,000 suppliers with 1 sum (52 ms for 31) and with 4 (125 for 100), part and supplier with
4 sums (959 for 780) and of a year (172 for 148). Its limits are from before the CPU's new GROUP BY. They stay for now, as main's next change to GROUP BY, which is not
in main yet, changes that code again: the rows with many groups are to be timed again after it, and the limits set by that.

**Checks.** On the laptop clippy and the Metal tests pass, and the corpus, with the GPU forced and off, has no file that fails and did not before this merge.
On the box clippy is clean and the Vulkan tests pass on all three devices, with a first form of the new test that did not reach the GPU late; its final form ran on the laptop only.

### 12.18 `auto` after main's faster GROUP BY (2026-12-20)

Main at 208698c9 is merged in too, with its faster GROUP BY. Milliseconds, CPU / GPU, with 8 threads, 30M rows with random integer keys and sums of
small decimals (medians of 6 runs, load 4 to 7):

| Groups | 1 sum | 2 sums | 4 sums |
|---|---|---|---|
| 65,536 | 17 / 25 | 24 / 36 | 42 / 60 |
| 131,072 | 19 / 25 | 32 / 36 | 64 / 61 |
| 262,144 | 32 / 25 | 62 / 37 | 116 / 62 |
| 524,288 | 60 / 26 | 100 / 38 | 163 / 63 |
| 1,048,576 | 95 / 28 | 148 / 42 | 264 / 68 |
| 4,194,304 | 176 / 38 | 193 / 60 | 274 / 110 |
| two columns, nearly a group a row | 266 / 548 | 317 / 824 | 472 / 1466 |

Groups by part and supplier of `lineitem` at SF10 go into a hash table, 8M groups of 60M rows:

| What | CPU | GPU |
|---|---|---|
| `count(*)` | 334 | 117 |
| 1 sum | 406 | 223 |
| `avg` and `min` | 568 | 364 |
| 2 sums | 502 | 450 |
| 3 sums | 661 | 734 |
| 4 sums and a count | 660 | 954 |
| 1 sum, of a year's rows | 149 | 186 |
| 1 sum, of three years' rows | 246 | 250 |

So `auto` now takes the GPU for groups of one column from 131,072 values on, where it was 65,536 (`AUTO_MIN_GROUPS`), and into a hash table with at
most two sums (`AUTO_MAX_HASHED_SUMS`). Computed keys, and several columns that need no hash table, are as before.

It is still wrong by a little for sums by part and supplier of one year (about 30 ms): it does not know how many rows a filter leaves. And 100,000
suppliers with three `FILTER`s, which the GPU does in 70 ms and the CPU in 104, now stay on the CPU.

**Checks.** On the box clippy is clean and the Vulkan tests pass on all three devices, with the snapshot test of §12.17 in its final form.
On the laptop clippy and the Metal tests pass, and the corpus with the GPU forced has no new failure (5,988 files pass). With the new limits `auto`
leaves both groupings by 100,000 suppliers, and part and supplier with 4 sums, to the CPU; its other choices in the table of §12.17 are the same.

### 12.19 `MIN` and `MAX` over more than 32 bits (2026-12-20)

The GPU kept 32 bits of a largest value (§12.10), so `min` and `max` of microsecond timestamps more than 71 minutes apart were the CPU's. Now
a largest value is `wide` where the column's range needs it, and has 64 bits. An M1 has atomic maxima of 32 bits only, so how depends on who
shares a value:

- **Few groups,** where each thread has its own: a 64-bit maximum. Between lanes, the largest high word, then the largest low word of the lanes
  that have it.
- **A table that threads share,** the threadgroup's or the one of all batches: the rows are read twice. The first time each group gets its largest
  high word, and its rows and sums. The second time, a row whose high word is its group's adds its low word.
- **Between batches:** one that raises a group's high word sets the low one, of a smaller value, to 0. So the second read of a batch may not meet
  the first of another: Metal runs the kernels that write one table one after another, and on Vulkan such a batch has a barrier before each kernel.
- Where no value is wide, the kernels are the same as before, and read the rows once.

**The limit is 2^62, not 2^63.** The distance from the column's smallest value is a subtraction modulo 2^64. A row that the statistics do not know of,
`-infinity`, less a timestamp after 1970 comes out just below 2^63 and would pass for a large value. Below 2^62 it cannot, for columns whose
bounds are within 2^62 of 0; others are the CPU's.

Milliseconds with 8 threads, 30M rows of random timestamps over three years (medians of 6 runs in two rounds, 2026-12-22, load 3 to 6):

| `min` and `max` | CPU | GPU | `auto` takes |
|---|---|---|---|
| no groups, a filter | 32 | 6 | GPU |
| 5 groups | 32 | 10 | GPU |
| 5 groups, rising timestamps | 30 | 8 | GPU |
| 1,000 groups | 25 | 42 | CPU |
| 1M groups | 130 | 60 | GPU |
| 1M groups, `max` and a sum | 121 | 53 | GPU |
| 1M groups, of dates (32 bits, for comparison) | 128 | 42 | GPU |
| 5M groups by two columns | 192 | 70 | GPU |

So the second read of the rows costs about 40% over a million groups, and the limits of `auto` stay as they are.

**Checks.** Clippy is clean on the laptop and the box. The Metal tests pass, and the Vulkan tests on all three devices of the box. 17 queries of the
SQL test of `min` and `max` must run on the GPU, and give the CPU's results. The kernel tests fail if a raised high word keeps the old low one, and
with a limit of 2^63. The corpus with the GPU forced has 297 files that fail and 1 error, as many as before. 31 of those pass with the GPU
off: in each one statement fails, which looks at the plan (30) or at the rows scanned (1), and no query's result differs.

### 12.20 Main at v0.1.4 (2026-12-22)

Main at 23297b9e is merged in. It has the fix for checkpoints beside writers, and the open streams that others can write beside are out of it again: a query's tables no longer
change while its result is streamed, so there are no snapshots to read by. The GPU scan holds the table itself, as before §12.17, and the test of a
stream beside a writer is gone with them. When they come back to main, `ScannedTable` and that test
(`gpu_reads_what_its_query_does_beside_others`, in d1821112) have to come back here too: without them the GPU would read rows changed since the query began.

**Checks.** Clippy is clean on the laptop (the workspace) and the box, the Metal and Vulkan tests pass, the latter on all three devices, and so do core's
and main's unit tests and the tests of checkpoints beside writers. The corpus with the GPU forced fails in the same files as before the merge, and the
timings of §12.19 are the same.

### 12.21 `auto` looks at filters and threads (2026-12-22)

`auto` knew the rows of the table, the groups and the sums, but neither how many rows a filter leaves nor how many threads the CPU has.

**What was measured.** Milliseconds, 30M rows with random integer keys (medians of 3 runs), the CPU with 1, 2 and 8 threads, the GPU with 8:

| Query | Rows left | CPU 1 | CPU 2 | CPU 8 | GPU |
|---|---|---|---|---|---|
| 1,000 groups, 1 sum | 20% | 52 | 26 | 9 | 7 |
| 1,000 groups, 1 sum | 50% | 77 | 38 | 13 | 13 |
| 1,000 groups, 1 sum | all | 67 | 31 | 11 | 23 |
| 100K groups, 4 sums | 20% | 169 | 55 | 32 | 19 |
| 100K groups, 4 sums | 70% | 429 | 115 | 53 | 44 |
| 100K groups, 4 sums | all | 473 | 94 | 49 | 62 |
| two keys, nearly a group a row, 1 sum | 15% | 332 | 217 | 84 | 82 |
| two keys, nearly a group a row, 1 sum | 40% | 800 | 266 | 111 | 268 |

**The sample.** `auto` read the packed columns of 8 row groups already, to tell whether the GPU can. It now also runs the query's filter, as the
kernel would, on 512 rows in the middle of each (`PackedColumn::values`, `Program::eval`). A share of one half is known to about 1.6% that way.
Where a column of the filter can't be read, all rows count as left.

**The rules** (constants `AUTO_…` in `gpu_scan.rs`):

- Few groups: the GPU from 4M rows on, as before; from 1M where the CPU has at most 2 threads.
- A table of all groups: from 1M rows on where the groups are at least 131,072, or with at most 2 threads. Below 131,072 groups of one column, also
  if the filter leaves at most 75% of the rows; at most 40% with 5 threads or more and under 32,768 groups, which the CPU's caches hold. With at
  most 2 threads, however many it leaves. The groups still have to be at most half the table's rows.
- A hash table: up to 2 sums as before; any number with at most 2 threads.
- Nearly a group a row is the CPU's where the filter leaves 5M rows or more. It is found while the query runs, or at its end, and remembered for the
  next query by those keys that leaves about as many rows.

**What it gives.** 24 queries, each with 3 runs after two that compile its kernel; sums of their medians in milliseconds:

| Threads | CPU only | GPU only | `auto` before | `auto` now |
|---|---|---|---|---|
| 8 | 2079 | 3247 | 1940 | 1657 |
| 2 | 4069 | 4528 | 3483 | 3115 |

The largest changes: 2M rows by 1M groups with 4 sums, 110 to 17 at 8 threads and 81 to 29 at 2; nearly a group a row with 40% left, 280 to 114 and
431 to 257; 100K groups with 4 sums and 20% left, 55 to 22 at 2 threads. The load was high as these ran (14 to 24, falling, after a build).

**Where it still chooses the slower one:** 1M rows of 1M groups (CPU 13, GPU 5 at 8 threads), as the groups are more than half the rows; four sums by
two keys at 2 threads with 5% of the rows left (CPU 105, GPU 127); and tables of 1M to 4M rows with few groups at 8 threads (5 against 3).

**Checks.** Clippy is clean on the laptop (the workspace) and the box; the unit tests of core and main, the Metal tests, and the Vulkan tests on all
three devices pass. `packed_values.rs` compares what the sample reads with a scan, for 10 kinds of column. The corpus with the GPU forced has no new
failure. Four files gave an error, where in §12.20 one of them had failed and three had passed: `human_eval` and `http_request_log_redaction` read
from a web server that did not answer, with the build of §12.20 neither; `read_json` passed when run again, and `parquet_long_string_stats` failed
as before.

### 12.22 Main after v0.1.4 (2026-12-22)

Main at 6429cad8 is merged in: v0.1.4 and ten changes after it. One brings back what §12.20 had to leave out: a query's tables can change while
its result is streamed, and it goes on reading the rows there were when it started. So the GPU scan holds a `ScannedTable` again, and
`gpu_reads_what_its_query_does_beside_others` is back, now also with rows inserted and a checkpoint beside the open result.

**The limits of `auto` stay.** The 24 queries of §12.21, before and after the merge: `auto` takes the same side in each, in 1711 and 1705 ms with 8
threads, 3367 and 3249 with 2 (load 11 to 33, so only large differences would count).

**Checks.** Clippy is clean on the laptop (the workspace) and the box; the unit tests of core and main, the Metal tests, the tests of checkpoints beside
writers, and the Vulkan tests on all three devices pass. The corpus with the GPU forced fails in the same files as in §12.20. Four more ran out of
time, as one of the four addresses of GitHub's file server did not answer from the laptop: through a proxy that skips it, three of them pass, and
`parquet_long_string_stats` fails as before, also with the GPU off.

### 12.23 Groups by day, week and decade (2026-12-23)

More parts of a `DATE` or `TIMESTAMP` column, as in §12.16: `day`, `dayofyear`, `week`, `yearweek`, `isoyear` and `decade`, also through
`extract` and `date_part`, and `date_trunc` to the decade.

**Two new ops,** `DayOfMonth` and `DayOfYear`, use the years that start in March which `Month` already computes. An ISO week needs none of its
own: it is the week of its Thursday, so it comes from that day's place in its year, and the ISO year is that day's year. A decade is 120 months.
`day`, `dayofyear` and `week` start over again, so they have 31, 366 and 53 groups whatever the column's range.

**The CPU keeps** what §12.16 says, and centuries and millennia.

Milliseconds on an M1 Pro with 8 threads, medians of 5 runs over a table of 30M rows, `sum` and `count` by the part (load 5 to 8, so
small differences do not count). The results are the same, and `auto` takes the GPU for all of them:

| Part | CPU, `DATE` | GPU | CPU / GPU | CPU, `TIMESTAMP` | GPU | CPU / GPU |
|---|---|---|---|---|---|---|
| `day` | 75 | 7 | 10.7 | 52 | 9 | 5.8 |
| `dayofyear` | 44 | 12 | 3.7 | 64 | 14 | 4.6 |
| `week` | 70 | 7 | 10.0 | 85 | 11 | 7.7 |
| `yearweek` | 68 | 16 | 4.2 | 81 | 19 | 4.3 |
| `isoyear` | 67 | 8 | 8.4 | | | |
| `decade` | 50 | 8 | 6.2 | | | |

**Checks.** A unit test compares the ops with the CPU's calendar for every day of the years 1 to 9999, and a kernel test runs them on the GPU.
`gpu_groups_by_the_calendar` has the new parts of columns with and without NULLs, before and after changes to the table. All GPU tests pass on
Metal and on Vulkan with the three devices of the box, clippy is clean on both machines, and main at f74256eb is merged in. The
corpus with the GPU forced has 297 files that fail and 1 error, as in §12.19, and no new ones.

### 12.24 DOUBLE in comparisons, MIN and MAX (2026-12-23)

`DOUBLE` columns in filters, `FILTER` and `CASE` conditions, and in `min` and `max`. `count` of such a column and `IS NULL` ran on the GPU
before, as they only read its validity. `sum` and `avg` stay on the CPU (§11), and so do groups by a `DOUBLE`, and `FLOAT` columns.

**Numbers as integers.** Metal has no `double`, so the kernel uses 64-bit integers throughout. A number becomes its *order key*
(`double_key`): its bits without the sign, negated if it had one. Keys order as the CPU orders numbers, with NaN the largest and all NaNs
equal, so comparisons, `min` and `max` are those of integers. The keys of `min` and `max` can take all 64 bits, for which the kernel reads
the rows twice: for the high halves, then for the low halves of the rows that have the best one.

**Decimals (ALP).** Storage keeps most `DOUBLE`s as an integer, times a power of ten, times a power of a tenth, rounded after each
multiplication. The kernel does the same rounding in integers and gets the same bits. The product with the power of ten mostly fits 64 bits
and is then rounded once. Values that are no such decimals are listed apart in storage; the kernel finds them by a bit for each row. Vectors
have 1024 rows, so each part of 2048 rows has two of them. The other formats read are constants, runs and plain values. The CPU decodes ALPRD
(for numbers that are no decimals), Chimp and Patas into shared memory.

**Minus zero** has the key of zero. That is right for comparisons, but `min` and `max` can give either. If a column they return may have
a -0.0, the CPU runs the query. There, which zero comes out depends on the threads.

Milliseconds on an M1 Pro with 8 threads, medians of 9 runs over a table of 30M rows (load about 5, so small differences do not count). All
results are the same:

| Query | CPU | GPU | CPU / GPU | `auto` takes |
|---|---|---|---|---|
| `count(*)`, half of the rows by `price` | 10 | 9 | 1.1 | GPU |
| `sum` of an integer, 1% of the rows by `price` | 8 | 7 | 1.1 | GPU |
| the same, by ranges of two columns | 17 | 16 | 1.1 | GPU |
| `count`, a column with NULLs in the filter | 33 | 9 | 3.7 | GPU |
| `count(*)` by 8 groups, half of the rows by `price` | 15 | 8 | 1.9 | GPU |
| `min` and `max`, 90% of the rows by an integer | 40 | 9 | 4.4 | GPU |
| `min` and `max` by 8 groups | 31 | 15 | 2.1 | GPU |
| `min` and `max` of two columns by 8 groups | 67 | 35 | 1.9 | GPU |
| `max` with a `FILTER` by 8 groups | 27 | 16 | 1.7 | GPU |
| `count(*)` by 100,000 groups, 30% of the rows | 15 | 11 | 1.4 | GPU |
| `min` and `max` by 100,000 groups | 42 | 53 | 0.8 | CPU |
| `sum` of an integer, filter on square roots (ALPRD) | 32 | 37 | 0.9 | CPU |

A filter alone gains nothing on 8 threads, as the CPU's own ALP decoder is fast. The CPU's scans take as long as before.

**Checks.** A kernel test has 60 turns of random numbers in every stored form, with NaN, infinities, both zeros, subnormals and exceptions,
and compares keys bit for bit. `gpu_compares_doubles_as_the_cpu` runs about 130 queries over ten columns, before and after changes to the
table, and compares them with the CPU's results. All tests pass on Metal, and the corpus with the GPU forced has 297 files that fail and
1 error, the same files as in §12.23 (baseline d4eea3f208d). Main at 4f48c8eb is merged in.

### 12.25 Long IN lists (2026-12-23)

An `IN` of five or more constants is looked up in a sorted list, by a binary search without branches. Shorter ones stay comparisons.

**Lists.** They are integers, decimals, dates, timestamps or `DOUBLE`s (as order keys), without NULLs or repeated values, together at most
16,384 of a query. They come to the kernel after its constants, as arguments, so the same query with lists of other lengths has the same
kernel. A NULL in the list makes no `IN` true, and no `NOT IN`. A list of up to 100 strings is tested on the CPU, once for each entry of a
dictionary; with longer ones the CPU runs the query.

**Where they come from.** The optimizer makes a MARK join of a long `IN` in a `WHERE`, a chain of `OR`s of one in a `FILTER` or a `CASE`, and
may nest conditions in each other. The engine turns the first back into the `IN`, flattens the others, and makes a list of the comparisons of
the same with constants. A join with the rows of a table stays on the CPU.

**Sums.** The optimizer does not prove that a `sum` above a MARK join, or of narrower integers than `INTEGER`, cannot overflow. The engine now
proves it from the columns' statistics, as it did for `avg`, so these run on the GPU too.

**Settled conditions.** Where statistics or a NULL settle a comparison, the optimizer leaves a constant or a `constant_or_null` in its place.
The engine takes these as well.

**Limits of a program.** Metal's compiler takes 256 brackets in each other; a list of 3,000 values in a `FILTER`, as `OR`s, had more, and the
query failed. The parts of a long `AND` or `OR` are now halved again and again, so they nest little, and a program of more than 64 ops in each
other or 1,024 ops in all is left to the CPU.

Milliseconds on an M1 Pro with 8 threads, medians of 5 runs over a table of 30M rows (load 6 to 7, so only large differences count).
All results are the same, and `auto` takes the GPU for each:

| Query | CPU | GPU | CPU / GPU |
|---|---|---|---|
| `sum`, `IN` of 5 of 1,000 values | 26 | 4 | 6.5 |
| `sum`, 6 values | 23 | 4 | 5.8 |
| `sum`, 100 values | 12 | 6 | 2.0 |
| `sum`, 1,000 of 100,000 values | 84 | 21 | 4.0 |
| the same by 8 groups, with `count(*)` | 88 | 19 | 4.6 |
| `sum`, 16,000 values | 157 | 150 | 1.0 |
| `sum`, `NOT IN` of 20 values | 265 | 8 | 33 |
| `count(*)` and `sum`, 1,000 values of a `DOUBLE` | 163 | 22 | 7.4 |
| `count(*)` by 100,000 groups, 100 values | 21 | 12 | 1.8 |

The CPU is this slow with `NOT IN` because it compares each row with each value. That is a matter of its own code, not of this design.

**Checks.** `gpu_looks_values_up_in_lists` runs 25 conditions, each in four queries, before and after changes to the table, and compares them
with the CPU's results. Kernel tests look values up in lists of 1 to 16,000 values and run the largest programs the limits allow. All tests
pass on Metal, and the corpus with the GPU forced has the same 297 files that fail and 1 error as in §12.24.

### 12.26 Off by default, and ready to publish (2026-12-23)

`gpu` is `'off'` unless someone sets it, for the first release that has it: the change is large, and CI has no Mac with a GPU to test it on.
`PINTAILDB_GPU` applies where `gpu` is not set. `pintaildb-core` depends on `pintaildb-gpu`, so that crate is now published with the others,
before it (§12.3 left that open). Its tests use `pintaildb-core` by its path only, as the two would otherwise wait for each other.

### 12.27 A wrong result from a shader compiler (2026-12-23)

On an NVIDIA RTX 5060 Ti (driver 595.112.07, Linux), the kernels of §12.24 gave wrong `DOUBLE`s for nearly every decimal; Metal, RADV and
lavapipe were right. A discrete GPU is never chosen (§10), so only a test that asks for it by `PINTAILDB_GPU_DEVICE` met this. The line that
doubles a product of 128 bits, in `times`, gave 0 for `high`:

```wgsl
// high = 0x4000000000000000, low = 0: high should become 0x8000000000000000
if ((high >> 63u) == 0lu) { high = (high << 1u) | (low >> 63u); low = low << 1u; }
```

Printing `high` right before the line gave the right value, right after it 0. That was seen in the whole kernel; the line has not been tried in a
shader of its own. The kernel now adds instead (`high + high + (low >> 63u)`, `low + low`), which this compiler gets right.
`each_decimal_is_the_cpus` gives each decimal a group of its own, so that such an error is told by its number.

**Before `auto` may use Vulkan:** a check when a device is opened, which runs values with known results through the kernel's `DOUBLE` and
64-bit code and leaves to the CPU what comes out wrong. No test here sees the compilers of other cards and drivers. Until then Vulkan runs
for `gpu = 'force'` only.

**Checks.** Clippy is clean on Linux, and the tests of the kernels and `gpu_aggregate.rs` pass on the NVIDIA card, RADV and lavapipe, with §12.24 to
§12.26 in them. The test of `auto` and of the default runs on macOS only; it passed after the merge of
§12.28.

### 12.28 Against DuckDB 2.0.1 (2026-12-23)

Main with the code of 0.2.0 merged in, 8 threads, Apple M1 Pro, official release of DuckDB 2.0.1. Tables of 30 million rows (one of 1 million) and
TPC-H at scale 10, all in files that DuckDB 2.0.1 wrote, read before the timed runs. Medians of 3 rounds (TPC-H: 5), each with a new shell per
engine in turn: the first run, then the median of 5 later ones. All results were the same.

| 30M rows, ms | DuckDB | CPU | `auto` | `auto` used | first run: DuckDB | CPU | `auto` |
|---|---:|---:|---:|---|---:|---:|---:|
| TPC-H Q1 SF10 | 158 | 104 | 25 | GPU | 179 | 133 | 140 |
| TPC-H Q6 SF10 | 41 | 17 | 13 | GPU | 67 | 51 | 58 |
| sum, all rows | 4 | 5 | 4 | GPU | 8 | 7 | 8 |
| sum by 8 groups | 22 | 20 | 10 | GPU | 30 | 29 | 32 |
| 4 sums by 1,000 groups | 52 | 37 | 38 | CPU | 65 | 50 | 52 |
| sum by 100,000 groups | 98 | 18 | 17 | CPU | 109 | 25 | 24 |
| sum by 5M groups | 199 | 149 | 41 | GPU | 235 | 168 | 172 |
| by text, 50 groups | 19 | 18 | 8 | GPU | 28 | 26 | 27 |
| avg, NULLs, 8 groups | 24 | 39 | 7 | GPU | 32 | 45 | 48 |
| min, max by 8 groups | 31 | 41 | 9 | GPU | 45 | 52 | 54 |
| min, max of DOUBLE | 36 | 36 | 15 | GPU | 49 | 43 | 45 |
| filter on DOUBLE | 24 | 14 | 9 | GPU | 35 | 22 | 24 |
| range of dates | 16 | 9 | 5 | GPU | 24 | 23 | 22 |
| by month | 98 | 82 | 6 | GPU | 105 | 81 | 94 |
| IN, 6 values | 21 | 22 | 7 | GPU | 30 | 25 | 25 |
| IN, 1,000 values | 31 | 85 | 21 | GPU | 40 | 95 | 91 |
| NOT IN, 20 values | 50 | 254 | 14 | GPU | 59 | 261 | 272 |
| 1M rows by 8 groups | 2 | 2 | 2 | CPU | 3 | 4 | 5 |
| sum of DOUBLE | 28 | 17 | 17 | CPU | 37 | 25 | 25 |
| join, then sum | 18 | 32 | 32 | CPU | 26 | 38 | 37 |

- **Repeated queries:** where `auto` takes the GPU, it is level with DuckDB for the plain sum and 1.5 to 16 times as fast for the others.
- **First runs** stay on the CPU while the kernel compiles, so they take what the CPU takes. Who runs each query once gains nothing.
- **Slower than DuckDB:** the join, which the GPU doesn't take, 32 against 18 ms. On the CPU alone also long `IN` and `NOT IN` lists, `avg` and `min`
  and `max` by 8 groups. Work on the CPU's long `NOT IN` lists is under way apart from this branch.

The laptop was in use, with a load of about 4 at the start and other programs at work, so differences of a few milliseconds mean little. The TPC-H file
of the older measurements, `pt_sf10.db`, turned out to be last written by PintailDB 0.1.3, not by the C++ baseline as §12.4 and §12.5 said; on
DuckDB's own file both queries take the same time.

**Checks.** On macOS after the merge: clippy, the Metal tests and the unit tests of core and main pass, and the corpus with the GPU forced fails in the
same files as in §12.25. The Vulkan tests ran before the merge.

### 12.29 With `gpu` off, against main (2026-12-23)

Main at 0.2.0 against this branch, Apple M1 Pro, the 22 TPC-H queries at scale 1 and 5 scans of columns by codec (ALP with and without exceptions,
NULLs in Roaring and uncompressed segments, uncompressed numbers), fastest of 3 runs, medians of 5 rounds. With 1 thread 877 and 880 ms in total,
where main against itself is 0.5 % apart; with 8 threads 236 and 237 ms; the first query of a new process, over 5 queries, 78 and 79 ms. The shell is
0.8 MB larger (93.6 MB).

One scan is slower beyond the noise: `sum` and `count` of a column with scattered NULLs, 1 thread, 84.4 against 82.1 ms (2.8 %, 12 rounds). A profile
has `scan_validity` level and the difference in `AggregateFunction::update_all`, whose code this branch doesn't change; probably the compiler
placed it otherwise.

### 12.30 What the GPU's memory counts as (2026-12-24)

- **Against `memory_limit`:** the storage blocks (in the buffer pool, as for the CPU), the table of the groups, and what the CPU decodes for a batch,
  on a GPU without the process's memory also the copies of blocks. If there is no room, a scan waits for its batches under way, then leaves the query
  to the CPU.
- **Not counted:** the buffers of tiles and constants, the partial sums, and up to 64 MB of free buffers that the scanner keeps between scans, for all
  queries together. Before, it kept every buffer until the process ended: with 3 batches of 32 row groups under way, about 100 MB for each column
  that the CPU decodes. Nor the batch that each thread gathers for an aggregate whose rows come from the CPU (`gpu = 'force'` only): 2 MiB for
  each input column, and as much again for its NULLs.
- **Wrapped blocks (Metal):** the scanner's buffers over blocks that are gone are let go when a scan ends, and during a scan each time the number of
  wrapped blocks has doubled. Such a buffer does not keep the memory of a block that is evicted after the last scan. Measured with `footprint` on an
  M1 Pro after three runs of TPC-H Q1 at scale 10, once `memory_limit` is lowered from 4 GB to 60 MB: 586 MB fall to 131 MB with the GPU and 567 to
  132 MB without.
- **What the 64 MB cost:** a repeated query whose decoded columns need more takes new buffers each time. Text and integer groups with sums of a column
  with NULLs, 30 million rows: 24 ms, 19 before the limit, 109 on the CPU. Six other queries were at most 1 ms slower.

### 12.31 The branch as it is to be merged (2026-12-24)

With main 3e4a061c merged in, on the machine and files of §12.28 and §12.29, while the laptop was in light use.

**With `gpu` off, against main 3e4a061c:**

| | main | branch | branch / main | main / main |
|---|---:|---:|---:|---:|
| 22 TPC-H queries (scale 1) and 5 column scans, 1 thread | 860 ms | 866 ms | 1.007 | 1.008 |
| the same, 8 threads | 235 ms | 245 ms | 1.043 | 1.013 |
| first query of a new process, 5 queries | 78 ms | 77 ms | 0.987 | 0.962 |
| shell's size | 94.3 MB | 95.2 MB | 1.009 | |
| Python library's size | 98.4 MB | 99.1 MB | 1.007 | |

The 4 % at 8 threads comes from times in whole milliseconds: 6 of the queries that stood out, and the scattered NULLs, again with 12 to 40 runs in
each of 12 alternating rounds give 0.96 to 1.03, main against itself 0.95 to 1.00. One scan stays slower: `sum` and `count` of a column with scattered
NULLs, 1 thread, 85.7 against 83.2 ms (3 %), with 8 threads 14.7 against 14.5 ms (2 %); see §12.29.

**Against DuckDB 2.0.1**, 8 threads, medians of 3 rounds; all results were the same. The filters are faster on the CPU than in §12.28, as main tests them
in place now, and five cases of `OR` and `AND` are new:

| 30M rows, ms | DuckDB | CPU | `auto` | `auto` used | first run: DuckDB | CPU | `auto` |
|---|---:|---:|---:|---|---:|---:|---:|
| TPC-H Q1 SF10 | 167 | 104 | 26 | GPU | 194 | 163 | 147 |
| TPC-H Q6 SF10 | 47 | 16 | 15 | GPU | 71 | 58 | 62 |
| sum, all rows | 4 | 5 | 4 | GPU | 10 | 8 | 9 |
| sum by 8 groups | 21 | 21 | 6 | GPU | 31 | 30 | 34 |
| 4 sums by 1,000 groups | 52 | 38 | 38 | CPU | 71 | 53 | 54 |
| sum by 100,000 groups | 119 | 18 | 19 | CPU | 130 | 30 | 27 |
| sum by 5M groups | 254 | 175 | 43 | GPU | 267 | 186 | 215 |
| by text, 50 groups | 22 | 21 | 6 | GPU | 30 | 27 | 26 |
| avg, NULLs, 8 groups | 25 | 45 | 6 | GPU | 38 | 51 | 55 |
| min, max by 8 groups | 35 | 44 | 8 | GPU | 46 | 57 | 59 |
| min, max of DOUBLE | 41 | 65 | 15 | GPU | 70 | 45 | 52 |
| filter on DOUBLE | 49 | 21 | 10 | GPU | 39 | 34 | 40 |
| range of dates | 15 | 7 | 7 | GPU | 25 | 19 | 20 |
| by month | 127 | 81 | 7 | GPU | 162 | 80 | 91 |
| IN, 6 values | 30 | 26 | 5 | GPU | 36 | 31 | 31 |
| IN, 1,000 values | 38 | 22 | 19 | GPU | 52 | 31 | 33 |
| NOT IN, 20 values | 62 | 13 | 10 | GPU | 73 | 22 | 25 |
| OR, two columns | 29 | 17 | 12 | GPU | 50 | 32 | 56 |
| OR of ranges | 38 | 13 | 9 | GPU | 63 | 26 | 29 |
| AND, 99% pass each | 11 | 9 | 6 | GPU | 23 | 21 | 21 |
| AND, sum of 2 columns | 16 | 17 | 7 | GPU | 25 | 25 | 29 |
| AND, half pass each | 19 | 11 | 6 | GPU | 30 | 27 | 30 |
| 1M rows by 8 groups | 1 | 1 | 1 | CPU | 4 | 3 | 3 |
| sum of DOUBLE | 36 | 25 | 28 | CPU | 48 | 39 | 35 |
| join, then sum | 20 | 39 | 37 | CPU | 34 | 44 | 47 |

### 12.32 `auto` is the default on Apple silicon (2026-12-28)

`gpu` is now `'auto'` on Macs with an Apple chip and stays `'off'` elsewhere; there, and on Intel Macs, `auto` never uses the GPU. A GPU
that Metal does not call an Apple one, such as a virtual machine's, counts as one that failed.

**What was measured.** Off against `auto` on an Apple M1 Pro, 8 threads: 70 queries on tables of 1, 2, 5 and 30 million rows, and TPC-H at
scale 10. Repeated runs took 0.64 of the time at 30M rows and 0.95 over TPC-H, where few queries have a scan for the GPU. Two kinds of
query lost, which three new rules put right:

- **Blocks that are not in memory:** `auto` read its sample and compiled a kernel all the same, so a process with one query paid for the
  next one: Q6 6 ms, a sum by 5M groups 12. It now does neither before the sampled blocks are in memory. Twelve such processes then
  took the same time with `auto` as without, within the noise.
- **Cheap queries of few rows:** a run on the GPU costs 2 to 3 ms before it saves anything. With 5 threads or more, sums without
  groups, and a shared table of fewer than 131,072 groups whose keys need no computing, are the GPU's from 20M rows on only. At 5M to
  18M they lost 1 to 5 ms. A few gained (a `LIKE` 1.5, sums of `CASE` 2 to 5), which the rule gives up.
- **Many groups, few rows:** with 3 threads or more and at least 131,072 groups, a filter has to leave 150,000 rows. With fewer the
  GPU lost 2 ms; with 200,000 it takes 5 to 7 ms against 24 to 31.

Two keys with fewer than 32,768 groups no longer count as slow for a CPU of 5 threads or more: 12,000 groups took 44 ms against 35.

**With the new rules** (ms, repeated runs):

| Query | Off | `auto` |
|---|---:|---:|
| 30M rows, by month | 61 | 8 |
| 30M rows, sum by 5M groups | 148 | 39 |
| 30M rows, 4 sums by 8 groups | 46 | 12 |
| TPC-H Q1, scale 10 | 103 | 26 |
| TPC-H Q6, scale 10 | 17 | 12 |
| by month, four processes of 22 runs at once | 5518 | 838 |
| sum by 8 groups, four processes of 22 runs at once | 1192 | 326 |

**With fewer threads** the GPU saves more (ms, repeated runs):

| Query | 4 threads: off | `auto` | 2 threads: off | `auto` |
|---|---:|---:|---:|---:|
| 30M rows, by month | 96 | 7 | 189 | 7 |
| 30M rows, 4 sums | 25 | 9 | 47 | 9 |
| 30M rows, 12,000 groups of two keys, 2 sums | 58 | 45 | 108 | 45 |
| TPC-H Q1, scale 10 | 169 | 25 | 328 | 25 |
| TPC-H Q6, scale 10 | 25 | 12 | 44 | 13 |

**What still gets slower:**

- A query's second run in a process, as its kernel is compiled meanwhile: 5% over 16 queries (958 against 1001 ms), at most 22 ms, for a
  sum by 5M groups. The first run in a fresh shell takes the same time (1147 against 1159 ms), as do processes with one query.
- Two keys with nearly a group a row, 30M rows: 4 to 9% at 8 threads (262 against 286 ms, or 248 against 258); with fewer it gains.
  §12.33 leaves these to the CPU.
- Queries of 1M to 5M rows by up to 0.5 ms; a sum by 5M groups of 2% of 1M rows with 2 threads by 2.6 ms.

### 12.33 `auto` goes by the groups to expect (2026-12-30)

Once the CPU grouped wide ranges of keys faster, `auto` was wrong in both directions: by two columns, 20M rows took up to 1.5 times as
long as on the CPU alone, and with a filter 2 times, while 20M rows by 16M keys stayed on the CPU though the GPU takes half the time.
It counted the places the keys could have, or learned from the query's last run in the process. It now works out before
the query how many groups there will be:

- **Groups:** the table's stored statistics say about how many values each key has. Their product (for a single key, the number itself)
  is what the rows that the filter leaves are drawn from. Keys count as independent, so two that belong together, such as a city and its
  country, look like more groups than there are, and such a query may stay on the CPU. Without statistics the key's range counts.
- **A place for each possible key:** at most 2.5 places for each row that the filter leaves, and 10 with one thread. More than half as
  many groups as rows is no obstacle any more, unless a key is stored in order, such as an ID: the CPU is quick there.
- **Hash table:** with one thread from 2M rows, of which 800,000 are left. With two, 3 rows a group and 4M rows left; with more, 3 rows
  a group (4.5 from 2.5M groups on) and 5.5M rows left. Few groups (350,000 with two threads, 150,000 with more) need no such number of
  rows. As before, at most two sums with three threads or more.

**Measured** on an Apple M1 Pro only, `gpu` off against `auto`, repeated runs, 1 to 20 million rows, 100,000 to 20 million groups,
filters that leave 5, 30 and 100%, one and five aggregates. Over about 100 cases for each number of threads, `auto` is never
slower by more than about 1 ms, and TPC-H at scale 1 takes the same time or less. In ms:

| 20M rows, one sum | 8 threads: off | `auto` | 4: off | `auto` | 1: off | `auto` |
|---|---:|---:|---:|---:|---:|---:|
| by 16M possible keys | 123 | 67 | 154 | 88 | 966 | 243 |
| by 1M keys spread widely | 69 | 43 | 99 | 45 | 431 | 74 |
| by 2M keys spread widely | 82 | 49 | 114 | 52 | 554 | 99 |

The limits were found before the CPU's last change to many groups (#281), and the last one, from 2.5M groups on, after the rest.
Repeated on top of that change, 51 cases for each number of threads, `auto` is level with the CPU or faster, except for a
sum by 300,000 groups of 30% of 5M rows with two threads, which takes about 1 ms longer (22 to 23 ms).

These are repeated runs. The first two of a query in a process take as long as on the CPU (it reads the blocks, then the kernel is
compiled); the GPU helps from about the third on.

**What it costs:** a table with a place for each possible key is kept until all groups are read. Where such a query is new to the GPU,
peak memory at 8 threads went from about 360 to 420 MB (5M rows by 8M keys) and from about 1,030 to 1,130 MB (20M rows by 16M keys).

**Left to the CPU though the GPU may be faster:** integer columns that are stored uncompressed, as values of about 31 bits are; and
some queries of a few million rows that would save 3 to 10 ms, as others like them would lose that.

### 12.34 First runs on the GPU (2026-12-30)

So far a query whose blocks were on disk was the CPU's, and so was the next one, while the kernel compiled. A program that runs a large
query once never had the GPU. `auto` now takes such a query too, where the CPU is expected to take clearly longer:

1. A thread opens the GPU. That takes 55 ms on an idle machine and about 70 beside eight busy threads, nearly all of it waiting for the system.
2. Meanwhile the sample of §12.6 is read, on all threads, by which the same thread then compiles the kernel. The system keeps kernels it has
   compiled, also for other processes, so mostly this takes about 1 ms.
3. The query's threads read the blocks it needs into memory until the GPU is ready, and then its batches run as always.
4. If all is read and the GPU is still not ready, the query waits half as long as the CPU would take for it. After that the CPU
   runs it, with the blocks in memory. A kernel that is new to the system can take longer than that.

**The rule** (`Scan::first_run_is_faster`) estimates both sides, as there is much to lose here: a sum over 60M rows takes eight threads
14 ms. The CPU's time follows from the columns, the sums, how a group is found and the rows the filter leaves; the GPU's is 62 ms to
start (25 where it is open) and a part per row and column. The CPU has to take 1.15 times as long. The rules of §12.6, §12.21 and
§12.33 hold as well. Blocks on a network stay the CPU's.

**Memory.** The batches under way keep their blocks in memory, about 250 MB for Q1. With a `memory_limit` of 150 MB that failed the
query, so first runs need a limit of 1 GB, and a query whose blocks do not fit runs on the CPU, also with `force`. Peak memory
of a process that runs Q1 once is as before (656 MB).

**Measured** on an M1 Pro with TPC-H at scale 10, first run in a fresh process, blocks in the system's file cache; ms, before and now:

| Query over `lineitem` | 1 thread | 2 | 4 | 8 |
|---|---:|---:|---:|---:|
| Q1 | 759 / 168 | 384 / 118 | 203 / 103 | 147 / 110 |
| 2 sums by the groups of Q1 | 378 / 100 | 130 / 81 | CPU | CPU |
| 5 sums, no groups | 450 / 132 | 170 / 95 | 90 / 89 | CPU |
| Q6 | 216 / 171 | CPU | CPU | CPU |
| sum by 2M parts | 1916 / 176 | 306 / 146 | 211 / 134 | 219 / 135 |
| sum by 100,000 suppliers | 694 / 114 | 114 / 114 | CPU | CPU |
| sum by month | 1120 / 128 | 518 / 94 | 267 / 88 | 181 / 94 |

"CPU" is where the rule leaves it, at the same time as before. Q1's second run no longer waits for a kernel: 28 ms instead of 127 with 8 threads.

**What it costs where the GPU is not taken.** Whether a filter leaves enough rows shows only in the sample, when the GPU is already being opened. A
query for one day of `lineitem` takes 52 ms instead of 51 with 4 threads and 86 instead of 83 with 2. One thread reading the sample
made that 64 instead of 56, so all of them do. A plain `EXPLAIN` of a large aggregate on cold data opens the GPU and reads the sample
from disk as well, as the plan depends on them. With a file that is not in the system's cache Q1 takes 255 ms either way,
and three processes at once take 370 ms instead of 412 (the slowest of 9: 457 instead of 425).

Opening the GPU with the database file instead would save the 70 ms where a query follows later. The library does not do it: a process that forks
right after it connected could then crash, as Apple's libraries do not allow a fork while they start. The shell does, at its
prompt only (§12.35).

### 12.35 The shell opens the GPU ahead (2026-12-31)

At the prompt, the shell has a thread open the GPU (`gpu_scan::open_ahead`) once a database file of 256 MiB or more is open and `gpu` is
`auto`; `.open` does the same later. A query that comes sooner waits for the rest of the same opening. Input from a pipe, `-c` and `-f` do not
do it, nor does the library. At a terminal, with SF10 and 8 threads, Q1 typed a second after the
prompt takes 75 ms instead of 117, and 105 instead of 107 typed at once. The prompt comes as soon as before, leaving at once takes 2 ms,
and the shell holds about 6 MB more. The shell starts other programs with `posix_spawn`, which needs no fork.
