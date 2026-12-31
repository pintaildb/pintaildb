# pintaildb-tpcds: design

For people working on the crate. To use it, see [`README.md`](README.md).

**THE TPC SOFTWARE IS AVAILABLE WITHOUT CHARGE FROM TPC.**

The TPC-DS benchmark for PintailDB: dsdgen, the TPC-DS data generator, in Rust, with the schema of its 24 tables,
the 99 queries and their expected answers at scale factors 0.01 and 1. The crate has no SQL side of its own and
depends only on `pintaildb-common`: it gives the schema as data (`tpcds_schema`) and the rows as `DataChunk`s
(`dsdgen`). `pintaildb-database` uses it for `CALL dsdgen(sf = ...)` and `PRAGMA tpcds(n)`, and `pintaildb-core` for
`SELECT * FROM dsdgen(...)`, `tpcds_queries()` and `tpcds_answers()`. The generated tables match the output of the
reference dsdgen byte for byte at SF 0.01.

## How rows are generated

```
dsdgen(sf)
  │  Ctx: parameters, table definitions, one random stream per column, distributions (data/tpcds.idx)
  ▼
for each table in table-number order (Table::ALL), skipping returns tables
  for row in 1..=get_rowcount(table)
    │  the table's builder (w_<table>.rs) draws values and appends them to AppendInfo;
    │  a sales builder also appends the returns rows of that sale
    │  row_stop: advance every stream of the table to its fixed per-row usage
    ▼
  AppendInfo: typed column buffers ──► chunks of at most 2048 rows, tagged with their table
                                     ──► DsdGen (an Iterator of (Table, DataChunk))
```

The caller pulls chunks; the generator makes one row at a time until a chunk is ready, so memory stays bounded at
any scale factor. Creating the tables and appending the chunks is the caller's job.

## Design

**All state lives in one `Ctx`.** The parameters, table definitions, random streams, distributions and each
builder's per-table `State` are fields of `dsdgen_c::Ctx`, which every function takes. There are no globals, so two
generators are independent and either can run on any thread. A builder takes its `State` out of the context while it
runs, so it can call the support functions on the context at the same time.

**Generation is deterministic.** Each column has its own Lehmer random stream (`genrand.rs`) with a fixed starting
seed (`streams.rs`). After every row, `row_stop` draws from each of the table's streams until it has used its fixed
number of values for the row, so row `n` always sees the same random numbers whatever the rows before it drew. This
is what makes every table match the reference dsdgen byte for byte.

**Sales and returns are generated together.** A returns row only exists for some sale lines, so the sales builder
(`w_store_sales.rs`, `w_catalog_sales.rs`, `w_web_sales.rs`) appends it while making the sale. Returns tables have
no row count of their own, and their chunks come out between those of their sales table.

**Rows go straight into typed buffers.** `append_info.rs` keeps one buffer per column (`i16`, `i32` or `i64` for
integers and decimals by their width, `Date`, or string bytes with end offsets) plus its validity, and turns them
into flat vectors when 2048 rows are in. No `Value` is made per row. Fixed-point
decimals are computed with the generator's own `Decimal` (`decimal.rs`).

**The TPC material is licensed separately.** The generator, the distributions, the queries and the answers are
covered by the TPC legal notice in `LICENSE-TPC`, and `Cargo.toml` packages that file with them.

## Where to add things

| To add | Start in |
|---|---|
| a change to a table's columns | the table's builder `src/dsdgen_c/w_<table>.rs` and its entry in `src/dsdgen_schema.rs` (generated) |
| answers for another scale factor | `data/answers/sf*/`, included in `src/queries.rs`, listed in `TPCDS_ANSWERS_SCALE_FACTORS` |
| a check of generated data | `tests/generate.rs` |

## Files

Every file of the crate, with what it holds.

| File | What it does |
|---|---|
| `src/lib.rs` | `Table` (the 24 tables: `ALL`, `info`, `name`, `types`, `child`), `ColumnType`, `TableInfo`, `TableDefinition`, `tpcds_schema(suffix, keys)` and the re-exports |
| `src/dsdgen_schema.rs` | generated, do not edit: `TABLES`, the columns, types and primary keys of the 24 tables |
| `src/dsdgen.rs` | `dsdgen(sf)` and `DsdGen`, an iterator of `(Table, DataChunk)` over every table in order |
| `src/append_info.rs` | `AppendInfo`: collects the values the table builders append, column by column, into chunks of at most 2048 rows |
| `src/queries.rs` | `QUERIES_COUNT`, `query`, `query_for_scale` (scales query 9's thresholds), `answer`, `TPCDS_ANSWERS_SCALE_FACTORS` |
| `src/dsdgen_c/mod.rs` | `Ctx`: all of the generator's state (parameters, table definitions, random streams, distributions, per-table `State`) |
| `src/dsdgen_c/w_*.rs` | the 24 table builders, one per table (`w_store_sales.rs`, `w_item.rs`, ...); each sales builder also makes its returns rows |
| `src/dsdgen_c/address.rs` | `DsAddr`, `city_hash`: street addresses |
| `src/dsdgen_c/build_support.rs` | `HierarchyState`, `mk_bkey`: item hierarchies, syllable words and business keys shared by the builders |
| `src/dsdgen_c/columns.rs` | the column and random stream numbers of every table |
| `src/dsdgen_c/constants.rs` | the generator's constants |
| `src/dsdgen_c/date.rs` | `DateT`, `jtodt`, `dttoj`: calendar dates and Julian day numbers |
| `src/dsdgen_c/decimal.rs` | `Decimal`, `itodec`, `strtodec`, `decimal_t_op`: fixed-point decimals |
| `src/dsdgen_c/dist.rs` | `Dist`, `find_dist`: the distributions of `tpcds.idx` (embedded) and weighted picks from them |
| `src/dsdgen_c/genrand.rs` | `Rng`, `initial_streams`: a Lehmer random stream per column, which can be skipped ahead |
| `src/dsdgen_c/init.rs` | the "already initialized" flags of the generator's functions, cleared in a fresh `Ctx` |
| `src/dsdgen_c/join.rs` | `mk_join`: picks the row of another table a foreign key refers to |
| `src/dsdgen_c/nulls.rs` | `null_set`: decides which columns of a row are NULL |
| `src/dsdgen_c/parallel.rs` | `row_stop`, `split_work`: keeps the random streams in step from row to row and splits a table into parts |
| `src/dsdgen_c/permute.rs` | `get_permutation_entry`: random permutations |
| `src/dsdgen_c/pricing.rs` | `Pricing`, `set_pricing`: prices, discounts, taxes and refunds of a sale or return line |
| `src/dsdgen_c/r_params.rs` | `Params`: the generator's parameters as typed fields with their defaults |
| `src/dsdgen_c/scaling.rs` | `get_rowcount`, `get_id_count`, `date_scaling`: row counts by scale factor and sales per day |
| `src/dsdgen_c/scd.rs` | `change_scd`: slowly changing dimensions, up to three revisions of each business key |
| `src/dsdgen_c/skip_days.rs` | `skip_days`: the sale date of a fact table's first row |
| `src/dsdgen_c/streams.rs` | `STREAMS`: the initial random stream of each column |
| `src/dsdgen_c/tables.rs` | table numbers: the 24 warehouse tables, source tables and pseudo tables |
| `src/dsdgen_c/tdef_data.rs` | `W_TDEFS`, `S_TDEFS`: the definitions of the warehouse and source tables |
| `src/dsdgen_c/tdef_functions.rs` | `builder`: the builder function of each warehouse table |
| `src/dsdgen_c/tdefs.rs` | `Tdef`, `initial_w_tdefs`, `column_tables`: table definitions, flags and lookups |
| `src/dsdgen_c/text.rs` | `gen_text`: random English-like text from the grammar distributions |
| `data/tpcds.idx` | the binary distributions file the generator embeds |
| `data/queries/*.sql` | the 99 queries (`01.sql` ... `99.sql`) with the substitution parameters of SF 1 |
| `data/answers/sf*/*.csv` | the expected results of the 99 queries at SF 0.01 and 1, pipe-separated with a header line |
| `tests/common/mod.rs` | `render_chunk`, `render_all`: render generated chunks as pipe-separated text |
| `tests/generate.rs` | row counts and known rows at SF 0.01, SF 0 and invalid scale factors, chunk shapes and table order, the schema with and without keys |
| `LICENSE-TPC` | the TPC legal notice and disclaimer that cover the TPC-DS generator, distributions, queries and answers in this crate |
