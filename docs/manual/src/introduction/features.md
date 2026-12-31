# Features at a glance

## SQL

- Joins of every kind (inner, outer, semi, anti, `ASOF`, `LATERAL`, positional), window functions, common table
  expressions (recursive too) and correlated subqueries.
- `PIVOT` and `UNPIVOT`, `QUALIFY`, `GROUP BY ALL`, `SELECT * EXCLUDE (...)` and other shortcuts.
- Nested types: `LIST`, `ARRAY`, `STRUCT`, `MAP` and `UNION`, with lambda functions over lists.
- Macros (scalar and table), sequences, views, indexes and constraints.
- `INSERT`, `UPDATE`, `DELETE` and `MERGE`, with `RETURNING`.
- Transactions with snapshot isolation.

## Files and remote storage

- Read and write Parquet, CSV, JSON, Excel and Avro files.
- Read SQLite databases in place.
- Read [Apache Iceberg tables](../data/iceberg.md), with time travel.
- Query files in place, with globs: `SELECT * FROM 'data/*.parquet'`.
- Remote files over HTTP(S), Amazon S3 (and S3-compatible stores), Google Cloud Storage and Azure Blob Storage,
  with credentials kept as secrets.

## Storage

- A database is a single file with a write-ahead log and checkpoints, or lives in memory.
- Columns are compressed: run-length, bit-packing, dictionaries, FSST and more.
- Several database files can be attached at once and queried together.

## Interfaces

| Interface | For |
|---|---|
| `pintaildb` shell | interactive work and scripts |
| Notebook | SQL in cells in the browser, with tables, charts and query plans |
| Python (`pip install pintaildb`) | DB API 2.0, results as Arrow, pandas or Polars, query dataframes by name |
| Rust (`pintaildb` crate) | embedding in Rust programs |
| C library (`libpintaildb_capi`) | embedding from C and any language with a C FFI |
| `pintaildb-server` | many clients over the Postgres wire protocol and Arrow Flight SQL |

## Built in

- TPC-H and TPC-DS data generators, queries and answers: `CALL dbgen(sf = 1)`, `CALL dsdgen(sf = 1)`
  (see [Benchmarks](../more/benchmarks.md)).
- Built-in extensions for remote storage, Excel, Avro, Iceberg, network addresses (`INET`), text encodings and
  full-text search, and an SDK to [write your own](../extensions/writing.md) (see
  [Built-in extensions](../extensions/built-in.md)).
