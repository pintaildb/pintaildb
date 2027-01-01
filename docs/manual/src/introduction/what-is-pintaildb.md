# What is PintailDB

PintailDB is an **in-process analytical database**. Like SQLite, it is a library that runs inside your
program, with no separate server and no setup. Unlike SQLite, it is built for analysis: queries that scan,
filter, join and aggregate millions or billions of rows.

## How it is built for analytics

- **Columnar storage.** Data is stored and read a column at a time, so a query reads only the columns it uses,
  and similar values sit together, where they compress well.
- **Vectorized execution.** Operators work on batches of values instead of one row at a time, which keeps the
  CPU busy.
- **Parallel.** A query runs on all the cores of the machine.
- **Larger than memory.** Joins, aggregates and sorts that do not fit in memory spill to disk and finish
  instead of failing.
- **Files are tables.** Parquet, CSV and JSON files, local or on HTTP(S), S3, Google Cloud Storage and Azure, can
  be queried where they are, without loading them first.

[How it works](how-it-works.md) explains each of these, and follows a query from the SQL to its result.

## When to use it

PintailDB fits well when you want to:

- analyse files (Parquet, CSV, JSON, Excel) with SQL, on a laptop or a server;
- add fast analytical queries to an application written in Rust, Python or C;
- transform data between formats as part of a pipeline;
- serve a database to many users over the Postgres wire protocol.

It is not built for many small concurrent writes, as a transactional database serving a web application is.
It supports transactions with snapshot isolation, but it is tuned for large reads and bulk loads.

## Written in Rust

PintailDB is written in Rust. Its SQL dialect, file format and C API follow an established analytical database,
so its SQL and tools behave as users of that kind of system expect; the [project
README](https://github.com/pintaildb/pintaildb#readme) says which one, and its licence.

PintailDB is free software under the MIT licence.
