# pintaildb-tpch: design

For people working on the crate. To use it, see [`README.md`](README.md).

**THE TPC SOFTWARE IS AVAILABLE WITHOUT CHARGE FROM TPC.**

The TPC-H benchmark for PintailDB: dbgen, the TPC-H data generator, in Rust, with the 22 queries and their expected
answers at scale factors 0.01, 0.1 and 1. The crate has no SQL side of its own and depends only on
`pintaildb-common`: it describes the 8 tables (`TpchTable`, `tpch_schema`) and yields their rows as `DataChunk`s
(`DBGenGenerator`). `pintaildb-database` uses it for `CALL dbgen(sf = ...)` and `PRAGMA tpch(n)`, and `pintaildb-core` for
`SELECT * FROM dbgen(...)`, `tpch_queries()` and `tpch_answers()`. The generated tables match the output of the
reference dbgen byte for byte at SF 0.01 and 0.1.

## How rows are generated

```
DBGenGenerator::new(sf, children, step)
  │  load the distributions (data/dists.dss), build the 300 MiB text pool on all cores
  ▼
for each step (one, a given one, or 20 per SF from SF 1 up)
  for each generation unit: supplier, customer, orders+lineitem, part+partsupp, nation, region
    │  skip the unit's random streams ahead to the step's first row (speed_seed)
    │  generate rows straight into typed column buffers
    ▼
  chunks of at most 2048 rows, tagged with their table ──► next_chunk() / Iterator
```

The caller pulls chunks; the generator makes 64 rows at a time until a chunk is ready, so memory stays bounded at
any scale factor. Creating the tables and appending the chunks is the caller's job.

## Design

**Generation is deterministic.** Each column, or small group of columns, draws from its own seeded random stream
(the seed numbers in `dss.rs`, the streams in `rnd.rs` and `rng64.rs`), so a scale factor always gives the same
rows. That is what lets every table be compared with the reference dbgen's `.tbl` files byte for byte, and
`tests/generator.rs` check known rows at SF 0.01.

**Steps can start anywhere.** `speed_seed.rs` advances each stream by the number of draws the rows before a step
would have made, without making them. So `CALL dbgen(sf = ..., children = n, step = k)` produces just part `k` of
`n` of every table, and the parts together are the whole. Without `children`, a generator from SF 1 up splits the
work into 20 steps per scale factor (at most 1000) and runs them in order.

**Comments are cut from a shared text pool.** Comment columns are random slices of a 300 MiB pool of pseudo-text
(`text.rs`). The pool is split into 1200 chunks, and `text_pool_checkpoints.rs` holds the sentence offset and random
state each chunk starts from, so the chunks are independent and built in parallel on all cores. Each chunk also
holds the bytes just past its end, so any slice is contiguous in one chunk. Generators alive at the same time share
one pool.

**Rows go straight into typed buffers.** Each table being generated has one buffer per column (`i32`, `i64` for
BIGINT and the unscaled DECIMAL(15,2), `Date`, or string bytes with end offsets), which become flat vectors when 2048
rows are in. No `Value` is made per row.

**The TPC material is licensed separately.** The generator code, distributions, queries and answers fall under the
TPC end user license agreement in `LICENSE`, which is why the crate's `Cargo.toml` names `license-file` instead of the
workspace licence.

## Where to add things

| To add | Start in |
|---|---|
| a change to a table's columns | `TpchTable` and its column kinds in `src/dbgen.rs`, and the row generator that fills them |
| answers for another scale factor | `data/answers/sf*/`, included in `src/constants.rs`, listed in `TPCH_ANSWER_SCALE_FACTORS` |
| a check of generated data | `tests/generator.rs` |

## Files

Every file of the crate, with what it holds.

| File | What it does |
|---|---|
| `src/lib.rs` | the public API: re-exports `DBGenGenerator`, `TpchTable`, `tpch_schema`, `get_query`, `get_answer` and the constants |
| `src/dbgen.rs` | `TpchTable`, `tpch_schema`, `validate_tpch_table_schema`, `DBGenGenerator` (`next_chunk`, `progress`, `is_finished`) and the row generators; `get_query`, `get_query_for_sf`, `get_answer` |
| `src/constants.rs` | `TPCH_QUERIES_COUNT`, `TPCH_QUERIES` and the `TPCH_ANSWERS_*` arrays, included from `data/` |
| `src/dss.rs` | `DBGenContext`, `DssHuge`, `Seed` and the generator's table and seed constants |
| `src/bm_utils.rs` | `Distribution`, `pick_distribution`, `read_dist`, `unjulian`: distributions and dates; embeds `data/dists.dss` (`DISTS_DSS`) |
| `src/dbgen_gunk.rs` | `Dists`, `load_dists`: loads the distributions once and shares them |
| `src/text.rs` | `TextPool`: the pool of pseudo-text that comments are cut from, built in parallel from checkpoints |
| `src/text_pool_checkpoints.rs` | generated, do not edit: `TEXT_POOL_CHECKPOINTS`, the sentence offset and random state each pool chunk starts from |
| `src/rnd.rs` | `dss_random`, `unif_int`, `next_rand`, `row_start`, `row_stop_h`: the 32-bit random number streams |
| `src/rng64.rs` | `dss_random64`, `next_rand64`: the 64-bit random number streams |
| `src/speed_seed.rs` | `nth_element` and the `sd_*` functions: skip each table's seeds ahead so a step starts where the rows before it left off |
| `src/build.rs` | `mk_sparse`: sparse order keys |
| `src/permute.rs` | `permute`, `permute_dist`: random permutations of a distribution |
| `data/dists.dss` | the distributions dbgen draws values from, as text |
| `data/queries/*.sql` | the 22 queries (`q01.sql` ... `q22.sql`) with the substitution parameters of SF 1 |
| `data/answers/sf*/*.csv` | the expected results of the 22 queries at SF 0.01, 0.1 and 1, pipe-separated with a header line |
| `examples/dbgen_tbl.rs` | writes the tables of a scale factor as `.tbl` files and prints the time spent |
| `tests/common/mod.rs` | helpers shared by the integration tests |
| `tests/common/tbl.rs` | `write_chunk`: renders chunks as pipe-delimited `.tbl` text |
| `tests/generator.rs` | row counts and known rows at SF 0.01, chunk shapes, progress, steps, argument errors, schema validation, queries and answers |
| `LICENSE` | the TPC end user license agreement (version 2.2) that covers the TPC-H generator code, queries and answers in this crate |
