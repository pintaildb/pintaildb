# Plan: user documentation for PintailDB

Status: phases 1–3 done on 2026-12-09: the skeleton and Pages workflow, getting started (install, quick start, tutorial), and the interface pages (shell, notebook, Python, Rust, C API, server). `docs/PYTHON.md` and `docs/NOTEBOOK.md` now point into the manual. Phase 4, `tools/doccheck.py` in CI, and phase 5, the function reference generated from `pintaildb_functions()` (412 of 569 functions described), done the same day. Phase 6: every function in the reference described (554, with new JSON and PostgreSQL compatibility pages), 2026-12-09. Phase 7: the SQL reference, 17 pages (the dialect, data types, expressions, queries, joins, window functions, PIVOT, DML, DDL, databases and transactions, other statements), every example tested, 2026-12-09. Phase 8: data import and export (CSV, JSON, Parquet, Excel and Avro, remote files and secrets, COPY), configuration (a generated settings page, PRAGMA, resources) and storage (the file, compression, performance), 2026-12-09. Phase 9: built-in extensions (with full-text search, INET and text encodings), writing an extension with the SDK, and benchmarks (TPC-H and TPC-DS, timing queries), 2026-12-09; every entry of the manual is now written. Function and setting descriptions and the function examples rewritten in PintailDB's own words (they had been imported from DuckDB), 2026-12-09. Phase 452: the site rebuilt with SvelteKit (`docs/site`): a home page, a three-column layout with an outline of the page, light and dark themes, copy buttons, Pagefind search, and redirects from the mdBook addresses, 2026-12-09.

## Goal

A user manual that tells someone who has never seen PintailDB what it is, how to install it, how to use
each interface, every SQL statement and every function, with examples that are known to work. It is
published on GitHub Pages first (`https://pintaildb.github.io/pintaildb/`) and later on its own domain
(for example `docs.pintaildb.org`) without rewriting it.

## What exists today, and what it's for

| Where | Audience | Keep as |
|---|---|---|
| `README.md` | first visit on GitHub | the front door; links to the site |
| `docs/ARCHITECTURE.md`, `QUERY_OPTIMIZER.md`, `PORTING_GUIDE.md`, `*_DESIGN.md`, `REMAINING_WORK.md`, `STATUS*.md`, `UPSTREAM_SYNC.md`, `CPP_COMPARISON.md` | contributors | developer docs; linked from an "Internals" section, not rewritten |
| `docs/PYTHON.md`, `docs/NOTEBOOK.md` | users | moved into the manual (the old paths become one-line pointers) |
| `crates/*/README.md` | who uses a crate, on GitHub | what the crate is and how to use it, with examples |
| `crates/*/CRATES.md` | who uses a crate, on crates.io | the same, for the crate's page there |
| `crates/*/DESIGN.md` | contributors | how the crate works inside, where to add things, a table of its files |
| `CHANGELOG.md` | users | included in the manual as the release notes page |

There is no SQL reference and no function reference. `pintaildb_functions()` has `description`,
`examples` and `categories` columns, but they are empty.

## Decisions

1. **Tool: SvelteKit** (since phase 452; mdBook before). `docs/site` renders the Markdown pages of
   `docs/manual/src` into a static site with its own home page, layout and Pagefind search. The pages stayed
   plain Markdown, so the move needed no change to them, and `doccheck` reads them as before.
2. **Location: `docs/manual/`** in the main repository (`src/SUMMARY.md`, `src/**.md`); the site in `docs/site/`.
   Docs change in the same PR as the feature they describe.
3. **Generated reference, written guides.** The function and settings reference are generated from the
   engine itself, so they cannot drift. Guides and the SQL statement pages are written by hand.
4. **Every example is tested.** A checker runs every ```` ```sql ```` block in the manual through
   `pintaildb` and compares the result with the output block below it. CI fails on a broken example.
5. **Naming.** Since 2027-01-01 DuckDB is called by its name, in the manual as in the code and the other docs; PintailDB's own
   functions, files and crates keep their `pintaildb` names. The lineage and licence note
   stays in the top `README.md`; the manual's "About" page links to it. Text taken from DuckDB's
   `functions.json` is checked for those names when imported.
6. **Separate website later = the same build on a custom domain.** GitHub Pages takes a `CNAME` file;
   moving to `docs.pintaildb.org` needs no content change. A marketing home page (`pintaildb.org`) can
   be a separate small site that links to the manual.

## Structure of the manual

```
Introduction
  What is PintailDB          — in-process analytical SQL, columnar, vectorized, spills to disk
  Features at a glance
  Status and compatibility   — test-suite pass rate, what is not supported yet
Getting started
  Install                    — release binaries, cargo build, pip install pintaildb, C library
  Quick start                — five minutes: create, load a CSV, query, export Parquet
  Tutorial: analyse a dataset
Interfaces
  The pintaildb shell          — options, dot-commands, output modes, completion, shortcuts
  Notebook                   — from docs/NOTEBOOK.md
  Python                     — from docs/PYTHON.md (DB API, Arrow/pandas/Polars, querying dataframes)
  Rust                       — the pintaildb crate API
  C API                      — libpintaildb_capi, header, linking, example program
  Server                     — Postgres wire protocol, Arrow Flight SQL, TLS, auth (OIDC), Docker
Data import and export
  CSV, JSON, Parquet, Excel, Avro, Iceberg
  Remote files               — HTTP(S), S3 (incl. SSE-C), GCS, Azure; secrets
  COPY, EXPORT/IMPORT DATABASE
SQL reference
  Introduction, data types (one page per type family), expressions, NULL semantics
  Statements                 — SELECT (each clause), INSERT/UPDATE/DELETE/MERGE, CREATE/ALTER/DROP,
                               ATTACH, transactions, PIVOT/UNPIVOT, PRAGMA, SET, EXPLAIN, ...
  Query features             — joins, window functions, CTEs, subqueries, QUALIFY, lambdas, macros
Function reference (generated)
  One page per category: numeric, text, regex, date/time, timestamp tz, list, struct, map, union,
  JSON, blob, bit, geometry, aggregate, window, table functions, utility
  Each function: signature(s), return type, description, example with its result, aliases
Configuration
  Settings (generated from pintaildb_settings()), PRAGMAs, memory and threads, temp directory
Storage and performance
  File format, WAL and checkpoints, compression, indexes, spilling, performance tips
Extensions
  Built-in extensions (httpfs, aws, azure, excel, avro, iceberg, inet, encodings, fts, tpch, tpcds)
  Writing an extension       — the PintailDB C ABI and SDK
  Tutorial: a file format extension — LTSV step by step, and Excel as the real example
Benchmarks                   — dbgen/dsdgen, tpch_queries(), how to reproduce timings
Release notes                — CHANGELOG.md
Internals (for contributors) — links to docs/ARCHITECTURE.md and the other developer docs
```

## The function reference

1. **Fill in the metadata.** Add `description`, `examples` and `categories` to the function registry
   so `pintaildb_functions()` returns them (a static table keyed by function name, beside the
   registry in `function/`, no upward dependency).
   - Import the 573 entries that DuckDB's `functions.json` files have (MIT; names checked).
   - Write the rest. List them with
     `SELECT DISTINCT function_name FROM pintaildb_functions() WHERE description IS NULL`, split by
     category, and fill them in batches. CI reports the count; later it fails on a new function
     without a description.
2. **Generate the pages.** `tools/gen_function_docs` (a small Rust binary or Python script, as the
   other generators in `tools/`) queries `pintaildb_functions()`, runs each example to capture its
   result, and writes `docs/manual/src/functions/<category>.md`. The output is committed, so the
   diff shows what changed.
3. Same for settings, from `pintaildb_settings()`.

## Testing the examples

`tools/doccheck.py` (done, phase 4): runs each page's ```` ```sql ```` blocks in one shell session per page
(in memory, or on the file a `<!-- doccheck: db FILE -->` line names), runs ```` ```bash,run ```` blocks, and
compares each with the ```` ```text ```` block after it. `sql,no-run` and `text,no-check` opt out. CI runs it
in the `sqllogictest` job on every pull request. The conventions are in `docs/manual/README.md`.

Still to do: run the Python, Rust and C examples too (Python needs the package built in CI; Rust and C
could be compiled as tests).

## Publishing

- `.github/workflows/docs.yml`: on push to `main` that touches `docs/manual/**` (or the generated
  inputs), build `pintaildb`, run `doccheck`, regenerate the reference and fail if it differs,
  build `docs/site` (`npm run build`), then deploy with `actions/upload-pages-artifact` + `actions/deploy-pages`.
- On PRs: build and check only, no deploy.
- Repository settings: Pages source "GitHub Actions" (a one-time click by the owner).
- Versioned docs: later. Until 2.0, the site documents `main`; each release tag adds a note at the
  top of the page if it is older.

## Phases

| # | Work | Size |
|---|---|---|
| 1 | Skeleton: `docs/manual/`, `SUMMARY.md`, theme, logo, the docs workflow deploying to Pages | small |
| 2 | Introduction, install, quick start, tutorial; move PYTHON.md and NOTEBOOK.md in | medium |
| 3 | Interfaces: shell, Rust, C API, server | medium |
| 4 | `doccheck` and the CI job | small |
| 5 | Function metadata: import DuckDB's 573, generator, generated pages | medium |
| 6 | Descriptions and examples for the remaining functions, by category | large, can be split |
| 7 | SQL reference: data types and statements | large, can be split |
| 8 | Data import/export, configuration (generated settings), storage and performance | medium |
| 9 | Extensions and writing an extension, benchmarks | medium |
| 10 | Custom domain, home page, search tuning | home page and search done in phase 452 (the SvelteKit site); the domain later |

Phases 1–4 give a useful public site quickly; 5–9 can run in parallel sessions once the skeleton is on
`main` (they touch separate folders). Each phase gets its own branch.

## Open questions

1. Domain for the later website: `pintaildb.org` / `pintaildb.dev`, or stay on GitHub Pages?
2. Should the Python API reference also be generated (from docstrings, with `pdoc`) or written?
3. Rust API: link to docs.rs once the crates are published, or host `cargo doc` output on the site?
