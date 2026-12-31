# pintaildb-sqlite: design

For people working on the crate. To use it, see [`README.md`](README.md).

It reads the [SQLite file format](https://www.sqlite.org/fileformat2.html) itself, in safe Rust.

| File | What is in it |
|---|---|
| `file.rs` | the header, pages, the write-ahead log, noticing other writers |
| `btree.rs` | walking the pages of a table, cells, overflow pages, records |
| `schema.rs` | `sqlite_schema`, and the parts of CREATE TABLE that say how rows are stored |
| `scan.rs` | `sqlite_scan`: records into typed vectors |

`ATTACH` is in `pintaildb-database` (`open_sqlite_file`): a read-only database in memory with a view over `sqlite_scan` for
each table.

## Decisions

**No locks, but a check before rows are given on.** SQLite's locks are POSIX byte-range locks, which need `unsafe`
calls. Instead, the size, time and header of the file (with SQLite's change counter) and the header of its log are remembered when it is opened, and compared
after each chunk is read and before it is given on. A change makes the query fail. New transactions at the end of the log
change neither, and the reader does not look at them.

**A SQLite file is opened once and never closed.** Closing any descriptor of a file drops all POSIX locks the process has
on it, also those of a SQLite library in the same process, and another process could then write into the middle of its
transaction. `pintaildb_core::storage::sqlite_files` keeps each file open until the process ends, and the functions that look
at a file's first bytes use it too. This costs one descriptor per database. The log and the journal carry no such locks.

**The log is checked as SQLite does it:** frames count up to the last commit whose checksums and salts are right.

**A journal with something to roll back is an error.** The database file may hold half a transaction. Opening is tried
again for half a second, in case a writer is just finishing.

**A value that doesn't fit its column is an error,** never NULL or a guess. `all_varchar` reads everything.

**Damaged files give errors.** Offsets and sizes are checked, a table can't have more pages than the file, nor
its long values together, and a record can't be longer than the file.

**One thread reads a table.** Table functions have one source of rows.
