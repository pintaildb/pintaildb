# PintailDB compared with C++ baseline, module by module

Written on 2026-12-02, comparing `duckrs` at `02023cc` with `../cpp-baseline` at `d4eea3f208d`.

The comparison was made from file headers, struct definitions and a few direct diffs (the grammar
file, the TPC queries and answers, the function names of `pintaildb.h`, the shell's dot-command table).
It was not a full read of the code, so treat each row as a map, not an audit. The "closeness" column
is a judgment made from those comparisons.

Rows are ordered from closest to C++ to furthest.

| Module | Closeness to C++ | Kept the same | Main difference | Biggest gap |
|---|---|---|---|---|
| tpch | Very close | File-by-file dbgen; queries and answers byte-identical | Yields chunks instead of appending to tables; text pool built up front | Answers for SF 10 and 100 not embedded |
| tpcds | Very close | File-by-file dsdgen; queries and answers byte-identical | One context struct in place of C globals | Byte-for-byte test covers SF 0.01 only |
| parser | Very close | Reads the C++ baseline's own grammar file; same packrat matching; same `ToString` | Recursive matcher on large-stack threads; transformer finds parts by rule name | Vendored grammar is 21 lines behind `../cpp-baseline`; no autocomplete |
| common | Close | `string_t`, vectors, hashes, serializer, sort keys and float printing match bit for bit | LIST/ARRAY kept in a side store in the row format; sort is by key bytes; collections are in memory only | No Arrow or ADBC in this crate; no spilling of collections |
| capi | Close | Every function name found in `pintaildb.h` v1 is exported | Pending results and client-run tasks are shims; results are materialized | v2 API and extension API not ported |
| cli | Close | Options, output modes, 67 of 72 dot commands, highlighting | `rustyline` instead of linenoise; renderers return text | No autocomplete, pager or manual; several commands are no-ops |
| optimizer | Close | About 45 passes with the same names; DPhyp join ordering; 27 of 31 rewrite rules | Whole-table statistics computed on demand; reduced cardinality estimator; different pass order in places | LEFT joins not reordered; row group pruner and CTE join filter passes missing |
| planner | Close | Binder mirrors the C++ files; same subquery flattening method | Enums instead of class hierarchies; one binder struct; lateral join operator | Subqueries it cannot flatten run once per outer value |
| function | Mixed | Overload resolution, implicit cast costs, arithmetic semantics, exact `printf` and t-digest | String, date, list, regexp and JSON functions run row by row through `Value`; aggregates are one enum of states | No time zones; holistic aggregates hold all rows |
| main | Mixed | Database, connection, prepared statement, appender, settings from `settings.json`, secrets | Client runs triggers and data-modifying CTEs itself; prepared statements rebind every run | No true streaming of results; no extension loading |
| execution | Mixed | Source / operator / sink roles, pipelines, morsel parallelism, aggregate hash table, ART layout | Pipelines run one after another with no event scheduler; hash join looks up by sort key | Window function is row by row and quadratic in the worst case |
| storage | Different design | File format, all decoders, compression choice, WAL record format, encryption | No row groups in memory: tables are rewritten on UPDATE, DELETE and ALTER; indexes rebuilt at each checkpoint | A small UPDATE on a large table costs far more than in C++ |
| catalog | Different design | Entry kinds, name rules, default views and macros | Plain maps with a copied catalog per transaction, instead of versioned catalog sets and an undo buffer; no central dependency manager | Transaction start cost grows with the number of catalog entries |

The pattern across the table: anything that must match bytes on disk or values in results was ported
literally, and anything about how data is held and changed at runtime was redesigned to be simpler.

## Where each module lives

| Module | Rust | C++ |
|---|---|---|
| tpch | `crates/pintaildb-tpch` | `extension/tpch` |
| tpcds | `crates/pintaildb-tpcds` | `extension/tpcds` |
| parser | `crates/pintaildb-parser` | `src/parser` |
| common | `crates/pintaildb-common` | `src/common` |
| capi | `crates/pintaildb-capi` | `src/main/capi` |
| cli | `crates/pintaildb-cli` | `tools/shell`, `src/common/box_renderer.cpp` |
| optimizer | `crates/pintaildb-core/src/optimizer` | `src/optimizer` |
| planner | `crates/pintaildb-core/src/planner` | `src/planner` |
| function | `crates/pintaildb-core/src/function` | `src/function`, `extension/core_functions` |
| main | `crates/pintaildb-database`, `crates/pintaildb` | `src/main` |
| execution | `crates/pintaildb-core/src/execution` | `src/execution`, `src/parallel` |
| storage | `crates/pintaildb-core/src/storage` | `src/storage` |
| catalog | `crates/pintaildb-core/src/catalog` | `src/catalog`, `src/transaction` |
