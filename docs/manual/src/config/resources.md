# Memory, threads and temporary files

This page explains how PintailDB uses the machine: how many threads run a query, how much memory it may take, and
where it writes data that does not fit in memory. All of it is controlled with [settings](settings.md).

## Threads

PintailDB runs a query on several threads at once. The `threads` setting (alias `worker_threads`) says how many; by
default it is the number of CPU cores of the machine.

```sql
SELECT current_setting('threads') AS threads;
```

```text,no-check
┌─────────┐
│ threads │
│  int64  │
├─────────┤
│       8 │
└─────────┘
```

`SET threads = n` changes it for the whole database, from the next query on. It must be at least 1:

```sql
SET threads = 2;
SELECT current_setting('threads') AS threads;
```

```text
┌─────────┐
│ threads │
│  int64  │
├─────────┤
│       2 │
└─────────┘
```

```sql
SET threads = 0;
```

```text
Syntax Error: Must have at least 1 thread!
```

`threads` applies to the whole database, so it cannot be set for one connection (`SET SESSION threads` is an
error). `RESET threads` goes back to the number of cores.

```sql
RESET threads;
```

## The GPU on Macs

On Macs with Apple silicon, PintailDB runs large aggregates over a table in a database file on the GPU where that is
expected to be faster: `sum`, `count`, `avg`, `min` and `max`, with filters and `GROUP BY`, from a million rows on.
The results are the same as on the CPU. Sums and averages of `DOUBLE` columns always stay on the CPU, as the GPU could
round them differently. A query's first run uses the GPU only if
it is large enough to make up for starting it, and `memory_limit` is at least 1 GB; others get it from about their third
run on. The shell starts the GPU in the background when you open a database file of 256 MB or more at its prompt, so that
your first query need not wait for it. In version 0.4.2 and before, no query uses the GPU before about its third run.
`EXPLAIN` shows `Gpu Scan Aggregate` where the GPU is used. To turn it off:

```sql
SET gpu = 'off';
```

`RESET gpu` goes back to the default, `'auto'` on these Macs. Setting the environment variable `PINTAILDB_GPU=off` turns
it off for a whole process.

Where there is no GPU to use, such as in a virtual machine, or if the GPU fails, queries run on the CPU as before, without
an error. On Intel Macs, Linux and Windows the GPU is off.

## Memory limit

`memory_limit` (alias `max_memory`) is the most memory PintailDB may use for the data it manages. By default it is
80% of the machine's memory. It applies to the whole database: all connections and all queries share it.

```sql
SET memory_limit = '1GiB';
SELECT current_setting('memory_limit') AS memory_limit;
```

```text
┌──────────────┐
│ memory_limit │
│   varchar    │
├──────────────┤
│ 1.0 GiB      │
└──────────────┘
```

The value is a number and a unit. `KB`, `MB`, `GB` and `TB` count in powers of 1000, `KiB`, `MiB`, `GiB` and `TiB`
in powers of 1024; the case does not matter, and the `B` can be left out (`2g`). The setting always shows the value
in powers of 1024, so `'500MB'` shows as `476.8 MiB`. A percentage (`'50%'`) is that share of the machine's
memory. `'-1'` or `'none'` removes the limit. A number with no unit is an error:

```sql
SET memory_limit = '100';
```

```text
Parser Error: Unknown unit for memory: '' (expected: KB, MB, GB, TB for 1000^i units or KiB, MiB, GiB, TiB for 1024^i units)
```

### What counts toward the limit

The limit covers the memory of the buffer manager (below): the blocks of database files it keeps in memory, and
what the operators that can spill to disk hold while a query runs (the hash tables of joins and GROUP BY, the rows
of a sort, a query result being gathered). Rows that other operators keep, such as a materialized CTE, count while
there is room for them. Tables of a database in memory and the results of finished queries are not counted, so the
process can use more memory than the limit.

`operator_memory_limit` sets, for one connection, the most memory query intermediates (sorts, hash tables) may
take; by default it is not set, and they share `memory_limit`.

### When the limit is reached

When an operator needs more memory than the limit leaves, PintailDB first drops cached blocks of database files it
can read again. If that is not enough, the operators that can spill write part of their data to temporary files
and go on:

- **ORDER BY** sorts the rows that do not fit into runs that go to files, and merges them on the way out. A
  `ORDER BY ... LIMIT n` keeps only `n` rows and does not need to spill.
- **GROUP BY** writes the rows of groups that do not fit to files, by the hash of the group, and aggregates each
  file on its own once the rows in memory are done. With aggregates that keep their rows (`median`, `string_agg`,
  `list`, or any with ORDER BY), it writes what they have so far of every group.
- **Hash joins** write part of the build side, and the rows of the other side that match those keys, to files,
  and join each part on its own afterwards.
- **Query results** that are gathered whole are kept partly in files.

This GROUP BY has 300,000 groups, more than 10 MB of memory holds, and still runs:

```sql
SET memory_limit = '10MB';
SELECT count(*) AS groups, sum(total) AS total
FROM (
    SELECT i % 300000 AS g, sum(i) AS total FROM range(1000000) t(i) GROUP BY g
);
```

```text
┌────────┬──────────────┐
│ groups │    total     │
│ int64  │    int128    │
├────────┼──────────────┤
│ 300000 │ 499999500000 │
└────────┴──────────────┘
```

Operators that cannot spill (window functions, nested loop joins, and rows of GEOMETRY or VARIANT values) keep
their data in memory. So does an aggregate that keeps its rows, such as `median` or `string_agg`, for each single
group: `string_agg(x ORDER BY y)` over a whole table needs room for all of it. When there is no room for it, or no temporary directory to spill to, the query fails with an
`Out of Memory Error`. Raising `memory_limit` helps, and so can fewer `threads`.

## Temporary files

### temp_directory

Spilled data goes to files in `temp_directory`. For a database file `shop.db` it is `shop.db.tmp`, next to the file;
for a database in memory it is `.tmp` in the current folder. The folder is made when the first file is written and
removed again after the query, if PintailDB made it; each file is removed as soon as nothing reads it.

```sql
SELECT current_setting('temp_directory') AS temp_directory;
```

```text
┌────────────────┐
│ temp_directory │
│    varchar     │
├────────────────┤
│ .tmp           │
└────────────────┘
```

`SET temp_directory = '/path/to/folder'` puts the files elsewhere, for example on a larger or faster disk. An empty
value turns spilling off: a query that does not fit in memory then fails.

```sql
SET temp_directory = '';
SELECT count(*) AS groups, sum(total) AS total
FROM (
    SELECT i % 300000 AS g, sum(i) AS total FROM range(1000000) t(i) GROUP BY g
);
```

```text,no-check
Out of Memory Error: could not spill data to disk (8.5 MiB/9.5 MiB used)
Database is launched in in-memory mode and no temporary directory is specified.
Unused blocks cannot be offloaded to disk.

Launch the database with a persistent storage back-end
Or set SET temp_directory='/path/to/tmp.tmp'
```

```sql
RESET temp_directory;
```

`temp_file_encryption = true` encrypts the temporary files of an encrypted database.

### max_temp_directory_size

`max_temp_directory_size` caps how much the temporary files may take together. By default there is no cap; the
setting then shows `90% of available disk space`. It takes the same sizes as `memory_limit`. A query whose files
would pass the cap fails:

```sql
SET max_temp_directory_size = '1KB';
SELECT count(*) AS groups, sum(total) AS total
FROM (
    SELECT i % 300000 AS g, sum(i) AS total FROM range(1000000) t(i) GROUP BY g
);
```

```text,no-check
Out of Memory Error: failed to offload data block of size 16.0 KiB (0 bytes/1000 bytes used).
This limit was set by the 'max_temp_directory_size' setting.
You can adjust this setting, by using (for example) PRAGMA max_temp_directory_size='10GiB'
```

```sql
RESET max_temp_directory_size;
RESET memory_limit;
```

## The buffer manager

The buffer manager holds the memory of the whole database, up to `memory_limit`. Blocks of database files are read
into it when a query needs them and stay there while there is room, so a second query on the same data does not
read the file again. The operators that can spill take their memory from it too. When it is full, it first drops
blocks it can read again from the file, and the operators then spill.

## Looking at memory and temporary files

`pintaildb_memory()` shows, for each kind of use (the tag), the bytes in memory and in temporary files right now.
`pragma_database_size()` (see [PRAGMA statements](pragmas.md)) shows the memory in use and the limit.

```sql
SELECT tag, memory_usage_bytes, temporary_storage_bytes
FROM pintaildb_memory()
LIMIT 4;
```

```text,no-check
┌────────────────┬────────────────────┬─────────────────────────┐
│      tag       │ memory_usage_bytes │ temporary_storage_bytes │
│    varchar     │       int64        │          int64          │
├────────────────┼────────────────────┼─────────────────────────┤
│ BASE_TABLE     │                  0 │                       0 │
│ HASH_TABLE     │                  0 │                       0 │
│ PARQUET_READER │                  0 │                       0 │
│ CSV_READER     │                  0 │                       0 │
└────────────────┴────────────────────┴─────────────────────────┘
```

`pintaildb_temporary_files()` lists the temporary files that exist now, with their path and size. Between queries
there are none:

```sql
SELECT * FROM pintaildb_temporary_files();
```

```text
┌─────────┬───────┐
│  path   │ size  │
│ varchar │ int64 │
└─────────┴───────┘
      0 rows
```

## preserve_insertion_order

By default (`preserve_insertion_order = true`) a query with no ORDER BY returns rows in the order they were
inserted or read. `SET preserve_insertion_order = false` lets PintailDB return them in any order, which can save work
for queries with a LIMIT. Use ORDER BY when the order matters.

## Practical advice

- Leave `threads` at its default unless other programs need the cores. Fewer threads also lower peak memory, as each
  thread has its own part of a hash table or sort.
- On a machine shared with other programs, set `memory_limit` below what is free, for example
  `SET memory_limit = '4GB'`. Keep in mind that tables of a database in memory come on top of it.
- For data larger than memory, make sure `temp_directory` is on a disk with room, and set `max_temp_directory_size` if
  that disk is shared.
- To set these for every session of the shell, put the `SET` statements in `~/.pintaildbrc` (see
  [The pintaildb shell](../interfaces/shell.md)).
