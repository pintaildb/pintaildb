# sqllogictest

PintailDB's SQL test runner. It runs `.test` files, which hold SQL statements and queries with their expected
results and errors, against PintailDB and records which files pass. The files are read from a checkout at
`../cpp-baseline` (set another path with `--baseline-root`). [`known_passing.txt`](known_passing.txt) is the CI
regression gate: every file listed there must still pass. The runner uses only the public API of `pintaildb`, behind
an `Engine` trait of its own, so the same runner can drive a second engine or two engines at once.

## Running

```bash
cargo build --release -p sqllogictest
./target/release/sqllogictest test/sql/select -v
```

## How a file is run

```
paths, directories or substrings ── discover ──► .test files (sorted)
                                                    │  -j threads take the next file
                                                    │  (--isolate: each in a child process)
                                                    ▼
parser::parse_file_as ── whole file into a tree of Records (loops nested, includes read, names translated)
                                                    │
                                                    ▼
runner::run_file ── own scratch directory, opens the database, runs the Records in order
   statement / query ──► Engine (PintailEngine, or DiffEngine around two engines)
                                                    │  QueryOutput: every cell as text, a type class per column
                                                    ▼
compare ── convert, sort (nosort / rowsort / valuesort), hash or value by value ──► Outcome
                                                    │
                                                    ▼
report ── totals, --status-out table, --passing-out list, --known-passing regressions ──► exit code
```

## Design

**A file is parsed whole before it runs.** `parser.rs` turns a file into a tree of `Record`s: `statement` and `query`
with their expected outcome, `loop` / `foreach` / `concurrentloop` bodies as nested records, `include`d files read
in place, and the settings and control directives (`mode`, `set`, `require`, `load`, `restart`, `reconnect`,
`hash-threshold`, `halt`, ...). `skipif` / `onlyif` for other systems and `mode skip` are settled while parsing, so
the runner only sees what applies to it. A file that doesn't parse is reported as an error with its line, not run
half way.

**Each file runs alone, in its own directory.** `run_file` makes a scratch directory per file (named by the file's
index, under a directory per process in the system temp folder) and fills the variables tests use for paths
(`TEST_DIR`, `TEMP_DIR`, `DATA_DIR`, `TEST_UUID`, ...). It opens a fresh database, runs the records, closes every
connection and removes the directory. The working directory is the checkout root, so the relative data paths
in tests resolve. Nothing is shared between files except the process.

**Files run in parallel, and a crash costs one file.** `-j N` threads (by default one per core) take the next file
from a shared counter. With `--isolate` each file runs in a child process of the same binary (`--worker`), killed
after `--timeout` seconds (300 by default); the child prints its report as one tab-separated line, and a crash, a
hang or an abort becomes an `ERROR` for that file while the run goes on. Scratch directories of children that were
killed are swept at the end.

**The engine is a trait, and outputs are text.** `engine.rs` defines `Engine`, `Database` and `Connection`;
`PintailEngine` wraps `pintaildb`. A query result comes back as `QueryOutput`: every cell cast to text (or NULL) and a
coarse type per column (boolean, integer, float, double, decimal with its scale, other). `compare.rs` then works as
the format asks: booleans as `1`/`0`, empty strings as `(empty)`, integers and decimals compared exactly, floats
and doubles with a tolerance, expected values written as a regex matched as one. Large results (past
`hash-threshold`) and labelled queries are compared by an MD5 hash of the values, and every query with the same
label must give the same hash. An expected result can also be a CSV file (`<FILE>:path`).

**A requirement that isn't met skips the file.** `require` checks a platform, the vector size or a setting the
runner knows; any other name is loaded as an extension. If it isn't there, the file stops and is reported as
skipped, not failed. A statement whose error contains `INTERNAL` fails the file even where the test expects an error (a
test can change that list with `set`).

**Differential runs wrap the engine.** `--diff-against` puts a `DiffEngine` around the engine under test: every
statement also runs on a second engine and every result is compared, while the test's own expectations still apply
to the first. Because it is just another `Engine`, loops, `restart`, `concurrentloop` and `require` work unchanged.
`--diff-against unoptimized` runs PintailDB a second time with `PRAGMA disable_optimizer`, which checks that every
optimizer pass keeps results the same (the unoptimized side may fail where the optimized one doesn't).
`--diff-against reference` uses the second engine of the `reference` cargo feature. A database file of the second
engine gets a `.difftest` suffix so the two never share one. Differences go to standard error or, with
`--diff-out`, one line each to a file.

**`PINTAILDB_SLT_PARSED=1` runs parsed statements.** Each statement is parsed first and run with
`Connection::query_statement` instead of as text, which checks that the parsed form of every statement in the corpus
runs as its text does. A parsed statement's text (in logs, profiles, `current_query()` and error locations) is the
statement printed as SQL, not what the test wrote, so the files that compare that text fail in this mode and only
there: `catalog/test_set_search_path`, `error/error_location_copied_query`, `error/lineitem_errors`,
`explain/test_explain_analyze`, `json/table/json_table_in_out_threads`, `logging/logging`,
`logging/logging_file_bind_replace`, `logging/logging_non_queryable_storage`, `logging/logging_types`,
`pg_catalog/system_functions`, `pragma/profiling/test_custom_profiling_disable_metrics` and
`table_function/range_lateral_threads` (all under `test/sql/`). Any other known-passing file that fails is a bug.

**CI fails on regressions, not on failures.** CI runs the whole set with `-j 2 --isolate --timeout 60
--allow-failures --known-passing tools/sqllogictest/known_passing.txt --status-out STATUS.md`. `--allow-failures`
lets files that never passed fail; `--known-passing` fails the run if any listed file that ran no longer passes, and
lists those files at the end with the line and the error of each.
Only files that ran are checked, so a run of one directory checks only that directory's entries. After a change that
makes more files pass, regenerate the list with `--passing-out` (the command is in the header of
`known_passing.txt`). A file whose result depends on the speed of the network is left out of the list: name it in
`NETWORK_DEPENDENT` in `src/report.rs`. It still runs and is counted.

**Five listed files download from a public server** (`FILES` in `src/downloads.rs`), which can refuse requests for a
while. If one of them runs out of time or is refused (status 429 or 5xx, or no connection) with `--isolate`, it is tried
once more at the end of the run, after `--retry-pause` seconds (60 by default), and the output says so: `RETRY <file>:
timed out after 60s, tried again: passed`. Where none of these servers can be reached at all, the file is left out,
which is no regression: `LEFT OUT <file>: no internet`. The summary then says `NOT COMPLETE` with their number. Don't
regenerate the list from such a run. No other file is tried again: the list is only for files that need a public server.
The error of a file that ran out of time shows its last HTTP requests with their status and the wait the server asked
for, but for `http_request_log_redaction.test`, which reads the log of requests itself.

**Some slow files are checked in a step of their own.** A run leaves out `.test_slow` files unless they are named or
`--slow` is given. [`known_passing_slow.txt`](known_passing_slow.txt) lists those in which several connections work at
once, also while a checkpoint runs or fails, and quick ones on Parquet files with different columns; CI and
`tools/ci_local.sh` run them by name, and every one must pass. The command is in the header of the list.

## Where to add things

| To add | Start in |
|---|---|
| a directive | a `Token` in `from_command` and a `Record` variant in `src/parser.rs`, and its handling in `run_record` in `src/runner.rs` |
| a `require` name | `require` in `src/runner.rs` |
| a comparison rule | `convert_value` or `values_equal` in `src/compare.rs` |
| a command-line option | `Args` in `src/bin/sqllogictest.rs`, passed on to the child in `run_isolated` if workers need it |
| a summary or report file | `src/report.rs` |
| another engine to run or compare against | an `Engine` implementation in `src/engine.rs` |

## Files

Every source and test file.

| File | What it does |
|---|---|
| `src/lib.rs` | `discover`: finds the `.test` files that match the given paths or patterns; declares the modules |
| `src/bin/sqllogictest.rs` | the command line: file selection, parallel and isolated runs, differential runs, the summary and the gate check |
| `src/parser.rs` | `TestFile`, `Record`, `ExpectedResult`, `SortStyle`: parses the `.test` format (statements, queries, loops, `require`, `mode`) |
| `src/runner.rs` | `run_file`, `RunConfig`, `Outcome`: runs a file's records against an engine and compares the results |
| `src/engine.rs` | the `Engine`, `Database` and `Connection` traits and `PintailEngine`; the optional `reference` feature adds a second engine |
| `src/compare.rs` | `convert_result`, `sort_values`, `hash_values`, `values_equal`: renders, sorts and hashes results before comparing them |
| `src/diff.rs` | `DiffEngine`, `DiffOptions`: runs every statement on two engines (for example with the optimizer off) and records where results differ |
| `src/report.rs` | `totals`, `status_markdown`, `passing_list`, `regressions`, `reason`: the summary, the per-directory status table and the known-passing check |
| `src/downloads.rs` | `is_tried_again`, `last_requests`: the files that download from a public server, and their HTTP requests in short |
| `src/baseline_names.rs` | `translate_sql`, `translate_result`: renames function and product names in a test's SQL, expected errors and expected results to PintailDB's, as `names.tsv` lists them |
| `src/reference_ffi.rs` | the C++ baseline's C API names the `reference` engine calls in `libduckdb-sys`, under the `pintaildb_*` names `engine.rs` uses |
| `tests/mock_engine.rs` | drives the runner end to end with a scripted engine |
| `known_passing.txt` | the sorted list of test files that must pass in CI |
| `known_passing_slow.txt` | the sorted list of `.test_slow` files that must pass in CI: several connections at once, Parquet files with different columns |
| `names.tsv` | every name the rename of 2026-12-08 changed (the baseline's, PintailDB's, occurrences); `src/baseline_names.rs` and `tools/function_docs.py` read it |
