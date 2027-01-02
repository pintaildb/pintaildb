# Changelog

## Unreleased

### New features

- `import_model` also reads the models that LightGBM saves as text, and `predict`, `predict_class` and `predict_proba` give what
  LightGBM gives ([#575](https://github.com/pintaildb/pintaildb/pull/575)).
- In the shell, `.save NAME` keeps the last statement, and `.run NAME` runs it again, also in a later session. `.run` lists the
  saved queries ([#542](https://github.com/pintaildb/pintaildb/pull/542)).
- At the shell's prompt, all lines of a statement can be changed until it runs: Up and Down move between them. Further lines no
  longer start with `‣` ([#535](https://github.com/pintaildb/pintaildb/pull/535)).
- SQLite databases can be read: `ATTACH 'app.db' (TYPE sqlite)`, `pintaildb app.db`, or `sqlite_scan('app.db', 'users')` for one
  table. They are never written ([#450](https://github.com/pintaildb/pintaildb/pull/450)).
- The shell no longer writes commands that carry a password or a key, such as `CREATE SECRET`, to its history file. What is in
  the file already stays there ([#398](https://github.com/pintaildb/pintaildb/pull/398)).
- The shell suggests the rest of an earlier command in grey as you type. Right takes it over, Alt+Right one word of it, and
  `.render_completion off` turns this off. `.highlight off` now also applies to what is typed after it
  ([#352](https://github.com/pintaildb/pintaildb/pull/352)).
- `exit`, `quit` or `help` typed without the dot at the prompt now says which command to use. In an unfinished statement, the
  shell says that the statement has to end first
  ([#352](https://github.com/pintaildb/pintaildb/pull/352)).
- In the shell, Tab offers what fits: your columns and tables come first, only the columns of the tables the query names, and no
  operators or functions of the system before you type their first letters. The list shows the type of each column
  ([#347](https://github.com/pintaildb/pintaildb/pull/347)).
- In the shell, `.edit` (or `\e`) opens a statement in your text editor and brings it back to the prompt, and `.history` lists
  earlier commands, of which the shell now keeps 1000 instead of 100
  ([#396](https://github.com/pintaildb/pintaildb/pull/396)).
- After each statement typed at the shell's prompt, a line says how many rows it gave or wrote and how long it took, such as
  `5 rows inserted in 3 ms`. `.status off` turns it off ([#395](https://github.com/pintaildb/pintaildb/pull/395)).
- A long result at the prompt opens in a pager, `less` or what `PAGER` names, so that you can scroll and search it.
  `.pager off` turns this off; `.pager` did nothing until now
  ([#393](https://github.com/pintaildb/pintaildb/pull/393)).
- The shell's prompt shows the database in use, and `*` while a transaction is open: `shop*> `. It was `D ` before, and
  `.prompt 'D '` brings that back; `.prompt` did nothing until now
  ([#394](https://github.com/pintaildb/pintaildb/pull/394), [#503](https://github.com/pintaildb/pintaildb/pull/503)).
- The shell shows a picture of a pintail when it starts in a terminal with colors. `.startup_text version` or
  `.startup_text none` in `~/.pintaildbrc` turns it off; the command did nothing until now
  ([#344](https://github.com/pintaildb/pintaildb/pull/344)).
- The website's blog has an article on how a Parquet file is read: what the reader skips, how it decodes the rest, and how to write
  files that are fast to query ([#402](https://github.com/pintaildb/pintaildb/pull/402)).
- The website's blog has a guide to large and messy Parquet files, from the first look at a folder to a clean-up job that can run
  every night ([#545](https://github.com/pintaildb/pintaildb/pull/545)).
- In the notebook, the legend of a chart works from the keyboard and for screen readers: Tab reaches each series, and Enter or
  Space hides it or shows it again ([#478](https://github.com/pintaildb/pintaildb/pull/478)).
- In the shell, the name of a table alone runs as a query: `orders;`. `getenv('NAME')` reads an environment variable, and
  `shell_history()` gives what you typed to a query ([#554](https://github.com/pintaildb/pintaildb/pull/554)).
- The shell's `.log FILE` writes a line for each statement, with its time and how it ended; it did nothing until now. Statements
  that carry a password or a key are not written out ([#554](https://github.com/pintaildb/pintaildb/pull/554)).
- In the shell, `.help` and Tab no longer name the commands that do nothing yet, such as `.binary`. They are still accepted, and
  at the prompt they say that they have no effect ([#549](https://github.com/pintaildb/pintaildb/pull/549)).
- The shell's `.files PATTERN` names the files it finds, also database files with several tables and files that can't be read,
  which stopped it until now ([#560](https://github.com/pintaildb/pintaildb/pull/560)).
- Metabase works with `pintaildb-server`: it finds the tables, views, columns, keys and comments, and its query builder answers
  questions, those about days relative to today included. Until now only questions written in SQL worked
  ([#517](https://github.com/pintaildb/pintaildb/pull/517)).
- In `pintaildb-server`, named time zones work without `LOAD icu`, as in `now() AT TIME ZONE 'Asia/Kolkata'`, and TIMESTAMPTZ can
  be cast to DATE. Times are in UTC, also where a client runs `LOAD icu` itself: until now that switched the whole database to
  the time zone of the server's computer ([#517](https://github.com/pintaildb/pintaildb/pull/517)).
- SQL tools that connect to `pintaildb-server` with the Postgres JDBC driver, such as DBeaver, see primary and foreign keys, indexes,
  types and functions, and columns of types Postgres doesn't have, such as lists. `current_setting('server_version_num')` works,
  and so does choosing a transaction isolation level up to REPEATABLE READ
  ([#517](https://github.com/pintaildb/pintaildb/pull/517)).
- Grafana's query builder works with `pintaildb-server`: it lists the tables and columns. Until now only panels written in SQL worked
  ([#521](https://github.com/pintaildb/pintaildb/pull/521)).
- In `pintaildb-server`, `information_schema` lists only the database in use and the session's temporary tables, as in Postgres, so that
  tools no longer mix up tables of the same name in attached databases. `SHOW ALL TABLES` still lists the tables of all
  ([#521](https://github.com/pintaildb/pintaildb/pull/521)).

### Performance

- `GROUP BY` with one or two aggregates, and `COUNT(DISTINCT ...)`, take about half the time again, and much less memory, where
  some values come often and new ones keep coming, as in logs with many different texts. They had been slower since 0.1.5
  ([#558](https://github.com/pintaildb/pintaildb/pull/558)).
- Queries on the system tables, such as `pintaildb_columns()` and those that SQL tools send to `pintaildb-server`, plan much faster
  in databases with many tables. With 1,000 tables, a typical set of such queries takes about a seventh of the time
  ([#524](https://github.com/pintaildb/pintaildb/pull/524)).
- On Macs with Apple silicon, the shell starts the GPU in the background when you open a database file of 256 MB or more at its
  prompt, so your first large query doesn't wait for it: TPC-H Q1 at scale factor 10 takes 75 ms instead of 117 with 8 threads
  ([#343](https://github.com/pintaildb/pintaildb/pull/343)).
- On Macs with Apple silicon, large aggregates over a table in a database file use the GPU from their first run on, where that
  is faster: the first run of TPC-H Q1 at scale 10 takes 168 instead of 759 ms
  with one thread, and 110 instead of 147 with eight
  ([#323](https://github.com/pintaildb/pintaildb/pull/323)).
- A query with `GROUP BY` of a key and other columns of the same table, then `ORDER BY` and a small `LIMIT`, groups by the key
  alone and reads the other columns only for the rows it keeps, where no two rows of the table share a key. TPC-H Q10 takes
  about half the time
  ([#319](https://github.com/pintaildb/pintaildb/pull/319)).
- The rows of a query over a materialized CTE go straight on to the join, aggregate or table that reads them, where they were
  stored first and then read by one thread. TPC-H Q22 takes less time on several threads
  ([#318](https://github.com/pintaildb/pintaildb/pull/318)).
- Joins with a table on a key that another, filtered table also limits read less: the suppliers of the nations of one region,
  not all suppliers. TPC-H Q5 at SF10 takes about 22% less time on 1 thread and 14% less on 8
  ([#322](https://github.com/pintaildb/pintaildb/pull/322)).
- A query that filters a table by the same long `IN` list twice, once with more conditions, reads the table once. With faster
  `substring(x, 1, 2)`, semi and anti joins and reading of compressed texts, TPC-H Q22 takes about half the time on one thread
  ([#313](https://github.com/pintaildb/pintaildb/pull/313)).
- `count(DISTINCT x)` of an integer by columns of a joined table takes about half the time where each of that table's rows matches
  several rows: TPC-H Q16 at scale 10 takes 100 instead of 182 ms with one thread and 29 instead of 51 with eight, with
  less memory
  ([#331](https://github.com/pintaildb/pintaildb/pull/331)).

### Documentation

- The manual has a page on connecting Grafana, Metabase, DBeaver and other SQL tools to `pintaildb-server`: what to enter, and what
  works with each ([#509](https://github.com/pintaildb/pintaildb/pull/509)).
- The manual has a troubleshooting page: common errors, what causes them and what to do
  ([#489](https://github.com/pintaildb/pintaildb/pull/489)).
- The manual has a page on triggers: how to write one, with examples such as a log of changes, and what is not supported
  ([#486](https://github.com/pintaildb/pintaildb/pull/486)).
- The manual has a page "How it works": what happens to a query from the SQL to its result, and how the engine uses columns, cores,
  memory and the database file ([#481](https://github.com/pintaildb/pintaildb/pull/481)).
- Homebrew installs the shell and the C library on macOS and Linux: `brew install pintaildb/tap/pintaildb`. Each release
  updates it ([#330](https://github.com/pintaildb/pintaildb/pull/330)).
- The manual has a page on `MATCH_RECOGNIZE`, which finds runs of rows that follow a pattern, such as a price that falls and then
  rises ([#488](https://github.com/pintaildb/pintaildb/pull/488)).
- The website shows a chart of the benchmark results, on the home page and the manual's Benchmarks page
  ([#530](https://github.com/pintaildb/pintaildb/pull/530)).

### Fixes

- **Dropping a column of a table without rows, or changing its type, no longer makes the database file unreadable.** When such a
  table had been saved before, the next save, also the one on closing, wrote a file that nothing could open, with all tables in
  it. Versions up to 0.4.4 do this. Files broken this way open again now, with all their rows
  ([#578](https://github.com/pintaildb/pintaildb/pull/578)).
- **Large joins no longer leave out rows on more than 4 threads.** Without an error, inner, right and semi joins could lose rows
  that match, where the key is an `INTEGER`, `BIGINT` or `DATE` with values far apart and the smaller side has more than about
  262,000 rows. Database files aren't damaged, but tables filled by such a join since 0.1.4 can lack rows, and `UPDATE ... FROM`
  and `DELETE ... USING` can have missed some ([#566](https://github.com/pintaildb/pintaildb/pull/566)).
- **`INSERT ... ON CONFLICT DO UPDATE` and `INSERT OR REPLACE` no longer lose rows that have the same key as an earlier row of the
  same statement.** Only the first row of each key counted, without an error: 1000 rows that each add 1 to a counter added 1. Now
  they are applied in the order of the input. The new values are also no longer calculated for rows that the `WHERE` leaves out,
  and upserts that update many rows take about half the time. If rows of the statement share a key, a `SET` that changes the key
  is now an error ([#550](https://github.com/pintaildb/pintaildb/pull/550)).
- `INSERT ... ON CONFLICT DO UPDATE` and `INSERT OR REPLACE` now set off the `UPDATE` triggers of the table too. Before, rows were
  updated without them, so a trigger that logs changes missed these
  ([#559](https://github.com/pintaildb/pintaildb/pull/559)).
- **A database no longer breaks when one transaction drops a table while another adds a foreign key to it.** The second to commit
  now fails with an error that names both tables. Before, every statement after that could fail until a restart, or the file did not
  open again. Most such files open now, with the dropped table still in them
  ([#538](https://github.com/pintaildb/pintaildb/pull/538)).
- **`EXPORT DATABASE` and `COPY FROM DATABASE` include the triggers**, which they left out without a word. The triggers do not run
  for the rows that are copied or imported ([#571](https://github.com/pintaildb/pintaildb/pull/571)).
- **`COPY` with `PARTITION_BY` no longer loses rows where two values differ only in upper and lower case**, as `a` and `A`. Most Macs
  and Windows take their folders for the same one, so one file replaced the other. The second folder is now named by the codes of its
  letters, as `k=%41`, which reads as `A`. Nothing changes in cloud storage ([#571](https://github.com/pintaildb/pintaildb/pull/571)).
- A foreign key holds between transactions: when one deletes a row while another adds a row that refers to it, the second to
  commit now fails. Both went through before, and the new row referred to nothing
  ([#547](https://github.com/pintaildb/pintaildb/pull/547)).
- What a table or a trigger uses, such as a macro, a sequence or another table, can no longer be dropped by a transaction that overlaps
  with the one creating it: the second commit fails. A macro that a table uses can only be dropped with `CASCADE`
  ([#536](https://github.com/pintaildb/pintaildb/pull/536)).
- A foreign key in a nested schema refers to the table of its own schema. Exports of older versions with such keys can be imported
  ([#536](https://github.com/pintaildb/pintaildb/pull/536)).
- **Numbers in a JSON column keep all their digits.** `COPY ... TO` a JSON file, `to_json`, `json_extract` and the other JSON
  functions rounded numbers with more than about 16 digits, without an error: `12345678901234.56789` became
  `12345678901234.568` ([#573](https://github.com/pintaildb/pintaildb/pull/573)).
- Views with `PIVOT` or a recursive CTE no longer keep the name of the database they were made in, so they also work when the file is
  attached under another name ([#536](https://github.com/pintaildb/pintaildb/pull/536)).
- `nextval` is refused in a read-only transaction, except for temporary sequences
  ([#536](https://github.com/pintaildb/pintaildb/pull/536)).
- **HUGEINT and UHUGEINT keep all their digits in Parquet files**, and so do the IPv6 addresses of INET. They were written as DOUBLE,
  which rounds them after about 15 digits, without an error. Other programs now see a DECIMAL(38, 0) where they saw a DOUBLE, also
  for a `sum` of integers, and 16 bytes if a value has more digits; a cast to DOUBLE in the `COPY` keeps the old form
  ([#576](https://github.com/pintaildb/pintaildb/pull/576)).
- `ALTER TABLE ... ALTER ... TYPE ... USING` can read a field of a lambda parameter, and `DROP NOT NULL` of a generated column is no
  longer an error ([#536](https://github.com/pintaildb/pintaildb/pull/536)).
- The shell no longer refuses a `MATCH_RECOGNIZE` whose pattern has a `?`, such as `PATTERN (a? b)`. It took the `?` for a
  parameter ([#505](https://github.com/pintaildb/pintaildb/pull/505)).
- **CSV files that `COPY ... TO` wrote are read back with the values they had.** Without options, `COPY ... FROM` took a value in
  single quotes for a quoted one and left out the quotes, and could miss that the file uses double quotes, so that empty texts were
  loaded as the two characters `""`. `COPY ... TO` now puts such values in double quotes, and in a file of one column also those with
  a `;`, a `|` or a tab ([#572](https://github.com/pintaildb/pintaildb/pull/572)).
- `read_csv` no longer leaves out the lines of a file with one column when only its last line has a `;`, a `|` or a tab
  ([#572](https://github.com/pintaildb/pintaildb/pull/572)).
- Views that list tables, columns or schemas, and live in attached databases, give the right list when one query reads views of several
  databases. Until now one database could be listed twice, under the name of another that was missing
  ([#526](https://github.com/pintaildb/pintaildb/pull/526)).
- In an open transaction, `pintaildb_tables()`, `pintaildb_columns()` and the other lists show what the transaction changed in any
  attached database. Until now they did so only for the database in use
  ([#526](https://github.com/pintaildb/pintaildb/pull/526)).
- Long texts that `min`, `max`, `first`, `any_value`, `arg_min` and `arg_max` keep for each group count for `memory_limit`, so such
  queries go to files instead of taking many times the limit. Where `temp_directory` is empty, a query that passed a low limit
  before can now end with `Out of Memory`
  ([#514](https://github.com/pintaildb/pintaildb/pull/514)).

## 0.4.4

This release fixes two faults that can lose data or hide rows, so please update soon. The format of database files stays the same.

### Fixes

- A checkpoint no longer writes over metadata of a table that is still needed. After updates, appends and checkpoints over time,
  one column of a row group could not be read any more, which mostly showed in tables with wide `STRUCT` columns. Seen in
  0.2.10, 0.3.6 and 0.4.3. A file in which this was about to happen is put right by the next checkpoint that writes to it; what
  was already written over does not come back, but the other columns and rows of such a table can still be read and copied to a
  new one. Until you can update, `SET experimental_metadata_reuse = false` before each save avoids it
  ([#528](https://github.com/pintaildb/pintaildb/pull/528)).
- Queries no longer miss rows that a `MERGE` added. After a `MERGE` that only added rows, filters, `min`, `max`, `UPDATE` and
  `DELETE` could skip the new rows. In a table without a key, the same `MERGE` run again could add the same rows a second time,
  if its `ON` or its source also limits the key, as in `ON t.k = s.k AND t.k >= 20`. All versions tried since 0.2.2 have this.
  `SELECT k, count(*) FROM t GROUP BY k HAVING count(*) > 1` finds rows that are there twice
  ([#513](https://github.com/pintaildb/pintaildb/pull/513)).

## 0.4.3

This release is for people who share database files with older versions of DuckDB, and fixes two smaller faults. The format of database
files stays the same.

### Fixes

- **Files that you share with DuckDB 1.0 to 1.5 can be used there again after PintailDB changed them.** This is about files with
  a storage version before `v2.0.0` that have views, or a cast in a view, macro, index, generated column, `DEFAULT` or `CHECK`.
  DuckDB refused the file or its views, and comments on the columns of views could get lost or appear on another column. Your
  rows were not affected. **What to do:** open the file with this version, query each view once (not between `BEGIN` and
  `COMMIT`), make any change, and save it with `CHECKPOINT`. Comments that got lost don't come back
  ([#476](https://github.com/pintaildb/pintaildb/pull/476)).
- DuckDB 1.0 and 1.2 can read large tables with list, array or map columns that PintailDB writes to files of storage versions 1.0
  and 1.2. They stopped with `Could not find node in column segment tree!` if the table had more than 122,880 rows. No rows were
  lost. To repair a table in a file you already have, copy it to a new table with this version. Do this before you use the table
  in DuckDB 1.0 or 1.2 again: if rows are added to such a table that 0.4.2 or earlier wrote, they can show wrong lists without an
  error. PintailDB and DuckDB 2.0.1 read it correctly ([#476](https://github.com/pintaildb/pintaildb/pull/476)).
- `ROLLBACK` now also undoes `ALTER SEQUENCE ... OWNED BY`. Before, the sequence kept the new owner, and dropping that table deleted
  the sequence too ([#476](https://github.com/pintaildb/pintaildb/pull/476)).
- `COMMENT ON COLUMN` works for a view in an attached database that isn't the current one. Since 0.3.0 it gave an error such as
  `Table with name t does not exist!` ([#476](https://github.com/pintaildb/pintaildb/pull/476)).

## 0.4.2

This release closes a security gap in `enable_external_access` and fixes three faults. Please update, above all if you run
pintaildb-server, or run SQL of people you don't trust with that setting off. The format of database files stays the same.

### Security

- **With `enable_external_access` off, queries could still read Excel and Avro files and the metadata of Iceberg tables.** `read_xlsx`,
  `read_avro`, `read_single_avro_file`, `avro_metadata`, the `iceberg_...` functions and `FROM 'file.xlsx'` or `FROM 'file.avro'` did not
  check the setting, nor `allowed_paths` and `allowed_directories`. All versions from 0.1.0 up to 0.4.1, 0.3.4 and 0.2.9 are affected.
  pintaildb-server is too, with its default settings: users who can log in could read every such file that the server process can
  read. Now these functions give the same Permission error as `read_csv`, also for files that the metadata of an Iceberg table names.
  A relative path or pattern in `allowed_paths` no longer reaches files that `file_search_path` finds in a folder that isn't allowed
  ([#445](https://github.com/pintaildb/pintaildb/pull/445)).

  **What to do:** update. **Until you can update:** let only people you trust run SQL or log in to the server, and run the program or
  server as a system user that can read only the files it needs. The setting `disabled_filesystems` is not enough.

### Fixes

- In the shell, Ctrl+C stops the query or dot command that is running, and the shell goes on. It ended the whole shell, and a
  database in memory with it. Commands are also saved to the history as they start, not only when the shell is left
  ([#346](https://github.com/pintaildb/pintaildb/pull/346)).
- With a low `memory_limit` and several threads, a query no longer ends with `Out of Memory` when another thread is faster to
  take the memory that cached blocks of a file made free ([#345](https://github.com/pintaildb/pintaildb/pull/345)).
- A database file of DuckDB 1.5 could be changed only once and was read-only after that ("This database can only be read"), if a view,
  macro, generated column, `DEFAULT` or `CHECK` in it casts to an `ENUM` with its values, such as `x::ENUM('a', 'b')`, or, in a file
  with storage version v1.5.0, to an array of fixed size, such as `x::FLOAT[3]`. No rows were lost: opening the file with this version
  repairs it ([#375](https://github.com/pintaildb/pintaildb/pull/375)).

## 0.4.1

This release fixes two faults that could give wrong rows or lose a change, so please update, above all if you use `ATTACH` or change
`INTERVAL` values. Both are older than 0.4.0. The format of database files stays the same.

### Fixes

- **A statement that reads a second database could return, store, change or delete the wrong rows, in versions up to 0.4.0
  (seen in 0.1.5, 0.2.8, 0.3.3 and 0.4.0).** It took a statement that reads an attached database besides the one it works on,
  and another connection of the same program that saved a change to one of them while the statement was starting. `SELECT`,
  `INSERT ... SELECT`, `CREATE TABLE ... AS`, `COPY ... TO`, `UPDATE`, `DELETE` and `MERGE` were all affected, also inside
  `BEGIN` and `COMMIT`; after a `DELETE`, a lookup by a key could end with an internal error. Statements that use a single
  database aren't affected. An `INSERT` into a temporary table that reads an attached database counts as two databases. Now a
  statement reads each of the other databases as it was at one moment, however much is saved meanwhile.

  **What to check:** every table that such a statement filled or changed, and every file it wrote with `COPY`, while another
  connection wrote to one of the databases. Compare them with their source, or make them again. Rows that were deleted by
  mistake can only be found by comparing with a backup or the source. **Until you can update,** don't let other connections
  write while a statement reads several databases. Or copy the other table first, as a statement of its own, and query the
  copy: `CREATE TEMP TABLE x AS SELECT * FROM other.d`. All tables in that `SELECT` have to be in one database, also those
  behind a view, so make one new temporary table for each database. `INSERT INTO` a temporary table that exists already isn't
  safe ([#328](https://github.com/pintaildb/pintaildb/pull/328)).

  Two things change with this fix:
  - An explicit `CHECKPOINT` of a database fails if another connection's query still reads that database beside a second one
    and an `UPDATE` was committed there since the query began, as it did before beside an open transaction. Run it again
    later, or use `FORCE CHECKPOINT`, which waits. Automatic checkpoints are left to a later commit then.
  - In rare nested statements, such as a query that a callback or a function runs inside another one, waiting for a busy
    database ends after about 10 seconds with an error; the statement can then be run again.
- An `UPDATE` of an `INTERVAL`, also one in a `STRUCT`, to one that counts as equal, such as from `1 month` to `30 days`, is no longer lost
  when the database is saved. The old value could be back after the file was opened again (seen in 0.2.2, 0.2.8, 0.3.3 and 0.4.0). If you
  changed intervals in this way, look at them after updating PintailDB, and run the `UPDATE` again where the old value is back
  ([#333](https://github.com/pintaildb/pintaildb/pull/333)).

### Changes that may need attention

- In the shell, `help`, `exit` and `quit` need the dot again: `.help`, `.exit`, `.quit`. In 0.4.0 they also worked without it
  ([#324](https://github.com/pintaildb/pintaildb/pull/324)).

## 0.4.0

**Highlights**

- **Aggregates on the GPU:** on Macs with Apple silicon, large aggregates over a table in a database file run on the GPU by default where that is faster, many with millions of groups too. Once a query has run a few times, a sum over 20 million rows by 5 million possible keys takes 34 instead of 88 ms with 8 threads on an Apple M1 Pro, and 102 instead of 743 ms with one.
- **More machine learning in SQL:** logistic regression with several classes, linear discriminant analysis, and models from XGBoost files, without Python.
- **Faster lists, structs and texts:** casts, slices, `CASE` and `list` work on whole columns and are often 3 to 40 times as fast.
- **Faster `GROUP BY`** over keys with many millions of values: often 1.5 to 7 times as fast with several threads. A few cases are slower; they stand under Performance.
- **PintailDB in the browser, a trial:** it compiles to WebAssembly and has a JavaScript API. It has been tried in Chromium only and has to be built from source.
- **The shell** shows what is in a table or file with `.summary`, and in which columns files differ with `.files`. It is also a Docker image now: `docker run --rm -it pintaildb/pintaildb-cli`. Tab completes the arguments of its commands and the columns of tables and files.

**Before you update**

- **Your database files work as before.** The format is the same as in 0.3 and 0.2, and those versions can open files that 0.4.0 has written, with one exception that 0.3.0 introduced: versions before 0.3.0 can't open files with saved `EXPORT_STATE` values, or, after a crash, open them without some of the rows (see the next point).
- **Open a file that wasn't closed cleanly, for example after a crash, with the version that wrote it, and close it there first.** If such a file has saved `EXPORT_STATE` values, 0.2.8 opens it without an error but leaves out tables and rows, and they are lost for good once 0.2.8 saves the file. This is so for files of 0.3 and 0.4.
- **Rust:** the crate `pintaildb-main` is now `pintaildb-database`. If you only use `pintaildb`, nothing changes. `pintaildb-main` 0.4.0 still works, passes everything on to the new crate and is its last version.
- **`DROP ... CASCADE` deletes more tables, with their rows.** `DROP TYPE a CASCADE` also deletes tables that use a type made of `a`, in other schemas too, and also after the file was opened again. `DROP MACRO ... CASCADE` deletes the tables whose `DEFAULT` or `CHECK` uses the macro. Without `CASCADE`, both are refused.
- **The `BEARER_TOKEN` of an `http` secret is sent now.** Earlier versions accepted it but ignored it. Without a `SCOPE`, it goes to every web address that you read: give the secret a `SCOPE` for the server that the token is for.
- **A redirect to `//name/path` goes to the server `name`.** Earlier versions took it for a path of the first server.
- **A `DEFAULT` can't contain a query any more,** such as `DEFAULT ((SELECT 1))`. Files that have one still open; `ALTER TABLE t ALTER c DROP DEFAULT` removes it.
- **`CREATE INDEX` refuses keys that depend on the day or the time zone,** such as `age(t)`.
- **Window functions keep to `memory_limit` where `temp_directory` is `''`.** A query that went past the limit unnoticed can now end with an out-of-memory error. Set a `temp_directory` or raise `memory_limit`.
- **The GPU is used by default on Apple silicon.** `SET gpu = 'off'` turns it off.
- **Saved states of different aggregates can't be mixed any more** in `UNION ALL`, `CASE`, `COALESCE` and lists, where they gave wrong numbers. An index that does so in an older file has to be dropped before its table is written.

### Breaking changes

- The crate `pintaildb-main` is now `pintaildb-database`. Rust programs that depend on it directly use the new name in `Cargo.toml` and in `use` lines; the `pintaildb` crate is unchanged. `pintaildb-main` 0.4.0 still works and is its last version: it only passes everything on ([#259](https://github.com/pintaildb/pintaildb/pull/259)).

### Documentation

- Machine learning in the manual has a page for each algorithm, and pages for preparing inputs and for metrics ([#228](https://github.com/pintaildb/pintaildb/pull/228)).

### New features

- **PintailDB in the browser (a trial, tried in Chromium on a computer only):** the engine compiles to WebAssembly and has a
  JavaScript API that runs queries in a Web Worker, over CSV, Parquet and database files the page passes in. It is without
  the built-in extensions, TPC-H and TPC-DS, and has to be built from source; the manual's new page "Browser (WebAssembly)"
  says how
  ([#284](https://github.com/pintaildb/pintaildb/pull/284)).
- Tab in the shell completes the arguments of dot commands, the columns after `table.` and the columns of the
  files a query reads
  ([#312](https://github.com/pintaildb/pintaildb/pull/312)).
- The shell has two new commands: `.files PATTERN` shows in which columns the matching files differ, and
  `.summary TABLE|FILE` shows the type, share of NULLs, minimum and maximum of each column
  ([#311](https://github.com/pintaildb/pintaildb/pull/311)).
- **The shell as a Docker image:** releases publish `pintaildb/pintaildb-cli` beside the server's image, for linux/amd64 and
  linux/arm64: `docker run --rm -it pintaildb/pintaildb-cli`
  ([#274](https://github.com/pintaildb/pintaildb/pull/274)).
- **Models from XGBoost:** `import_model(content)` turns a file that XGBoost saved (JSON or UBJSON) into a model, and `predict`,
  `predict_class` and `predict_proba` use it, with no Python needed ([#232](https://github.com/pintaildb/pintaildb/pull/232)).
- **Linear discriminant analysis:** `lda(label, [a, b])` learns to tell classes apart whose inputs move together; `lda_predict` and
  `lda_proba` use the model, and `lda_transform` places a row along the directions that separate the classes ([#227](https://github.com/pintaildb/pintaildb/pull/227)).
- **Logistic regression with several classes:** with texts as labels, `logistic_regression(kind, [a, b])` learns how likely each of them
  is; `logistic_predict(model, [a, b])` gives the most likely one and `logistic_proba` a map with the probability of each. Whole numbers
  need a cast: `logistic_regression(grade::VARCHAR, [a, b])` ([#212](https://github.com/pintaildb/pintaildb/pull/212)).

### Fixes

- A saved view or macro with `lag(x, 2)` or `lead(x, 2)` keeps its result in files of a storage version before `v2.0.0`,
  which includes files made by DuckDB 1.x. After a save, it gave the offset, here `2`, instead of `NULL` for rows without a
  value; with a default as well, it ended with an error. Table data was never affected. Views damaged by earlier versions work
  again when the file is opened, except those that still say "No function matches ... 'lag(...)'": create these again
  ([#321](https://github.com/pintaildb/pintaildb/pull/321)).
- **An `IMPORT DATABASE` that fails leaves nothing behind.** The schemas, tables and rows made before the failure stayed, so that a
  second try failed on them. The import is one transaction now, also inside `BEGIN` and `COMMIT`
  ([#309](https://github.com/pintaildb/pintaildb/pull/309)).
- In the shell, `help`, `exit` and `quit` typed alone work without the dot, `.help` sent to a pipe or a file has no colour
  codes, a mistyped `.mode` suggests the closest one, and two typos in `--help` are fixed
  ([#296](https://github.com/pintaildb/pintaildb/pull/296)).
- The errors for Parquet files whose column types differ, and for a folder given as a table, now show a query to type. With file access
  restricted, errors no longer tell whether a local file is there
  ([#305](https://github.com/pintaildb/pintaildb/pull/305)).
- Error messages, warnings and the shell's `.about` text no longer link to DuckDB's website. `.about` now gives
  PintailDB's own address and no longer names a foundation
  ([#295](https://github.com/pintaildb/pintaildb/pull/295)).
- **The `BEARER_TOKEN` of an `http` secret is sent now,** as `Authorization: Bearer ...`. All versions from 0.1.0 on accepted it but
  ignored it. Requests that went without the token carry it after the update, to every `http://` and `https://` address if the secret
  has no `SCOPE`: give it one for the server that the token is for. An `Authorization` in `extra_http_headers` is sent in its place
  ([#307](https://github.com/pintaildb/pintaildb/pull/307)).
- A redirect to a relative address with a URL in its query, such as `/login?next=https://example.com/`, is followed. It was an error
  ([#307](https://github.com/pintaildb/pintaildb/pull/307)).
- A redirect to a relative address without a leading `/` is followed to the right folder where the requested URL has a `/` in its
  query
  ([#307](https://github.com/pintaildb/pintaildb/pull/307)).
- A redirect to a path of the same server works for a server whose URL has an IPv6 address. It was an error
  ([#307](https://github.com/pintaildb/pintaildb/pull/307)).
- A redirect to `//other.example/path` goes to that server, with the scheme of the request and without credentials. It was taken for a
  path of the first server, so a read of `//folder/file` that worked by accident can fail now
  ([#307](https://github.com/pintaildb/pintaildb/pull/307)).
- With `temp_directory` set to `''`, a window function that needs more than `memory_limit` now fails with an out-of-memory error. Queries that ran past the limit before may now fail; set a `temp_directory` or raise `memory_limit` ([#290](https://github.com/pintaildb/pintaildb/pull/290)).
- **A `DEFAULT` can't have a query in it any more,** such as `DEFAULT ((SELECT 1))`; `CREATE TABLE` and `ALTER TABLE` refuse it. After
  opening the file again, an `INSERT` could fail with such a default. Use a constant or a function such as `now()`, or give the value
  in the `INSERT`. Files that have one still open, and `ALTER TABLE t ALTER c DROP DEFAULT` removes it
  ([#289](https://github.com/pintaildb/pintaildb/pull/289)).
- A macro keeps the types of its parameters and of `RETURNS` when they are dropped. Before, every later commit or
  checkpoint of the database failed until the macro was dropped ([#289](https://github.com/pintaildb/pintaildb/pull/289)).
- A query whose file is replaced or written over while it reads it now says so and asks to run it again. For Parquet files the
  error was a confusing one such as `Unexpected PageType`, or the result mixed the old and the new file without an error. On a
  cluster, workers that found different versions of a file (Parquet, CSV or JSON) are noticed too ([#287](https://github.com/pintaildb/pintaildb/pull/287)).
- On a cluster, `EXPLAIN ANALYZE` and profiles show the rows, bytes and files of the parts that ran on workers, summed over all
  of them; they showed 0 rows. The JSON form keeps all parts of such a plan, below a new `FRAGMENT_GATHER`
  ([#271](https://github.com/pintaildb/pintaildb/pull/271)).
- `DROP TYPE a` is refused while another type is made of `a`, such as `b` as `STRUCT(x a)`. **`DROP TYPE a CASCADE` deletes `b` and
  the tables that use `b`, with their rows.** Tables stayed before if `a` was not an ENUM. CASCADE also deletes tables of other
  schemas that use the type, which stayed before. The file records these uses, so this also holds after it was opened again. For
  tables and types that an earlier version wrote, it may not say what they use: those stay
  ([#261](https://github.com/pintaildb/pintaildb/pull/261), [#310](https://github.com/pintaildb/pintaildb/pull/310)).
- Macros with parameter types can use an aggregate on a column, such as `CREATE MACRO total(x BIGINT) AS sum(x)`, instead of failing with a GROUP BY error ([#237](https://github.com/pintaildb/pintaildb/pull/237)).
- In lambdas, `x.f()` on the parameter `x` no longer uses a column or schema of that name, and window functions that read a lambda parameter are refused with a clear error ([#237](https://github.com/pintaildb/pintaildb/pull/237)).
- Scalar subqueries can read the alias of a GROUP BY expression, and GROUP BY ALL and USING KEY refuse the invalid cases they missed ([#237](https://github.com/pintaildb/pintaildb/pull/237)).
- JOIN USING and NATURAL JOIN work between tables of the same name in different schemas ([#237](https://github.com/pintaildb/pintaildb/pull/237)).
- Filters and join conditions that call `nextval` or `random` run once for each row the query says, also where a join, a materialized CTE or a constant condition stands beside them ([#241](https://github.com/pintaildb/pintaildb/pull/241)).
- A cast in an aggregate, of a STRUCT field or in `UNNEST` no longer fails because of a value in a row that a join or a filter leaves out ([#241](https://github.com/pintaildb/pintaildb/pull/241)).
- A correlated subquery sees the `-0.0` or NaN of its outer row, not an equal value of the inner table. The first rows of each
  partition and filters no longer take `-0.0` for `0.0`, or one NaN for one of the other sign, and files keep the sign of a column
  of NaNs. Known case: if the outer table has both `-0.0` and `0.0`, they still share one result, so
  `SELECT k, (SELECT signbit(o.k) FROM i WHERE i.k = o.k AND i.j = o.j) FROM o` can say `true` for both
  ([#241](https://github.com/pintaildb/pintaildb/pull/241)).
- `IS NULL` of a calculation on values that are not NULL, and `NULL BETWEEN` two calculations, no longer fail when the calculation overflows ([#241](https://github.com/pintaildb/pintaildb/pull/241)).
- Filters on a date above a window partitioned by a part of it no longer lose the rows with infinite dates ([#241](https://github.com/pintaildb/pintaildb/pull/241)).
- A filter on a cast to a UNION no longer turns an outer join into an inner one, which lost the rows without a match ([#241](https://github.com/pintaildb/pintaildb/pull/241)).
- `arg_min(v, k, n)` and `arg_max(v, k, n)` skip rows whose value is NULL, and `bitstring_agg(x)` with GROUP BY gives all groups strings over the same range ([#241](https://github.com/pintaildb/pintaildb/pull/241)).
- `invoke` computes an argument such as `nextval('s')` or `random()` once, and comparisons whose answer is known in advance still run such calls ([#241](https://github.com/pintaildb/pintaildb/pull/241)).
- Correlated subqueries and LATERAL joins on a VARIANT column see the value of each row, also where another row has an equal value of another type ([#241](https://github.com/pintaildb/pintaildb/pull/241)).
- `count(s.*)` of a STRUCT column counts the rows where it is NULL behind an outer join too ([#245](https://github.com/pintaildb/pintaildb/pull/245)).
- A CTE or table macro used inside a recursive CTE can define a CTE of the same name, and is read in its place ([#245](https://github.com/pintaildb/pintaildb/pull/245)).
- `UNION ALL`, `CASE`, `COALESCE` and lists refuse to mix saved states of different aggregates, decimal scales, collations or orders, where they gave wrong numbers; an index that does so in an older file has to be dropped before its table is written ([#245](https://github.com/pintaildb/pintaildb/pull/245)).
- `count(t.*)` over an outer or positional join counts the rows of a subquery, VALUES list, CTE or table function whose columns are all NULL too, and a window over groups counts `count(s.*)` of a STRUCT column by its rows ([#245](https://github.com/pintaildb/pintaildb/pull/245)).
- Parameters of macros can be used in NEAREST joins, PIVOT and MATCH_RECOGNIZE ([#237](https://github.com/pintaildb/pintaildb/pull/237)).
- ORDER BY of UNION, INTERSECT and EXCEPT sorts by the right column where the select lists have a star or an UNNEST of a struct before it ([#237](https://github.com/pintaildb/pintaildb/pull/237)).
- `COLUMNS` over `t.*` selects only columns of `t`, and a column alias that is also the name of a later column no longer makes both unreadable ([#237](https://github.com/pintaildb/pintaildb/pull/237)).
- UNNEST works over aggregates in correlated subqueries ([#237](https://github.com/pintaildb/pintaildb/pull/237)).
- Joins, `IN` and `EXISTS` over UNION values no longer match two values whose member is NULL ([#235](https://github.com/pintaildb/pintaildb/pull/235)).
- Deeply nested CTEs, subqueries and parenthesized joins no longer take exponential time to parse ([#239](https://github.com/pintaildb/pintaildb/pull/239)).
- `date_trunc`, `date_diff` and filters on `date_sub` are right around changes of the clocks, at the ends of months and in zones with half hours, and `TRY_CAST` of a TIMESTAMP WITH TIME ZONE gives NULL where the calendar has no such date ([#242](https://github.com/pintaildb/pintaildb/pull/242)).
- `least` and `greatest` of TIME WITH TIME ZONE compare the times at UTC, time zone offsets over 23:59 are refused, casts of BIGNUM to DOUBLE give the nearest value, and the smallest HUGEINT no longer passes for a DECIMAL ([#242](https://github.com/pintaildb/pintaildb/pull/242)).
- `fill` past the last known values gives exact results for large integers, and NULL where they do not fit the type ([#242](https://github.com/pintaildb/pintaildb/pull/242)).
- Casts of a DECIMAL to a smaller scale, such as DECIMAL(38, 10) to DECIMAL(38, 0), no longer refuse some large values that fit ([#242](https://github.com/pintaildb/pintaildb/pull/242)).
- INSERT, UPDATE and DELETE in a WITH clause can read the CTEs before them ([#239](https://github.com/pintaildb/pintaildb/pull/239)).
- `to_json` and JSON files write a DECIMAL such as `0.5::DECIMAL(18,18)` with its leading zero ([#239](https://github.com/pintaildb/pintaildb/pull/239)).
- `read_csv` accepts a JSON array for `names` ([#239](https://github.com/pintaildb/pintaildb/pull/239)).
- `json_execute_serialized_sql` refuses ORDER BY, PIVOT and UNPIVOT clauses with missing parts instead of failing with an internal error ([#239](https://github.com/pintaildb/pintaildb/pull/239)).
- `max_execution_time` and interrupts end a MATCH_RECOGNIZE that searches for long ([#239](https://github.com/pintaildb/pintaildb/pull/239)).
- A filter or join over `ORDER BY ... LIMIT` or `DISTINCT ON` in a subquery no longer fails with "value is out of range for the destination type" ([#234](https://github.com/pintaildb/pintaildb/pull/234)).
- Parquet files whose statistics count NULLs in a column that can't have any, or with a VARIANT that lacks its keys, are refused instead of read with missing rows or as `NULL` ([#243](https://github.com/pintaildb/pintaildb/pull/243)).
- CSV files with mixed line ends, comments or empty lines no longer lose the first character of a line or a row, or get an extra empty row ([#243](https://github.com/pintaildb/pintaildb/pull/243)).
- Parquet files written with delta encoding can be read back when INTEGER values are far apart, and `max`, NaNs, lists read with `schema` and partitions by TIMESTAMP or TIME give the right values ([#243](https://github.com/pintaildb/pintaildb/pull/243)).
- A COPY to thousands of partitions no longer fails with "Too many open files" ([#243](https://github.com/pintaildb/pintaildb/pull/243)).
- `read_text` reads files of the system such as `/proc/self/status`, which came back empty ([#243](https://github.com/pintaildb/pintaildb/pull/243)).
- Parquet files whose footer says that they have no rows, though their row groups have some, give all rows also for lists, structs and maps ([#243](https://github.com/pintaildb/pintaildb/pull/243)).
- In the notebook, Explain analyze, export, and a chart or filter of the whole result no longer run a statement again
  when it writes after `WITH`, such as `WITH c AS (...) INSERT ...`: each repeated the write ([#225](https://github.com/pintaildb/pintaildb/pull/225)).
- Generated columns read the right columns after an earlier column is dropped. Until the file was opened again, INSERT failed with an internal error or checked another column: it could refuse good rows and store rows from which the generated column can't be computed. If reading the generated column fails, correct or delete such rows by their other columns. UPDATE refuses such values now, and generated columns match a GROUP BY of their expression ([#238](https://github.com/pintaildb/pintaildb/pull/238)).
- A database with an index whose key uses a temporary macro, or one of another database, can be written again after it is reopened; only the table of the index waits until the macro is there ([#244](https://github.com/pintaildb/pintaildb/pull/244)).
- Damaged database files give an error that names the damage in more cases, instead of an internal error, a wrong `NULL` or gigabytes of memory, and a committed change in the write-ahead log that can't be read is no longer dropped silently ([#244](https://github.com/pintaildb/pintaildb/pull/244)).
- In a transaction that adds a PRIMARY KEY to a table it wrote to, `ORDER BY` and `rank()` give the right order, and a foreign key on that table works ([#244](https://github.com/pintaildb/pintaildb/pull/244)).
- CREATE INDEX refuses keys that depend on the day or the time zone, such as `age(t)` or `to_json` of a list of TIMESTAMPTZ ([#244](https://github.com/pintaildb/pintaildb/pull/244)).
- ALTER TABLE ... ALTER ... TYPE looks up types and macros in the schema of the table first, so it no longer depends on the current schema ([#238](https://github.com/pintaildb/pintaildb/pull/238)).
- Views on a query with an ORDER BY or LIMIT around another one keep both in their text, and COMMENT reads the escapes of `E'...'` strings ([#238](https://github.com/pintaildb/pintaildb/pull/238)).
- Fields can be added to structs that contain a struct without fields, and a struct is refused as the default of a new list or map field ([#238](https://github.com/pintaildb/pintaildb/pull/238)).
- Built-in types and the tables of foreign keys can be named with their database, as in `d.main.integer` and `REFERENCES d.parent(i)` ([#238](https://github.com/pintaildb/pintaildb/pull/238)).
- With `show_behavior = 'setting'`, `SHOW main.t` no longer describes a table ([#238](https://github.com/pintaildb/pintaildb/pull/238)).
- A macro that a DEFAULT or CHECK of a table uses can no longer be dropped or replaced, which broke inserts once the database was opened again. `DROP MACRO ... CASCADE` drops the tables that use the macro, with their rows, but no longer those that only call another function of the same name ([#238](https://github.com/pintaildb/pintaildb/pull/238)).
- Server: a query's turn is given back before its client has the result or the error, so with `queue_timeout_ms = 0` the client's next
  query is no longer refused because of the one that just ended ([#264](https://github.com/pintaildb/pintaildb/pull/264)).
- Queries that join about 75 or more tables on one key no longer take seconds to minutes to plan, twice as long with each further
  table ([#267](https://github.com/pintaildb/pintaildb/pull/267)).
- What `read_json` finds more than 200 levels deep has the type `JSON`, as in 0.3.1 and 0.2.6. A view, or an INSERT into a
  nested column, that expects a nested type there sees `JSON` ([#268](https://github.com/pintaildb/pintaildb/pull/268),
  [#304](https://github.com/pintaildb/pintaildb/pull/304)).

### Performance

- Short statements take less time, as settings are now found in a table of their names instead of by going through all of them for
  each one: a one-row `INSERT` into a database file about 10%, measured on Linux with the file on an SSD
  ([#302](https://github.com/pintaildb/pintaildb/pull/302)).
- Parsing takes about 30% less memory, which shows for statements with many values, such as a long list or a large `INSERT ... VALUES` ([#278](https://github.com/pintaildb/pintaildb/pull/278)).
- On a cluster, a `GROUP BY` of texts that the Parquet scan adds up by itself is no longer sent to workers when one machine is
  fast enough: the planner expected about 10 s for a query that takes 0.8 s ([#265](https://github.com/pintaildb/pintaildb/pull/265)).
- A cluster takes fewer workers for a query where fewer are fast enough: the planner expected most queries to take longer than
  they do now ([#279](https://github.com/pintaildb/pintaildb/pull/279)).
- `GROUP BY` over a large key range where a filter leaves few rows no longer takes up to ten times as long in some
  runs as in others ([#248](https://github.com/pintaildb/pintaildb/pull/248)).
- `GROUP BY` over keys that can have many millions of values is often 1.5 to 7 times as fast with several threads, and often
  takes less than half the memory. A few cases are slower with 8 or more threads or take more memory: 5M
  texts, nearly every one different, took 111 instead of 92 ms and 1.1 instead of 0.8 GB with 8 threads on an Apple M1 Pro
  ([#281](https://github.com/pintaildb/pintaildb/pull/281)).
- On Macs with Apple silicon, `gpu = 'auto'` chooses better between CPU and GPU for `GROUP BY` with many groups: it goes by how
  many groups the table's statistics let it expect. Such queries over 20M rows often take about half the time
  ([#308](https://github.com/pintaildb/pintaildb/pull/308)).
- On Macs with Apple silicon, large aggregates over a table in a database file now run on the GPU by default where that is
  faster: a sum by month over 30 million rows takes 8 instead of 61 ms once it has run a few times. `SET gpu = 'off'` turns
  it off ([#246](https://github.com/pintaildb/pintaildb/pull/246)).
- `list` without `GROUP BY` runs on all threads and copies its values in blocks: up to 3 times as fast on one
  thread and mostly 2 to 7 times on 8 ([#231](https://github.com/pintaildb/pintaildb/pull/231)).
- `CASE`, `if` and `coalesce` that give texts no longer copy them, and are mostly 2 to 4 times as fast on one thread
  ([#226](https://github.com/pintaildb/pintaildb/pull/226)).
- `CASE`, `if` and `coalesce` that give structs, lists, arrays or maps no longer copy them one value at a time, and are 3 to
  14 times as fast on one thread ([#224](https://github.com/pintaildb/pintaildb/pull/224)).
- Casts from one struct type to another, such as `STRUCT(a INTEGER)` to `STRUCT(a BIGINT)`, also inside lists and arrays, work
  on whole columns and are mostly 30 to 60 times as fast on one thread ([#223](https://github.com/pintaildb/pintaildb/pull/223)).
- Casts from a list to an array, such as `[a, b]::BIGINT[2]`, and between arrays of different element types work on whole
  columns and are mostly 10 to 40 times as fast on one thread ([#222](https://github.com/pintaildb/pintaildb/pull/222)).
- Slices such as `x[1:3]`, `list_slice` and `array_slice` no longer copy every element of the list: over lists of ten numbers
  they are about 10 times as fast, over longer lists more. Slices of texts are 8 to 10 times as fast
  ([#217](https://github.com/pintaildb/pintaildb/pull/217)).
- Casts from one list type to another, such as `BIGINT[]` to `DOUBLE[]` or `VARCHAR[]` to `INTEGER[]`, are 13 to 140 times as
  fast on one thread ([#220](https://github.com/pintaildb/pintaildb/pull/220)).
- `list` and `array_agg` of structs, lists, maps and unions are mostly 3 to 10 times faster, with and without GROUP BY, and of
  arrays about 1.8 times ([#219](https://github.com/pintaildb/pintaildb/pull/219)).
- Large joins that write to disk stay closer to `memory_limit`: threads wait for memory before they read a part of the join
  back, and give it back to the system afterwards ([#221](https://github.com/pintaildb/pintaildb/pull/221)).
- **Joining every row with one large value:** a query such as `FROM houses, models`, where the model is large (a random forest, say),
  no longer copies it for every 2048 rows ([#230](https://github.com/pintaildb/pintaildb/pull/230)).

## 0.3.7

This release fixes two faults that can lose data or hide rows, so please update soon. The format of database files stays the same.

### Fixes

- A checkpoint no longer writes over metadata of a table that is still needed. After updates, appends and checkpoints over time,
  one column of a row group could not be read any more, which mostly showed in tables with wide `STRUCT` columns. Seen in
  0.2.10, 0.3.6 and 0.4.3. A file in which this was about to happen is put right by the next checkpoint that writes to it; what
  was already written over does not come back, but the other columns and rows of such a table can still be read and copied to a
  new one. Until you can update, `SET experimental_metadata_reuse = false` before each save avoids it
  ([#528](https://github.com/pintaildb/pintaildb/pull/528)).
- Queries no longer miss rows that a `MERGE` added. After a `MERGE` that only added rows, filters, `min`, `max`, `UPDATE` and
  `DELETE` could skip the new rows. In a table without a key, the same `MERGE` run again could add the same rows a second time,
  if its `ON` or its source also limits the key, as in `ON t.k = s.k AND t.k >= 20`. All versions tried since 0.2.2 have this.
  `SELECT k, count(*) FROM t GROUP BY k HAVING count(*) > 1` finds rows that are there twice
  ([#513](https://github.com/pintaildb/pintaildb/pull/513)).

## 0.3.6

This release is for people who share database files with older versions of DuckDB, and fixes two smaller faults. The format of database
files stays the same.

### Fixes

- **Files that you share with DuckDB 1.0 to 1.5 can be used there again after PintailDB changed them.** This is about files with
  a storage version before `v2.0.0` that have views, or a cast in a view, macro, index, generated column, `DEFAULT` or `CHECK`.
  DuckDB refused the file or its views, and comments on the columns of views could get lost or appear on another column. Your
  rows were not affected. **What to do:** open the file with this version, query each view once (not between `BEGIN` and
  `COMMIT`), make any change, and save it with `CHECKPOINT`. Comments that got lost don't come back
  ([#477](https://github.com/pintaildb/pintaildb/pull/477)).
- DuckDB 1.0 and 1.2 can read large tables with list, array or map columns that PintailDB writes to files of storage versions 1.0
  and 1.2. They stopped with `Could not find node in column segment tree!` if the table had more than 122,880 rows. No rows were
  lost. To repair a table in a file you already have, copy it to a new table with this version. Do this before you use the table
  in DuckDB 1.0 or 1.2 again: if rows are added to such a table that 0.3.5 or earlier wrote, they can show wrong lists without an
  error. PintailDB and DuckDB 2.0.1 read it correctly ([#477](https://github.com/pintaildb/pintaildb/pull/477)).
- `ROLLBACK` now also undoes `ALTER SEQUENCE ... OWNED BY`. Before, the sequence kept the new owner, and dropping that table deleted
  the sequence too ([#477](https://github.com/pintaildb/pintaildb/pull/477)).
- `COMMENT ON COLUMN` works for a view in an attached database that isn't the current one. Since 0.3.0 it gave an error such as
  `Table with name t does not exist!` ([#477](https://github.com/pintaildb/pintaildb/pull/477)).

## 0.3.5

This release closes a security gap in `enable_external_access` and fixes two faults. Please update, above all if you run
pintaildb-server, or run SQL of people you don't trust with that setting off. The format of database files stays the same.

### Security

- **With `enable_external_access` off, queries could still read Excel and Avro files and the metadata of Iceberg tables.** `read_xlsx`,
  `read_avro`, `read_single_avro_file`, `avro_metadata`, the `iceberg_...` functions and `FROM 'file.xlsx'` or `FROM 'file.avro'` did not
  check the setting, nor `allowed_paths` and `allowed_directories`. All versions from 0.1.0 up to 0.4.1, 0.3.4 and 0.2.9 are affected.
  pintaildb-server is too, with its default settings: users who can log in could read every such file that the server process can
  read. Now these functions give the same Permission error as `read_csv`, also for files that the metadata of an Iceberg table names.
  A relative path or pattern in `allowed_paths` no longer reaches files that `file_search_path` finds in a folder that isn't allowed
  ([#445](https://github.com/pintaildb/pintaildb/pull/445)).

  **What to do:** update. **Until you can update:** let only people you trust run SQL or log in to the server, and run the program or
  server as a system user that can read only the files it needs. The setting `disabled_filesystems` is not enough.

### Fixes

- With a low `memory_limit` and several threads, a query no longer ends with `Out of Memory` when another thread is faster to
  take the memory that cached blocks of a file made free ([#345](https://github.com/pintaildb/pintaildb/pull/345)).
- A database file of DuckDB 1.5 could be changed only once and was read-only after that ("This database can only be read"), if a view,
  macro, generated column, `DEFAULT` or `CHECK` in it casts to an `ENUM` with its values, such as `x::ENUM('a', 'b')`, or, in a file
  with storage version v1.5.0, to an array of fixed size, such as `x::FLOAT[3]`. No rows were lost: opening the file with this version
  repairs it ([#375](https://github.com/pintaildb/pintaildb/pull/375)).

## 0.3.4

This release fixes faults that could give wrong rows or lose changes, so please update, above all if you use `ATTACH` or change
`INTERVAL` values. The format of database files stays the same.

### Fixes

- **A statement that reads a second database could return, store, change or delete the wrong rows, in versions up to 0.3.3
  (seen in 0.1.5, 0.2.8, 0.3.3 and 0.4.0).** It took a statement that reads an attached database besides the one it works on,
  and another connection of the same program that saved a change to one of them while the statement was starting. `SELECT`,
  `INSERT ... SELECT`, `CREATE TABLE ... AS`, `COPY ... TO`, `UPDATE`, `DELETE` and `MERGE` were all affected, also inside
  `BEGIN` and `COMMIT`; after a `DELETE`, a lookup by a key could end with an internal error. Statements that use a single
  database aren't affected. An `INSERT` into a temporary table that reads an attached database counts as two databases. Now a
  statement reads each of the other databases as it was at one moment, however much is saved meanwhile.

  **What to check:** every table that such a statement filled or changed, and every file it wrote with `COPY`, while another
  connection wrote to one of the databases. Compare them with their source, or make them again. Rows that were deleted by
  mistake can only be found by comparing with a backup or the source. **Until you can update,** don't let other connections
  write while a statement reads several databases. Or copy the other table first, as a statement of its own, and query the
  copy: `CREATE TEMP TABLE x AS SELECT * FROM other.d`. All tables in that `SELECT` have to be in one database, also those
  behind a view, so make one new temporary table for each database. `INSERT INTO` a temporary table that exists already isn't
  safe ([#328](https://github.com/pintaildb/pintaildb/pull/328)).

  Two things change with this fix:
  - An explicit `CHECKPOINT` of a database fails if another connection's query still reads that database beside a second one
    and an `UPDATE` was committed there since the query began, as it did before beside an open transaction. Run it again
    later, or use `FORCE CHECKPOINT`, which waits. Automatic checkpoints are left to a later commit then.
  - In rare nested statements, such as a query that a callback or a function runs inside another one, waiting for a busy
    database ends after about 10 seconds with an error; the statement can then be run again.
- An `UPDATE` of an `INTERVAL`, also one in a `STRUCT`, to one that counts as equal, such as from `1 month` to `30 days`, is no longer lost
  when the database is saved. The old value could be back after the file was opened again (seen in 0.2.2, 0.2.8, 0.3.3 and 0.4.0). If you
  changed intervals in this way, look at them after updating PintailDB, and run the `UPDATE` again where the old value is back
  ([#333](https://github.com/pintaildb/pintaildb/pull/333)).
- A saved view or macro with `lag(x, 2)` or `lead(x, 2)` keeps its result in files of a storage version before `v2.0.0`,
  which includes files made by DuckDB 1.x. After a save, it gave the offset, here `2`, instead of `NULL` for rows without a
  value; with a default as well, it ended with an error. Table data was never affected. Views damaged by earlier versions work
  again when the file is opened, except those that still say "No function matches ... 'lag(...)'": create these again with
  `CREATE OR REPLACE` and the text you first wrote, not the one the database shows, which has wrong arguments
  ([#321](https://github.com/pintaildb/pintaildb/pull/321)).
- **Generated columns read the wrong column after an earlier column was dropped,** until the file was opened again. `INSERT` failed
  with an internal error or checked another column, so it could refuse good rows and store rows from which the generated column
  can't be computed. **What to check:** if reading the generated column fails, correct or delete such rows by their other columns
  ([#238](https://github.com/pintaildb/pintaildb/pull/238)).
- **A committed change in the write-ahead log that can't be read is no longer dropped silently.** Opening the file ends with an error
  now, and leaves the file and its log as they are. A log that a crash cut off opens as before
  ([#244](https://github.com/pintaildb/pintaildb/pull/244)).

## 0.3.3

This release fixes a problem that could save a part of a failed transaction, so please update. The format of database files stays the
same.

### Changes that may need attention

- **A `COMMIT` that failed with `Out of Memory` could save a part of its transaction, in versions up to 0.3.2 (seen in 0.2.2,
  0.2.6, 0.3.0 and 0.3.1).** It took a transaction that inserted into several tables, one of them with a `PRIMARY KEY`, `UNIQUE`,
  `FOREIGN KEY` or index and not read into memory yet, and no memory left at the `COMMIT`. The tables before that one kept their
  new rows: others saw them, and the next commit saved them. Now such a `COMMIT` changes nothing.

  **What to check:** if you had this error at a `COMMIT`, see whether some of its tables have the transaction's rows and others
  don't. Delete these rows, or insert the missing ones. If you ran the transaction again, look for rows that are there twice.
  **Until you can update,** check the same right after such an error ([#291](https://github.com/pintaildb/pintaildb/pull/291)).

### Documentation

- The website has its blog again, with a complete machine learning tutorial: from a raw table to a list of customers to call, all in SQL
  ([#236](https://github.com/pintaildb/pintaildb/pull/236)).
- Two step-by-step guides to distributed queries in the manual: a server with workers on your own machines, and the same with Docker
  ([#280](https://github.com/pintaildb/pintaildb/pull/280)).

## 0.3.2

This release fixes one security problem. Please update if you read files over the network with tokens, keys or headers of your own.
The format of database files stays the same.

### Security

- **Credentials are no longer sent to another server after a redirect.** When a server answered a request with a redirect to
  another server, PintailDB repeated the request there with everything it carried. All versions from 0.1.0 up to 0.3.1 and
  0.2.6 are affected
  ([#292](https://github.com/pintaildb/pintaildb/pull/292)). The other server could receive:
  - the headers of `extra_http_headers` and of `http` secrets,
  - access tokens for Google Cloud Storage and Azure, and the token of an AWS single sign-on,
  - the client secret of an Azure service principal,
  - the tokens used to get credentials: `IDENTITY_HEADER` of an Azure managed identity, `AWS_CONTAINER_AUTHORIZATION_TOKEN`, and
    the web identity token of an AWS role,
  - the encryption key of S3 files that are encrypted with a key of your own (SSE-C),
  - the data of a file being written.

  If the first address or the one it redirects to was `http://`, without encryption, others on the network could read this too.

  Secret access keys of S3 and account keys of Azure were not sent, only signatures made with them, and the session token of
  temporary S3 keys, which is of no use without the secret key.

  Since 0.1.4, a server's own credentials are affected in the same way, for the folders it grants with `[[remote_files]]` and
  for its databases on object storage: the `bearer_token` of `[gcs]`, and the access tokens and `client_secret` of `[azure]`.

  Now a read goes on at the other server without any of these, and a request that sends data is refused.

  **What to do:** update. If you read files with such headers or tokens from a server that redirects to one you don't trust, or
  if you can't tell, replace these tokens, client secrets and headers. Reads from Amazon S3, Google Cloud Storage and Azure
  themselves were at risk only if the store redirected to a server of someone else. We know of no case where that happened.

  **What may stop working:**
  - A server that redirects to another one which needs the same token or header now answers 401 or 403. The error names that
    server: use its URL, and give it a secret of its own. This includes an `http://` URL that leads to `https://`: use the
    `https://` URL.
  - A `User-Agent` set in `extra_http_headers` isn't sent on either. If you use the other server's own URL, it is sent there, as a
    second header after PintailDB's own `User-Agent`, as before.
  - A store other than AWS that redirects signed requests to another server now gives an error. Set the server it names as the
    `ENDPOINT` of the secret.
  - Public files that are redirected, such as downloads of a release page, are read as before.

## 0.3.1

This release has only fixes. Most of them are about lost or wrongly deleted data, so please update. The format of database files
stays the same.

### Changes that may need attention

- **After a `COMMIT` that failed with `Out of Memory`, later changes could be lost in a crash, in 0.2.5 and 0.3.0, and probably in
  earlier versions.** It took a transaction that created an index or updated a table with a `STRUCT` column, together with other
  changes, and ran over `memory_limit` as it was committed. The error was shown, but the failed transaction was saved all the same,
  in part or whole. If the program then ended before a checkpoint, rows inserted later into the same tables could be missing, and
  deleted ones could be back.

  **Now the database closes at such an error, for all connections.** Open it again, or detach and attach it; a server has to be
  started again. It then has exactly what was confirmed.

  **What to check:** no query finds the damage. If you had this error, then changed the same tables and had a crash, compare them
  with a backup. **Until you can update,** run `CHECKPOINT` right after the error: nothing confirmed is lost then, but the failed
  transaction is saved too, so undo its changes yourself ([#277](https://github.com/pintaildb/pintaildb/pull/277)).

- **A `DELETE`, `UPDATE` or `TRUNCATE` of a table in an attached database could change another table instead, in all versions up to
  0.3.0,** without an error. If the attached database `b` has no table `t`, `DELETE FROM b.main.t` emptied the table `t` of the
  default database. `UPDATE` and `TRUNCATE` did the same, and reading `b.main.t` gave the rows of the wrong table. All of these are
  errors now ([#252](https://github.com/pintaildb/pintaildb/pull/252)).

  **What to check:** tables of your default database, if such a statement named a table that the attached database doesn't have.
  Lost rows can only come back from a backup or their source. **Until you can update,** make sure that the table is there first.

- **A `MERGE` into a table of an attached database was not saved, in all versions up to 0.3.0.** After `ATTACH 'b.db' AS b`, the
  result of `MERGE INTO b.t ...` looked right, but was gone when the file was opened again. It was saved only if the session read or
  changed `b` afterwards, and then also after a `ROLLBACK`. A database attached with `READ_ONLY` didn't refuse the `MERGE`.

  The same is true, in 0.2.5 and 0.3.0, and probably in earlier versions, for:
  - `CREATE TRIGGER` and `DROP TRIGGER` on a table of an attached database;
  - `nextval` of a sequence of an attached database in a transaction: the next session got the same numbers again.

  **What to check:** the tables that such a `MERGE` changed; run it again if its changes are missing. Look for numbers that a
  sequence gave twice. **Until you can update,** make the attached database the default one: `USE b; MERGE INTO t USING ...`
  ([#260](https://github.com/pintaildb/pintaildb/pull/260)).

- **After a trigger that runs a `MERGE`, or a view over `DESCRIBE`, nothing more was saved, in 0.2.5 and 0.3.0, and probably in
  earlier versions.** A database file can't hold these yet. Creating one gave an error, but it stayed in the session, and what
  the session wrote from then on never reached the file. It is refused now, and everything else is saved. **Until you can
  update,** remove it before the session ends, with `DROP TRIGGER` or `DROP VIEW`; then everything is saved
  ([#260](https://github.com/pintaildb/pintaildb/pull/260)).

- **`DROP TYPE ... CASCADE` could delete tables that don't use the type, with their rows, in all versions up to 0.3.0.** After
  `CREATE TABLE t(m ENUM('sad', 'ok'))` and `CREATE TYPE mood AS ENUM ('sad', 'ok')`, `DROP TYPE mood CASCADE` deleted `t`, only
  because its column has the same values. The same held for tables that use another type with the same values, or a type of the
  same name in another schema. Without `CASCADE`, the statement was refused and named the tables.

  Now only tables that use the type are deleted, also those that use it through another type made of it, and `CASCADE` deletes none
  that stayed before. Where a database file doesn't say which type a table uses, `DROP TYPE` is refused, with `CASCADE` too, and
  says what to drop first. After the file was opened again, `DROP TYPE` doesn't notice tables of other schemas that use the type, as
  before: the type goes, and the tables stay with their rows ([#261](https://github.com/pintaildb/pintaildb/pull/261)).

- **`DROP MACRO ... CASCADE` could delete tables that don't use the macro, with their rows, in all versions from 0.1.3 to 0.3.0.**
  It affected tables with a generated column that calls a built-in function, or a macro of another schema, with the name of the
  dropped macro. With a macro `s.lower`, `DROP MACRO s.lower CASCADE` deleted every table with a column such as
  `g VARCHAR AS (lower(i))` ([#240](https://github.com/pintaildb/pintaildb/pull/240)).

  **What to check for both:** whether tables are missing after such a statement. A deleted table can only come back from a backup
  or its source. **Until you can update,** leave out `CASCADE`: the statement then deletes nothing and names what is in the way.

- **An `INSERT`, `UPDATE`, `DELETE` or `COPY` inside `WITH` beside a `MERGE` did nothing, without an error, in all versions up to
  0.3.0.** In `WITH new AS (INSERT INTO log VALUES (1) RETURNING *) MERGE INTO t ...`, only the `MERGE` ran. Such changes were
  never made, so look for statements of this form and run their changes again. They also work beside `CREATE TABLE ... AS` now
  ([#233](https://github.com/pintaildb/pintaildb/pull/233)).

- **Three more faults could lose or change data, in 0.2.5 and 0.3.0, and probably in earlier versions** ([#244](https://github.com/pintaildb/pintaildb/pull/244)):
  - `COPY FROM DATABASE a TO b` was lost if the program was killed before the next checkpoint, and a `ROLLBACK` didn't undo it. Until
    you can update, run `CHECKPOINT b` right after the copy.
  - `ALTER TABLE ... TYPE ... USING` could give other values, or a database that didn't open, after a crash before the next
    checkpoint. It takes an expression that depends on the connection: a temporary macro or one of another database, a setting, or
    `random()`. Until you can update, run `CHECKPOINT` right after it.
  - A UNIQUE index could have duplicates: a transaction didn't notice an index that another one had created after it had started. To
    check a table, group it by the columns of the index and look for groups with more than one row.

- **JSON that is nested very deeply could end the whole program, in all versions up to 0.3.0.** On a server, one query could end
  the sessions of all clients. In our tests, a table made from `read_json` did so from about 600 levels on, and `read_json` alone from
  1,000. In the shell it took about 3,000 and 4,200 levels, and about 26,000 for `json_structure`. `json_transform`, `json_contains`,
  `json_each`, `json_tree` and `json_extract` with wildcards were affected too. Rows that had been committed were all there
  afterwards in our checks. What was running was lost, and `COPY ... TO` could leave a half-written file under its final name.

  Such JSON is read now. Above 100,000 levels, `json_structure`, `json_contains`, `json_each` and `json_tree` give an error, and so
  does `json_transform` for a structure of more than 3,000. `json_contains` and `json_each` took more before.

  **`read_json` now gives what is nested deeper than 200 levels as `JSON`,** also with a higher `maximum_depth`. Before, it
  became nested columns where the program didn't end. A query or saved view that reads a field below that depth now fails with
  `Cannot extract field`. Give the type with `columns = ...` to keep it. Tables that were made from such files keep their types.

  **Until you can update,** set `maximum_depth` for `read_json`, such as `maximum_depth = 20`. In the shell, that helped up to about
  60,000 levels; on a server it is probably less. The functions have no such setting.
  If you take JSON from people you don't know, refuse very deep documents before they reach the database.

  Known limit: a column type nested some hundred levels deep, given in SQL or made by `json_transform`, can still end a server. Don't
  run such statements from people you don't trust ([#268](https://github.com/pintaildb/pintaildb/pull/268)).

- **`VARIANT` values nested deeper than 1,000 levels were saved, but could not be read again, in all versions up to 0.3.0.** If
  the program ended before the next checkpoint, the database didn't open any more. After a checkpoint, the column could not be read,
  and later checkpoints could fail. The same held for Parquet files with such values. They were saved whole, and this version reads them.

  **If a database doesn't open because of this, keep its `.wal` file and open both with this version.** Without the `.wal` file the
  database opens in older versions too, but everything that was only in that file is missing ([#266](https://github.com/pintaildb/pintaildb/pull/266)).

- **A secret for one host or bucket was also used for others whose names start with the same text, in all versions up to 0.3.0.**
  Requests to `s3://bucket-other` or `https://host.other.example` were made with the credentials of `s3://bucket` or
  `https://host`. If you read from a host or bucket like that which isn't yours, change the credentials.

  **A secret for `https://host` no longer covers `https://host:8443` either.** If you use a port, put it in the scope:
  `SCOPE 'https://host:8443'`. Without it, the server gets no credentials and refuses the request.

  `pintaildb_secrets()` also showed the options that a secret is refreshed with, which can contain its key. It now shows
  `refresh_info` as `redacted` ([#243](https://github.com/pintaildb/pintaildb/pull/243)).

### Fixes

- `EXPLAIN ANALYZE` of a statement that writes is refused where that statement would be: in a database attached with `READ_ONLY`, and
  for a second database in one transaction ([#260](https://github.com/pintaildb/pintaildb/pull/260)).
- If a database can only be read because its write-ahead log has a damaged value, a write or `CHECKPOINT` now names the table and
  the reason. The manual says how to copy what can be read to a new database ([#276](https://github.com/pintaildb/pintaildb/pull/276)).

## 0.3.0

### Breaking changes

- `count_if` over rows that are all NULL gives NULL, as in DuckDB, not 0. Without any rows it gives NULL, as before; for a
  0 write `coalesce(count_if(x), 0)` ([#42](https://github.com/pintaildb/pintaildb/pull/42)).
- A query that went past `memory_limit` unnoticed can now end with an out-of-memory error: one with `median`, `string_agg`,
  `list` or an aggregate with ORDER BY where a single group, or the whole table without GROUP BY, does not fit, or with
  many threads at a limit of a few MB. Raise `memory_limit` or use fewer `threads` for it
  ([#42](https://github.com/pintaildb/pintaildb/pull/42)).
- `sum` and `avg` of FLOAT and DOUBLE give the same result on every run, whatever the order of the rows and the number of
  threads, also with GROUP BY and as window functions. Their last digits can differ from earlier versions: a sum that was
  931.2 can now be 931.1999999999999, or the other way round
  ([#70](https://github.com/pintaildb/pintaildb/pull/70)).
- `EXPORT_STATE` of `sum` and `avg` of FLOAT and DOUBLE keeps the whole sum, so that states combined later give what the
  aggregate gives over all rows. Such a state of `sum` is a STRUCT now, not a DOUBLE; it still casts to DOUBLE. States that
  earlier versions saved can still be read and combined, but earlier versions can't read the new ones, nor DuckDB those of
  `sum`: save `sum(x)` and `count(x)` for them instead. To have exact sums in tables that hold older states, create the
  tables again
  ([#74](https://github.com/pintaildb/pintaildb/pull/74)).
- A database file with saved `EXPORT_STATE` values can't be opened by earlier versions any more, not even its other tables, once
  this version has written to it: the states are now written as DuckDB writes them. If this version was not closed cleanly, an
  earlier one leaves out what came after such a state without an error, so don't open the file with it. Keep a copy of the
  file if you may go back, or save the finished results instead. Files without such values are not affected, and this version
  reads those of earlier ones
  ([#85](https://github.com/pintaildb/pintaildb/pull/85)).
- `EXPORT_STATE` of `min(x, n)`, `max(x, n)`, `arg_min(x, y, n)`, `arg_max(x, y, n)`, `sum` over BIGNUM and `geomean` is an
  error: such a state could be saved but not read again ([#85](https://github.com/pintaildb/pintaildb/pull/85)).
- `EXPORT_STATE` of `min` and `max` over texts with a collation, VARIANT, BIT and TIMETZ is a STRUCT now, of the value and the key
  it compares by. States of these that earlier versions saved can still be read, but combining them with new ones is an error.
  Compute saved states again if they are of `min` or `max` over a text with a collation, of `arg_min` or `arg_max` by one, or
  of an aggregate with ORDER BY one: they can hold the wrong value or the wrong order. Those of `arg_min` and `arg_max`, and of
  an aggregate of something other than the text it orders by, still combine with new ones without an error, and the result can
  then be wrong too
  ([#92](https://github.com/pintaildb/pintaildb/pull/92)).
- `bit_and`, `bit_or`, `bit_xor` and `list_bit_and`, `list_bit_or`, `list_bit_xor` take only integers and BIT, as in DuckDB. Over
  whole numbers in a DECIMAL they worked and are an error now: cast them, as in `bit_and(x::BIGINT)` or
  `list_bit_and(xs::BIGINT[])`. Over most other types they gave NULL, a wrong number or a cast error; for BOOLEAN there are
  `bool_and(x)` and `bool_or(x)`. Tables in existing database files work as before, with their CHECKs, defaults, indexes and
  generated columns. Views and macros that use such a type have to be created again with the cast, and exported databases with
  such definitions need it in their `schema.sql` before they are imported
  ([#126](https://github.com/pintaildb/pintaildb/pull/126)).
- A subquery that aggregates only fields of the outer query's columns makes the outer query an aggregate query, as in DuckDB, so some
  queries that ran before are errors now: with another column beside it that is not in `GROUP BY`, as in
  `SELECT x, (SELECT sum(m.a)) FROM t`, and in `WHERE`, `JOIN ON`, `GROUP BY`, `UPDATE SET`, another aggregate, or a `LATERAL` join
  over its left side alone. The same holds if only the `FILTER` or `ORDER BY` of the aggregate names a column of the outer query. For
  the values from before, use the field without the aggregate: `SELECT x, m.a FROM t`.
  A database file with such a view, macro or trigger opens, but using it is an error, and `IMPORT DATABASE` and `COPY FROM DATABASE`
  stop at such a view or macro: change it first, or in the `schema.sql` of the export. After the update,
  `SELECT view_name FROM pintaildb_views() WHERE NOT internal AND column_count IS NULL` lists the views that no longer work
  ([#151](https://github.com/pintaildb/pintaildb/pull/151)).
- `trim`, `ltrim` and `rtrim` without a second argument take only spaces off, as in DuckDB, and leave tabs and line breaks;
  for those write `trim(s, chr(9) || chr(10) || chr(13) || ' ')`. `reverse` of an ASCII text also swaps a carriage return
  and the line feed after it ([#154](https://github.com/pintaildb/pintaildb/pull/154)).
- `nextval` and `setval` of a sequence stored in a database that is open read-only are an error, as in DuckDB; `nextval` gave
  a number that was not saved, so the next session got it again. This holds in queries, views, macros and prepared
  statements, and for databases attached with `READ_ONLY`. To advance the sequence, open the database without read-only;
  `currval` and temporary sequences work as before
  ([#196](https://github.com/pintaildb/pintaildb/pull/196)).

### New features

- Experimental: on Apple silicon, `SET gpu = 'auto'` runs large aggregates over a table in a database file on the GPU
  where that is expected to be faster: TPC-H Q1 at scale 10 takes 24 instead of 105 ms. The default is `'off'`; on Linux
  and Windows, `'force'` tries a GPU that shares the processor's memory
  ([#2](https://github.com/pintaildb/pintaildb/pull/2)).
- **Workers:** `pintaildb-server worker` takes `--memory-limit`, `--temp-directory` and `--max-temp-directory-size`. Until now,
  each worker on a shared machine took up to 80 % of its memory, whatever the others used
  ([#54](https://github.com/pintaildb/pintaildb/pull/54)).
- **Workers:** the server plans with the memory limits that are set, its own and the smallest of its workers', and counts the
  time of spilling to disk. Until now it took every machine to have 16 GB for a query. `EXPLAIN` shows the limits and what it
  expects to spill ([#128](https://github.com/pintaildb/pintaildb/pull/128)).
- **Damaged files:** a database file that a crash during a checkpoint of version 0.2.0 or earlier left with a wrong checksum can be
  read again: `ATTACH 'shop.db' AS old (READ_ONLY, IGNORE_METADATA_CHECKSUMS)`, and then copied to a new file. The error of such
  a file names the option, and the manual has a page on it
  ([#65](https://github.com/pintaildb/pintaildb/pull/65)).
- **`lttb(x, y, n)`** reduces a series of points to at most `n` that keep the shape of its line, for charts of many rows:
  `SELECT unnest(lttb(ts, price, 500 ORDER BY ts)) FROM trades`. `x` is a number or a timestamp, `y` a number
  ([#96](https://github.com/pintaildb/pintaildb/pull/96)).
- **Linear models in SQL:** `linear_regression(y, [a, b])` and `ridge_regression(y, [a, b], alpha)` fit a model, one for each group
  with `GROUP BY`, and `linear_predict(model, [a, b])` uses it. A model is a value that a table can keep, and is the same on every
  run ([#133](https://github.com/pintaildb/pintaildb/pull/133)).
- **Metrics and data preparation in SQL:** `mse`, `rmse`, `mae`, `r2_score`, `accuracy`, `precision_score`, `recall_score`, `f1_score`,
  `log_loss` and `roc_auc` judge predictions; `ml_split`, `one_hot`, `fit_scaler` and `scale` prepare the inputs. Macros of your own
  with these names are still used first ([#153](https://github.com/pintaildb/pintaildb/pull/153)).
- **Naive Bayes in SQL:** `naive_bayes(label, [a, b])` learns to tell classes apart, one model for each group with `GROUP BY`.
  `naive_bayes_predict(model, [a, b])` gives the most likely class, and `naive_bayes_proba` the probability of each
  ([#164](https://github.com/pintaildb/pintaildb/pull/164)).
- **Logistic regression in SQL:** `logistic_regression(label, [a, b])` learns how likely a label is `TRUE`; `logistic_proba(model, [a, b])`
  gives the probability and `logistic_predict` the answer. A label is a `BOOLEAN`, or a number that is 0 or 1. The rows of a model can
  be more than fit in memory ([#177](https://github.com/pintaildb/pintaildb/pull/177),
  [#209](https://github.com/pintaildb/pintaildb/pull/209)).
- **Clusters in SQL:** `kmeans([a, b], 3)` finds three groups of rows that are close to each other, and `kmeans_predict(model, [a, b])` gives
  the group of a row ([#188](https://github.com/pintaildb/pintaildb/pull/188)).
- **Decision trees and random forests in SQL:** `decision_tree(label, [a, b])` and `random_forest(label, [a, b])` learn to tell classes
  apart, and with `_regression` in the name to predict a number. `random_forest_predict(model, [a, b])` gives the answer, and
  `random_forest_proba` the probability of each class
  ([#195](https://github.com/pintaildb/pintaildb/pull/195)).
- **Gradient boosting in SQL:** `gradient_boosting(label, [a, b])` and `gradient_boosting_regression(y, [a, b])` grow trees that each
  correct those before, often the best model for rows of a table. `gradient_boosting_predict(model, [a, b])` gives the answer, and
  `gradient_boosting_proba` the probability of each class
  ([#206](https://github.com/pintaildb/pintaildb/pull/206)).
- **Principal components in SQL:** `pca([a, b, c], 2)` finds the two directions in which the rows vary most, and
  `pca_transform(model, [a, b, c])` gives a row's place along them, to turn many inputs into a few
  ([#170](https://github.com/pintaildb/pintaildb/pull/170)).
- **Aggregates written in Rust** (`pintaildb::udf`) can run on all threads and count towards `memory_limit`: implement
  `order_independent` and `state_bytes` of `AggregateUdf`. Without them they work as before
  ([#109](https://github.com/pintaildb/pintaildb/pull/109)).
- The notebook has a new look: the inputs and tables on the right or, if you choose, in the sidebar, cells without boxes,
  a choice of four colours, a status bar that shows the database and whether a transaction is open, and on phones a bar
  with Run all. The page has a version of its own, shown in the status bar
  ([#184](https://github.com/pintaildb/pintaildb/pull/184)).

### Fixes

- `CREATE VIEW`, `ALTER TABLE … SET DEFAULT` and `PREPARE` can name a sequence of another attached database: only running them
  writes it. The error of a write to a database attached read-only names it as it is attached, not after its file
  ([#196](https://github.com/pintaildb/pintaildb/pull/196)).
- With a database open read-only, temporary tables, views, macros, types, sequences and indexes can be changed and dropped, as in
  DuckDB. Before, every `DROP`, `INSERT`, `UPDATE`, `DELETE`, `ALTER` and `COMMENT` was refused there, also for temporary ones.
  `DROP INDEX`, and `COMMENT ON` a macro, type, sequence or index, now also find a temporary one without `temp.` before its name
  ([#190](https://github.com/pintaildb/pintaildb/pull/190)).
- Large inserts inside `BEGIN … COMMIT` go to the database file as they run, instead of staying in memory until the commit: 20
  million rows take 63 MB at a `memory_limit` of 1 GB, where they took 2.6 GB. Tables with keys or indexes still need their
  rows in memory, and so do `ALTER TABLE`, `MERGE`, and `UPDATE` or `DELETE` with `RETURNING` later in the same transaction.
  Large inserts after an `ALTER TABLE` no longer stay in memory until the database is opened again
  ([#117](https://github.com/pintaildb/pintaildb/pull/117)).
- `CREATE TABLE … AS` inside `BEGIN … COMMIT`, and large inserts into a table made there, go to the database file as they run too:
  20 million rows take about 300 MB on 8 threads, where they took 3 GB. Until the commit, `rowid` of such a table is a large number, as
  in DuckDB, and after it the rows are numbered from 0 without gaps
  ([#135](https://github.com/pintaildb/pintaildb/pull/135)).
- A transaction that adds rows to a large table no longer reads the whole table into memory when it commits: one row added to
  6 million takes 13 MB and 0.02 s, where it took 1.7 GB and 0.9 s. A large `INSERT` into a table that a transaction made
  keeps to `memory_limit` right after the commit, not only once the database is opened again
  ([#81](https://github.com/pintaildb/pintaildb/pull/81)).
- A large `INSERT` or `COPY` into a table whose earlier rows no checkpoint has written to the file yet no longer keeps all its
  rows in memory: 6 million rows take 260 MB at a `memory_limit` of 200 MB, where they took 4.3 GB, and half the time
  ([#78](https://github.com/pintaildb/pintaildb/pull/78)).
- `CREATE TABLE AS` and `COPY` into a table keep closer to a low `memory_limit`: at 200 MB, saving 6 million rows takes 270 MB,
  where it took 475. Below that, saving takes longer than before, as fewer threads compress
  ([#77](https://github.com/pintaildb/pintaildb/pull/77)).
- `ORDER BY` of more rows than fit in memory stays near `memory_limit`, where it could take three times the limit
  ([#60](https://github.com/pintaildb/pintaildb/pull/60)).
- `JOIN ... USING`, `NATURAL JOIN` and `MERGE ... USING (k)` compare texts by their collation, or by `default_collation`, as `ON`
  does and as in DuckDB. Before, they missed rows such as 'a' and 'A' under `NOCASE`, so a `MERGE` could insert a row where it
  should have updated one; such rows stay in the table. Two columns with different collations are an error now, as with `ON`
  ([#94](https://github.com/pintaildb/pintaildb/pull/94)).
- `finalize(avg(x) EXPORT_STATE)` of times before 1970 gives what `avg(x)` gives. Before, it could be a microsecond less
  ([#42](https://github.com/pintaildb/pintaildb/pull/42)).
- `median`, the quantiles, `mad`, `string_agg`, `list` and aggregates with ORDER BY keep to `memory_limit`, where they
  could take many times the limit: with GROUP BY they write to disk what does not fit. They also need much less memory and
  time without a limit ([#42](https://github.com/pintaildb/pintaildb/pull/42)).
- `GROUP BY` with many groups is faster past `memory_limit` and needs less memory: all threads put the groups together at the
  end, not one, and the groups that wait in memory take less room and count towards the limit
  ([#150](https://github.com/pintaildb/pintaildb/pull/150)).
- `count_if`, `approx_top_k` and `approx_quantile` no longer keep their rows in memory, and are faster
  ([#42](https://github.com/pintaildb/pintaildb/pull/42)).
- The out-of-memory error says what to do about it: raise `memory_limit` or use fewer `threads`
  ([#42](https://github.com/pintaildb/pintaildb/pull/42)).
- Two processes in containers, or on different machines, that share a `temp_directory` could write over or delete each other's
  spill files, which could give wrong rows or errors. Each process now has names of its own. Files that versions up to 0.2.1
  left there after a crash (`pintail_temp_storage_*`) are no longer removed: delete them by hand while nothing uses the folder
  ([#55](https://github.com/pintaildb/pintaildb/pull/55)).
- `COPY` of a Parquet file into a table that has rows already, on eight threads with a `memory_limit` of 200 MB, no longer fails
  with "Out of Memory Error: failed to allocate data of size 960.0 KiB"
  ([#58](https://github.com/pintaildb/pintaildb/pull/58)).
- A query on several threads no longer ends with an out-of-memory error while tables in memory could still give room, because
  another thread took the room that was just made for it
  ([#63](https://github.com/pintaildb/pintaildb/pull/63)).
- What window functions keep in memory counts against `memory_limit` and shows in `pintaildb_memory()`. Other parts of the
  same query may therefore write to disk earlier ([#64](https://github.com/pintaildb/pintaildb/pull/64)).
- Window functions with `PARTITION BY` write to disk what does not fit in `memory_limit`, where they could take many times the
  limit. Rows that went to disk come out in another order than without a limit, unless the query ends with `ORDER BY`
  ([#73](https://github.com/pintaildb/pintaildb/pull/73)).
- Window functions without `PARTITION BY`, or with a single partition that is too large, write to disk what does not fit in
  `memory_limit` too: ranks, `ntile`, `lag`, `lead`, and `count`, `sum`, `avg`, `min`, `max`, `first_value` and the like over
  all rows, or all rows up to the current one ([#83](https://github.com/pintaildb/pintaildb/pull/83)). So do nearly all
  aggregates over frames that move with the row, such as an average of the last 5 rows or a sum over the last 30 days.
  Still going past the limit are `median`, `count(DISTINCT x)` and the like over all rows up to the current one, frames up
  to the last row, and a frame that is itself larger than the limit. The last digits of `stddev`, variances, `sem` and
  `product` can change where a partition has no more rows than its frames reach back
  ([#91](https://github.com/pintaildb/pintaildb/pull/91)).
- DuckDB can open database files with `EXPORT_STATE` values that PintailDB saved, and PintailDB those of DuckDB. Until now, each
  gave "Failed to deserialize" for the other's
  ([#85](https://github.com/pintaildb/pintaildb/pull/85)).
- Saved `EXPORT_STATE` values of `list`, `approx_top_k`, and `bit_and`, `bit_or` and `bit_xor` over BIT and UHUGEINT can be read
  after the database file is opened again. Those of `approx_top_k`, BIT and UHUGEINT that earlier versions saved stay
  unreadable, as the file doesn't say what they are of. `combine_aggr` takes the states of `first`, `last` and other aggregates
  with ORDER BY, which gave "Invalid aggregate state". Combining many `approx_count_distinct` states takes far less memory
  ([#85](https://github.com/pintaildb/pintaildb/pull/85)).
- `EXPORT_STATE` follows collations: `finalize(min(x COLLATE NOCASE) EXPORT_STATE)` gives what `min(x COLLATE NOCASE)` gives,
  where it gave the least text without the collation. The same goes for `max`, for `arg_min` and `arg_max` by a value with a
  collation, and for ORDER BY in an aggregate. DuckDB can combine these states, those of `min` and `max` over VARIANT and those
  of aggregates with ORDER BY with its own, and PintailDB those of DuckDB. `EXPLAIN (SQL)` can write queries with such states
  ([#92](https://github.com/pintaildb/pintaildb/pull/92)).
- Filters on a TIMESTAMP WITH TIME ZONE cast to a DATE or TIMESTAMP, or the other way round, could leave out rows around the
  days on which the clocks change. So could filters on `date_trunc`, `date_diff`, `date_sub`, `last_day`, `time_bucket` by days
  and parts such as `hour` or `month` of such columns, and on `date_trunc` of DATE columns. They now keep all their rows
  ([#103](https://github.com/pintaildb/pintaildb/pull/103)).
- `year`, `month`, `day` and the other date parts of a TIMESTAMP_NS in the last nanoseconds of a day gave those of the next
  day, and a text whose time zone offset ends in a colon was read as a timestamp ([#103](https://github.com/pintaildb/pintaildb/pull/103)).
- `GROUP BY 1, x`, where `x` is the alias of the first column, gave wrong groups or an error, as did an alias that is a number
  such as `"0"`. `GROUP BY GROUPING SETS ((), ())` without aggregates gives one row for each set
  ([#113](https://github.com/pintaildb/pintaildb/pull/113)).
- A subquery can read a field of a struct that the query around it groups by: `SELECT (SELECT m.a + 1) FROM t GROUP BY m.a` was
  an error ([#165](https://github.com/pintaildb/pintaildb/pull/165)).
- A query in parentheses with its own WITH clause uses its own tables, not those of the same name outside it
  ([#113](https://github.com/pintaildb/pintaildb/pull/113)).
- `~` after another operator binds to the value that follows it: `5 + ~ 2 & 12` is `(5 + (~2)) & 12`. Saved views keep the
  meaning they were created with ([#113](https://github.com/pintaildb/pintaildb/pull/113)).
- `false IN (1 IN (SELECT 2))` compares with the inner result. `CASE nextval('s') WHEN 1 THEN ... WHEN 2 THEN ...` evaluates its
  operand once per row, not once per WHEN; with a subquery or a window function inside the CASE, and in a view after the
  database is opened again, still once per WHEN ([#113](https://github.com/pintaildb/pintaildb/pull/113)).
- `random() < 0.5 AND random() < 0.5` evaluates both sides; one of them was left out as a repetition
  ([#114](https://github.com/pintaildb/pintaildb/pull/114)).
- `quantile_disc(x, 0.25 ORDER BY y DESC)` no longer turns the fraction around for an order by something other than `x`, and
  `approx_quantile` of only negative values no longer gives values near 0 ([#114](https://github.com/pintaildb/pintaildb/pull/114)).
  Its states of such values that earlier versions or DuckDB saved are repaired when they are read. The largest value
  is then an estimate, a little too low in states of many values ([#123](https://github.com/pintaildb/pintaildb/pull/123)).
- `lead` and `lag` with ORDER BY and IGNORE NULLS inside the function give the right row, and a window with
  `RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING` ordered by its own PARTITION BY column no longer ends in an error
  ([#114](https://github.com/pintaildb/pintaildb/pull/114)).
- `sum_no_overflow` over UBIGINT, HUGEINT and UHUGEINT gives the sum instead of ending with a panic, and `bit_and`, `bit_or` and
  `bit_xor` over VARIANT work on its numbers instead of giving NULL
  ([#126](https://github.com/pintaildb/pintaildb/pull/126)).
- An `INSERT` could store wrong values, or never end, when its query read the table it writes to in the right side of a
  `LATERAL` or in the recursive part of a `WITH RECURSIVE`: those parts also found the rows the statement had added so
  far. They now see the table as it was before the statement ([#124](https://github.com/pintaildb/pintaildb/pull/124)).
- `doc['01']` on JSON reads the field `"01"` of an object. A text that reads as a number was always taken as a place in an array,
  so `'01'` and `'1'` both gave element 1, and nothing for an object without a field of that place. In an array such a text still
  is a place. A key from a column is a name too, not a path: `$.x` is the field of that name ([#108](https://github.com/pintaildb/pintaildb/pull/108)).
- `lower` and `upper` give one character for each, as in DuckDB: `lower('İ')` is `i`, not `i` and a combining dot, `Σ` at the end
  of a word becomes `σ`, and `upper('ß')` is `ẞ`, not `SS`. `ILIKE` and `COLLATE NOCASE` follow the same letters, and with NOCASE
  so do GROUP BY, DISTINCT, joins and ORDER BY: `İ` equals `i`, and `ΑΣ` equals `ασ`. If a UNIQUE index on `lower(...)`
  or `upper(...)` now has two equal texts, writing to the file gives a "Duplicate key" error until one of the rows or the index
  is dropped ([#108](https://github.com/pintaildb/pintaildb/pull/108)).
- Notebook: when a file dropped on the page is refused, for example for its name, the page shows the reason. With a large file it
  could show a lost connection instead ([#139](https://github.com/pintaildb/pintaildb/pull/139)).
- A query with a subquery such as `x <> ANY (SELECT …)` or `x > ALL (SELECT …)` that is large enough to run on several threads no
  longer hangs without end. All earlier versions since at least 0.1.4 are affected
  ([#152](https://github.com/pintaildb/pintaildb/pull/152)).
- A remote file whose server keeps asking for fewer requests (HTTP 429 or 503) gives its error in half the time, and the error
  says how long the server asked to wait ([#149](https://github.com/pintaildb/pintaildb/pull/149)).
- A read of a remote file that starts slowly is no longer given up for a second request that is just as slow. Such a read could
  take many times as long as it had to, since 0.2.1 ([#187](https://github.com/pintaildb/pintaildb/pull/187)).
- With `enable_external_access` off, reading an allowed remote file can fail because the folder of the stored secrets is not allowed.
  The error now says so, and that `SET allow_persistent_secrets=false` helps
  ([#189](https://github.com/pintaildb/pintaildb/pull/189)).
- Fields of a struct in GROUP BY can be selected: `SELECT m.a, sum(x) FROM t GROUP BY m` was an error, as were `m.b.c` with
  `GROUP BY m.b`, and `m.a` with `GROUP BY t.m.a`. In HAVING and QUALIFY, `m.a` is now a field of the column `m`, as in DuckDB,
  also where the select list has an alias `m` ([#136](https://github.com/pintaildb/pintaildb/pull/136)).
- An aggregate over a field of a STRUCT, UNION or MAP column of the outer query gave wrong results in a subquery: `SELECT (SELECT
  sum(m.a)) FROM t` gave one row for each row of `t`, not the sum, and an error with GROUP BY. The same happened when only its
  FILTER or ORDER BY names a column of the outer query, as in `(SELECT count(*) FILTER (WHERE x > 2))`. `sum(x) FILTER (WHERE q > 1)`
  with `x` of the outer query and `q` of the subquery was an error
  ([#151](https://github.com/pintaildb/pintaildb/pull/151)).
- A subquery's own aggregate was taken for one of the outer query written the same way, which gave wrong results or an error: in
  `SELECT (SELECT sum(x) + (SELECT sum(x) FROM u)) FROM t`, the inner `sum(x)` was that of `t`, not of `u`. Aggregates of the outer
  query also work in derived tables and CTEs of a subquery, and with a subquery in their FILTER; both were errors
  ([#167](https://github.com/pintaildb/pintaildb/pull/167)).
- A filter on a SYSTEM sample of a table in a file, as in `FROM t TABLESAMPLE 10% (system) WHERE x > 5`, takes only from the
  rows of the sample. It gave the matching rows of the whole table
  ([#179](https://github.com/pintaildb/pintaildb/pull/179)).
- The notebook run history refuses a path that leads outside its folder. Snapshot CSV files put a `'` in front of a text that starts with `=`, `@`, `+` or `-`, so a spreadsheet does not run it as a formula ([#194](https://github.com/pintaildb/pintaildb/pull/194)).
- Rows added after a transaction altered a table and deleted its last rows are no longer lost when the program is killed before the
  next checkpoint, nor do the deleted rows come back. It took rows added since the last checkpoint, before the transaction or in
  it. Databases that were closed normally kept all rows in our checks
  ([#193](https://github.com/pintaildb/pintaildb/pull/193)).
- A `GROUP BY` over tens of millions of rows with millions of groups could run forever where one group has many of the later
  rows ([#201](https://github.com/pintaildb/pintaildb/pull/201)).
- `COPY ... TO` Parquet files with `PARTITION_BY` writes the same files on every run. With more partitions than
  `partitioned_write_max_open_files`, the number of files of a partition and the rows in each could differ from run to run
  ([#203](https://github.com/pintaildb/pintaildb/pull/203)).

### Performance

- `SELECT DISTINCT` and `GROUP BY` over millions of texts that are mostly different take about a quarter less time on 8 threads
  ([#211](https://github.com/pintaildb/pintaildb/pull/211)).
- `approx_quantile` without GROUP BY uses all threads, and so do sums and other aggregates in the same SELECT. The result stays
  that of one thread ([#155](https://github.com/pintaildb/pintaildb/pull/155)).
- `approx_quantile` with GROUP BY uses all threads, and gives the same result on any number of them. It no longer depends on
  `memory_limit` either: groups that don't fit gave slightly different results. Without GROUP BY, reading from Parquet files,
  8 threads are no longer slower than 2 ([#183](https://github.com/pintaildb/pintaildb/pull/183)).
- `list`, `array_agg` and `string_agg` with GROUP BY use all threads, also with ORDER BY inside: mostly 2 to 4 times
  faster on 8 threads, more where they do not fit in `memory_limit`. The values stay in the order of the input. Groups may
  come out in another order than before unless the query has an ORDER BY ([#208](https://github.com/pintaildb/pintaildb/pull/208)).
- The first query after a table in a file is filled no longer reads the LIST, ARRAY, MAP and STRUCT columns it doesn't use: beside
  a list of three numbers `sum` of a BIGINT column of 20 million rows takes 0.23 s instead of 1.2 s, as without the list
  ([#162](https://github.com/pintaildb/pintaildb/pull/162)).
- `quantile_cont` and `quantile_disc` of three or more quantiles in one call find them together on all threads, rather than
  sorting all values on one ([#161](https://github.com/pintaildb/pintaildb/pull/161)).
- After a `DELETE` of a few rows from a table in a file, a filter still skips the row groups that can't have a match. Until now
  it read its column in all of them, up to the next checkpoint
  ([#169](https://github.com/pintaildb/pintaildb/pull/169)).
- `upper`, `lower`, `reverse`, `trim`, `ltrim`, `rtrim`, `hex` of integers, `unhex`, `from_base64` and `decode` are 2.5 to 7 times
  faster over different ASCII texts and numbers: `max(upper(s))` over 5 million rows takes 0.14 instead of 0.64 s on one thread. Over
  other texts, `reverse` takes about 0.6 of the time
  ([#159](https://github.com/pintaildb/pintaildb/pull/159)).
- `upper` and `lower` of texts that aren't ASCII are 4 to 5 times faster: `max(upper(s))` over 5 million different ones takes
  0.18 instead of 0.99 s on one thread ([#178](https://github.com/pintaildb/pintaildb/pull/178)).
- `median`, `quantile_cont` and `quantile_disc` of many numbers, dates and times find their values on all threads, and no
  longer copy them all into one list first
  ([#148](https://github.com/pintaildb/pintaildb/pull/148)).
- `first`, `last`, `any_value`, `arg_min` and `arg_max` without GROUP BY use all threads, and so do sums and other aggregates in
  the same SELECT. The result stays that of one thread
  ([#131](https://github.com/pintaildb/pintaildb/pull/131)).
- Queries on workers use all threads of each worker, also for the rows that workers send each other: joins and GROUP BY
  behind such an exchange ran on one thread before
  ([#132](https://github.com/pintaildb/pintaildb/pull/132)).
- `first`, `last` and `any_value` with ORDER BY several columns are about 3 to 4 times as fast, and so are `arg_min` and
  `arg_max` of DOUBLE, FLOAT, BOOLEAN and INTERVAL values
  ([#118](https://github.com/pintaildb/pintaildb/pull/118)).
- `INSERT … SELECT` of many rows writes them on all threads, as `CREATE TABLE AS` does, in the order in which the query gives
  them (without an `ORDER BY`, that can change from run to run for some joins and groups, as before). It stays on one thread
  where the query reads the table it inserts into, for a table with a foreign key to itself, and with `RETURNING` or
  `ON CONFLICT`
  ([#121](https://github.com/pintaildb/pintaildb/pull/121)).
- Saving tables is faster: `CREATE TABLE AS` and `COPY FROM` of a wide table with numbers, dates and texts take about half the
  time with one thread and about 0.6 of it with eight, and columns of DOUBLEs are saved 4 to 13 times as fast. The files stay
  the same ([#46](https://github.com/pintaildb/pintaildb/pull/46)).
- A filter `column IN (...)` of constants is faster, most of all with two to four or more than 16 of them. So are
  `IN (SELECT ...)`, `EXISTS` and `NOT EXISTS` with up to 16,384 different values that are integers or short texts
  ([#47](https://github.com/pintaildb/pintaildb/pull/47)).
- **Remote files:** a scan of Parquet files in S3 or on a web server no longer reads only a few row groups ahead for all of its time
  because a few answers were slow. It now makes sure that the line is full, and tries to read further ahead again later
  ([#56](https://github.com/pintaildb/pintaildb/pull/56)).
- `CREATE TABLE AS` of a Parquet or CSV file uses all threads: with eight, a wide table of 6 million rows in a Parquet file is
  saved in about 0.6 of the time. `COPY` needs less memory at a small `memory_limit`, for which it takes somewhat longer
  ([#58](https://github.com/pintaildb/pintaildb/pull/58)).
- Filters with several parts on a table in a database file are faster when most rows pass and the query doesn't output the
  filter's columns, as in `SELECT count(*) FROM t WHERE a < 990 AND b < 990`
  ([#61](https://github.com/pintaildb/pintaildb/pull/61)).
- Filters with OR are faster, above all when their parts compare columns of numbers with constants, such as
  `x = 5 OR y = 7` or `(a > 10 AND b < 5) OR c IN (1, 2)`
  ([#57](https://github.com/pintaildb/pintaildb/pull/57)).
- `median`, the quantiles, `mad`, `bool_and`, `bool_or`, `bit_and`, `bit_or`, `bit_xor` and `approx_count_distinct` read
  their rows on all threads, not one, without GROUP BY or when the groups have a small known range. Of `-0.0` and `0.0`,
  which are equal, a quantile now always takes `-0.0` first
  ([#63](https://github.com/pintaildb/pintaildb/pull/63)).
- `CREATE TABLE AS` and `COPY` of a Parquet file on eight threads take another fifth less time: each thread copies the rows it
  reads ([#62](https://github.com/pintaildb/pintaildb/pull/62)).
- Filters with several parts joined by AND are faster on tables in memory, above all when their parts compare columns of numbers with
  constants, such as `a < 500 AND b >= 10`
  ([#67](https://github.com/pintaildb/pintaildb/pull/67)).
- Filters with ranges on several columns of whole numbers or dates are faster on a table in a database file when most rows
  pass, as in `WHERE a < 990 AND b < 990`
  ([#68](https://github.com/pintaildb/pintaildb/pull/68)).
- `ORDER BY` of more rows than fit in memory uses all threads to merge what it wrote to disk. Saving 6 million sorted rows at a
  `memory_limit` of 1 GB takes a quarter of the time ([#69](https://github.com/pintaildb/pintaildb/pull/69)).
- The scan of a table runs its cheap filters first: `WHERE x < 40 AND y::VARCHAR LIKE '%7%'` tests the text only for the rows that
  `x < 40` leaves, whatever order the two are written in ([#71](https://github.com/pintaildb/pintaildb/pull/71)).
- Filters that turn a number or a date into a text, such as `y::VARCHAR LIKE '9%'`, run after a filter on a text column on tables in a
  database file: `y::VARCHAR LIKE '9%' AND s = 'n7'` takes about a sixth of the time
  ([#204](https://github.com/pintaildb/pintaildb/pull/204)).
- Sums of FLOATs and DOUBLEs take longer than before, as they now give the same result on each run: up to about a third on
  one thread, and more with a million groups or more on several threads ([#70](https://github.com/pintaildb/pintaildb/pull/70)).
- `approx_count_distinct` over texts takes a thirteenth to a third of the time on one thread. With a million groups it takes
  about a second, where it took 30, and less memory
  ([#76](https://github.com/pintaildb/pintaildb/pull/76)).
- `min` and `max` of numbers, dates and times without GROUP BY are faster
  ([#75](https://github.com/pintaildb/pintaildb/pull/75)).
- `sum` and `avg` of whole numbers and small DECIMALs without GROUP BY are faster behind a filter on a table in a database
  file ([#79](https://github.com/pintaildb/pintaildb/pull/79)).
- `bit_and`, `bit_or`, `bit_xor`, `bool_and`, `bool_or`, `corr`, `covar_pop`, `covar_samp`, the `regr_` functions, `skewness`,
  `kurtosis`, `product`, `fsum` and `favg` are faster, above all with many groups
  ([#80](https://github.com/pintaildb/pintaildb/pull/80)).
- `sum`, `avg`, `min`, `max` and `count` of columns with NULLs are faster without GROUP BY, above all on tables in a database
  file ([#82](https://github.com/pintaildb/pintaildb/pull/82)).
- Queries on DOUBLE and FLOAT columns with many digits are faster on tables in a database file: such columns are read a small
  block at a time ([#84](https://github.com/pintaildb/pintaildb/pull/84)).
- `sum` and `avg` of DOUBLE columns with NULLs are faster without GROUP BY
  ([#86](https://github.com/pintaildb/pintaildb/pull/86)).
- Queries that read DOUBLE and FLOAT columns with many digits from a database file are faster, and so is each `sum` and `avg` of a
  DOUBLE without GROUP BY: together, such a sum takes about half the time
  ([#197](https://github.com/pintaildb/pintaildb/pull/197)).
- `combine_aggr` of many `EXPORT_STATE` values of `list`, `median`, the quantiles, `mad`, `string_agg`, `approx_count_distinct` and
  aggregates with ORDER BY is much faster: 180,000 states of `list` take 0.04 s instead of 88, and those of
  `approx_count_distinct` 0.07 s instead of 8. A `string_agg` state that `combine_aggr(s, n)` would repeat to more than 4 GB
  of text is an error
  ([#93](https://github.com/pintaildb/pintaildb/pull/93)).
- Window functions whose rows went to disk read each large partition back with several threads: with 60 million rows in 50
  partitions, a `memory_limit` of 1 GB and 16 threads, a query takes two thirds of the time
  ([#99](https://github.com/pintaildb/pintaildb/pull/99)).
- Aggregates with ORDER BY inside, such as `list(x ORDER BY y)` and `string_agg(name, ', ' ORDER BY id)`, are 4 to 10 times as
  fast with GROUP BY over many groups, and 3 times without GROUP BY
  ([#104](https://github.com/pintaildb/pintaildb/pull/104)).
- A large ORDER BY, or a window function over many rows, that goes to disk with many threads writes fewer rows twice: with
  60 million rows, a `memory_limit` of 1 GB and 16 threads it takes about a tenth less time and writes 30 % less
  ([#105](https://github.com/pintaildb/pintaildb/pull/105)).
- Lists made from columns, as in `max([a, b])` or `len([a, b, c])`, are built much faster: queries that spend most of their time
  on it take about a fifth of the time or less. `array_value(a, b, c)` gains too ([#111](https://github.com/pintaildb/pintaildb/pull/111)).
- `len` of an ARRAY takes its length from the type instead of reading the elements, and list functions such as `list_sum` and
  `list_contains` read an ARRAY without copying it value by value: over arrays of ten numbers, `len` takes about 1/20 of the
  time and the others 60% ([#116](https://github.com/pintaildb/pintaildb/pull/116)).
- The first filter on the elements of a LIST, ARRAY or MAP column of a database file, such as `list_contains(l, 5)`, no longer
  reads the whole column beforehand to find out which row groups it can skip, in most cases
  ([#141](https://github.com/pintaildb/pintaildb/pull/141)).
- ARRAY columns of numbers are read faster from a database file, above all when a filter keeps few rows: with 1 in 1000 rows of
  arrays of ten numbers, a query takes 0.2 to 0.3 of the time. Threads now share the work on a large row group, and less memory is
  needed ([#119](https://github.com/pintaildb/pintaildb/pull/119)).
- `md5`, `md5_number`, `sha1`, `sha256` and `hex` of a text are 7 to 11 times faster over short texts: `max(md5(s))` over 5 million
  rows takes 0.7 instead of 8.2 s on one thread. `to_base64` of a BLOB takes about 0.4 of the time
  ([#137](https://github.com/pintaildb/pintaildb/pull/137)).
- Functions of a stored text column whose values are mostly different take about two thirds of the time, as they no longer run
  over part of the values twice. `encode` is faster too ([#168](https://github.com/pintaildb/pintaildb/pull/168)).
- `to_base64` takes half to three quarters of the time. Filters that compare a stored text with a constant by `<`, `<=`, `>` or
  `>=` are up to a third faster on one thread, and gain less on 8 threads
  ([#200](https://github.com/pintaildb/pintaildb/pull/200)).
- `list_sum`, `list_max` and the other aggregates of lists, `list_contains` and `list_position` are much faster: over lists and
  arrays of ten numbers, queries that spend most of their time on them take about a tenth of the time on one thread, and
  less than a third on 8 ([#120](https://github.com/pintaildb/pintaildb/pull/120)).
- An element of a list or an array by its index, as in `a[3]` or `list_extract(l, -1)`, is read without reading the others
  ([#125](https://github.com/pintaildb/pintaildb/pull/125)).
- `GROUP BY` with many groups is faster on one thread: `sum`, `avg` and `count` over 20 million rows in 2 million groups take 0.8 of the
  time ([#109](https://github.com/pintaildb/pintaildb/pull/109)).
- `count(*)` with a filter no longer reads the LIST, ARRAY and MAP columns of a table that it doesn't use. In a
  database file of 5 million rows, a list column beside the filtered one made such a query take about 660 ms instead of 14
  ([#130](https://github.com/pintaildb/pintaildb/pull/130)).
- Database files with deleted rows open faster: finding the ids of the rows no longer takes a step for each row that is left
  ([#134](https://github.com/pintaildb/pintaildb/pull/134)).
- Queries on columns of lists, structs and maps in a database file are faster, above all on several threads: only the rows
  that are asked for are read, not a whole row group at once ([#144](https://github.com/pintaildb/pintaildb/pull/144)).
- Lists and maps take less room in a database file: where each one ends is now compressed as in DuckDB. Existing files get
  smaller as their tables are saved again ([#145](https://github.com/pintaildb/pintaildb/pull/145)).
- Reading texts inside lists and structs in a database file is faster, above all with a filter that keeps few rows: only
  their texts are decoded ([#173](https://github.com/pintaildb/pintaildb/pull/173)).
- Reading some fields of a STRUCT column in a database file no longer reads the others: one of 20 fields is read 3 to 8 times as
  fast ([#182](https://github.com/pintaildb/pintaildb/pull/182)).
- Reading lists, arrays and structs of a database file with a filter that keeps about one row in ten or fewer is up to 3 times
  as fast on 8 threads, and takes less memory ([#185](https://github.com/pintaildb/pintaildb/pull/185)).
- A filter that computes with a field of a STRUCT column in a database file, such as `s.a % 10 = 0`, reads only that field: with 20
  fields it is about 8 times as fast ([#192](https://github.com/pintaildb/pintaildb/pull/192)).
- `x <> ANY (SELECT …)` and other comparisons with a subquery that the query can't turn into a join are 14 to 38 times as
  fast on one thread, and 60 times or more on eight. For every row, each thread asked for the subquery's result, one thread
  after another, so that more threads could make them slower
  ([#172](https://github.com/pintaildb/pintaildb/pull/172)).
- Large joins that write to disk under a `memory_limit` take less memory: they let go of the rows they no longer need before they
  read the rest back, and on Linux what they freed goes back to the system. A join of 60 million rows by numbers at 3 GB peaks at
  2.4 GB instead of 4.4, one that carries texts at 3.5 instead of 4.7 GB. Joins with texts can still go past the limit
  ([#180](https://github.com/pintaildb/pintaildb/pull/180), [#210](https://github.com/pintaildb/pintaildb/pull/210)).
- GROUP BY on workers with about as many groups as rows no longer groups the rows twice: each worker finds out from its first
  rows whether grouping them before it sends them is worth it. 60 million rows of as many groups on two workers take 3.9
  instead of 5.0 s and 30% less memory ([#171](https://github.com/pintaildb/pintaildb/pull/171)).
- GROUP BY of text columns of Parquet files is added up inside the scan on workers too, as on one machine, where the texts
  are dictionary-encoded and the aggregates are counts, sums and averages of integers and decimals: 1.2
  billion rows in four groups take 0.57 instead of 0.79 s on two workers with 8 threads each
  ([#207](https://github.com/pintaildb/pintaildb/pull/207)).
- `GROUP BY` and `DISTINCT` of Parquet columns are planned with the counts of distinct values that the files store. Until now a
  text column was taken to have as many values as rows, so four groups of 60 million rows looked like 60 million
  ([#191](https://github.com/pintaildb/pintaildb/pull/191)).

## 0.2.10

This release closes a security gap in `enable_external_access` and fixes two faults. Please update, above all if you run
pintaildb-server, or run SQL of people you don't trust with that setting off. The format of database files stays the same.

**This is the last version of the 0.2 line; please move to 0.4.** Version 0.4 opens the database files of 0.2 without a change. If a
file wasn't closed cleanly, for example after a crash, open and close it with 0.2 first.

### Security

- **With `enable_external_access` off, queries could still read Excel and Avro files and the metadata of Iceberg tables.** `read_xlsx`,
  `read_avro`, `read_single_avro_file`, `avro_metadata`, the `iceberg_...` functions and `FROM 'file.xlsx'` or `FROM 'file.avro'` did not
  check the setting, nor `allowed_paths` and `allowed_directories`. All versions from 0.1.0 up to 0.4.1, 0.3.4 and 0.2.9 are affected.
  pintaildb-server is too, with its default settings: users who can log in could read every such file that the server process can
  read. Now these functions give the same Permission error as `read_csv`, also for files that the metadata of an Iceberg table names.
  A relative path or pattern in `allowed_paths` no longer reaches files that `file_search_path` finds in a folder that isn't allowed
  ([#445](https://github.com/pintaildb/pintaildb/pull/445)).

  **What to do:** update. **Until you can update:** let only people you trust run SQL or log in to the server, and run the program or
  server as a system user that can read only the files it needs. The setting `disabled_filesystems` is not enough.

### Fixes

- With a low `memory_limit` and several threads, a query no longer ends with `Out of Memory` when another thread is faster to
  take the memory that cached blocks of a file made free ([#345](https://github.com/pintaildb/pintaildb/pull/345)).
- A database file of DuckDB 1.5 could be changed only once and was read-only after that ("This database can only be read"), if a view,
  macro, generated column, `DEFAULT` or `CHECK` in it casts to an `ENUM` with its values, such as `x::ENUM('a', 'b')`, or, in a file
  with storage version v1.5.0, to an array of fixed size, such as `x::FLOAT[3]`. No rows were lost: opening the file with this version
  repairs it ([#375](https://github.com/pintaildb/pintaildb/pull/375)).

## 0.2.9

This release fixes faults that could give wrong rows or lose changes, so please update, above all if you use `ATTACH`, change
`INTERVAL` values, or open files that 0.3 or later has written. The format of database files stays the same.

### Changes that may need attention

- **Changes that 0.2 can't read are no longer lost.** This took a file that PintailDB 0.3 or later, or DuckDB, had written, whose
  program ended before it could save everything, with values of `EXPORT_STATE` among the changes. Up to 0.2.8, such a file opened
  without the changes after them, and closing it deleted these for good. Now it is refused with an error and left as it is. A log
  that a crash cut off opens as before.

  **What to do:** open the file with 0.3 or later, which reads all the rows, and remove the values of `EXPORT_STATE` there:
  `ALTER TABLE t DROP COLUMN s; CHECKPOINT;`, or drop the table that has them. To keep the results, first save them in a column of
  their own with `finalize(s)`. Then 0.2 opens the file. Opening and closing it with 0.3 alone isn't enough
  ([#244](https://github.com/pintaildb/pintaildb/pull/244)).

### Fixes

- **A statement that reads a second database could return, store, change or delete the wrong rows, in versions up to 0.2.8
  (seen in 0.1.5, 0.2.8, 0.3.3 and 0.4.0).** It took a statement that reads an attached database besides the one it works on,
  and another connection of the same program that saved a change to one of them while the statement was starting. `SELECT`,
  `INSERT ... SELECT`, `CREATE TABLE ... AS`, `COPY ... TO`, `UPDATE`, `DELETE` and `MERGE` were all affected, also inside
  `BEGIN` and `COMMIT`; after a `DELETE`, a lookup by a key could end with an internal error. Statements that use a single
  database aren't affected. An `INSERT` into a temporary table that reads an attached database counts as two databases. Now a
  statement reads each of the other databases as it was at one moment, however much is saved meanwhile.

  **What to check:** every table that such a statement filled or changed, and every file it wrote with `COPY`, while another
  connection wrote to one of the databases. Compare them with their source, or make them again. Rows that were deleted by
  mistake can only be found by comparing with a backup or the source. **Until you can update,** don't let other connections
  write while a statement reads several databases. Or copy the other table first, as a statement of its own, and query the
  copy: `CREATE TEMP TABLE x AS SELECT * FROM other.d`. All tables in that `SELECT` have to be in one database, also those
  behind a view, so make one new temporary table for each database. `INSERT INTO` a temporary table that exists already isn't
  safe ([#328](https://github.com/pintaildb/pintaildb/pull/328)).

  Two things change with this fix:
  - An explicit `CHECKPOINT` of a database fails if another connection's query still reads that database beside a second one
    and an `UPDATE` was committed there since the query began, as it did before beside an open transaction. Run it again
    later, or use `FORCE CHECKPOINT`, which waits. Automatic checkpoints are left to a later commit then.
  - In rare nested statements, such as a query that a callback or a function runs inside another one, waiting for a busy
    database ends after about 10 seconds with an error; the statement can then be run again.
- An `UPDATE` of an `INTERVAL`, also one in a `STRUCT`, to one that counts as equal, such as from `1 month` to `30 days`, is no longer lost
  when the database is saved. The old value could be back after the file was opened again (seen in 0.2.2, 0.2.8, 0.3.3 and 0.4.0). If you
  changed intervals in this way, look at them after updating PintailDB, and run the `UPDATE` again where the old value is back
  ([#333](https://github.com/pintaildb/pintaildb/pull/333)).
- A saved view or macro with `lag(x, 2)` or `lead(x, 2)` keeps its result in files of a storage version before `v2.0.0`,
  which includes files made by DuckDB 1.x. After a save, it gave the offset, here `2`, instead of `NULL` for rows without a
  value; with a default as well, it ended with an error. Table data was never affected. Views damaged by earlier versions work
  again when the file is opened, except those that still say "No function matches ... 'lag(...)'": create these again with
  `CREATE OR REPLACE` and the text you first wrote, not the one the database shows, which has wrong arguments
  ([#321](https://github.com/pintaildb/pintaildb/pull/321)).
- **Generated columns read the wrong column after an earlier column was dropped,** until the file was opened again. `INSERT` failed
  with an internal error or checked another column, so it could refuse good rows and store rows from which the generated column
  can't be computed. **What to check:** if reading the generated column fails, correct or delete such rows by their other columns
  ([#238](https://github.com/pintaildb/pintaildb/pull/238)).
- With a low `memory_limit` and several threads, a query that read Parquet files could end with `Out of Memory` now and then,
  although tables in memory could have made room for it. No results were wrong. This affects all versions up to 0.2.8
  ([#325](https://github.com/pintaildb/pintaildb/pull/325)).

## 0.2.8

This release fixes a problem that could save a part of a failed transaction, so please update. The format of database files stays the
same.

### Changes that may need attention

- **A `COMMIT` that failed with `Out of Memory` could save a part of its transaction, in versions up to 0.2.7 (seen in 0.2.2 and
  0.2.6).** It took a transaction that inserted into several tables, one of them with a `PRIMARY KEY`, `UNIQUE`, `FOREIGN KEY`
  or index and not read into memory yet, and no memory left at the `COMMIT`. The other tables were new since the last
  checkpoint, or their rows were in memory too, for example after an `UPDATE` or a query that read them. The tables before that
  one kept their new rows: others saw them, and the next commit saved them. Now such a `COMMIT` changes nothing.

  **What to check:** if you had this error at a `COMMIT`, see whether some of its tables have the transaction's rows and others
  don't. Delete these rows, or insert the missing ones. If you ran the transaction again, look for rows that are there twice.
  **Until you can update,** check the same right after such an error ([#291](https://github.com/pintaildb/pintaildb/pull/291)).

## 0.2.7

This release fixes one security problem. Please update if you read files over the network with tokens, keys or headers of your own.
The format of database files stays the same.

### Security

- **Credentials are no longer sent to another server after a redirect.** When a server answered a request with a redirect to
  another server, PintailDB repeated the request there with everything it carried. All versions from 0.1.0 up to 0.2.6 are
  affected, and 0.3.0 and 0.3.1
  ([#292](https://github.com/pintaildb/pintaildb/pull/292)). The other server could receive:
  - the headers of `extra_http_headers` and of `http` secrets,
  - access tokens for Google Cloud Storage and Azure, and the token of an AWS single sign-on,
  - the client secret of an Azure service principal,
  - the tokens used to get credentials: `IDENTITY_HEADER` of an Azure managed identity, `AWS_CONTAINER_AUTHORIZATION_TOKEN`, and
    the web identity token of an AWS role,
  - the encryption key of S3 files that are encrypted with a key of your own (SSE-C),
  - the data of a file being written.

  If the first address or the one it redirects to was `http://`, without encryption, others on the network could read this too.

  Secret access keys of S3 and account keys of Azure were not sent, only signatures made with them, and the session token of
  temporary S3 keys, which is of no use without the secret key.

  Since 0.1.4, a server's own credentials are affected in the same way, for the folders it grants with `[[remote_files]]` and
  for its databases on object storage: the `bearer_token` of `[gcs]`, and the access tokens and `client_secret` of `[azure]`.

  Now a read goes on at the other server without any of these, and a request that sends data is refused.

  **What to do:** update. If you read files with such headers or tokens from a server that redirects to one you don't trust, or
  if you can't tell, replace these tokens, client secrets and headers. Reads from Amazon S3, Google Cloud Storage and Azure
  themselves were at risk only if the store redirected to a server of someone else. We know of no case where that happened.

  **What may stop working:**
  - A server that redirects to another one which needs the same token or header now answers 401 or 403. The error names that
    server: use its URL, and give it a secret of its own. This includes an `http://` URL that leads to `https://`: use the
    `https://` URL.
  - A `User-Agent` set in `extra_http_headers` isn't sent on either. If you use the other server's own URL, it is sent there, as a
    second header after PintailDB's own `User-Agent`, as before.
  - A store other than AWS that redirects signed requests to another server now gives an error. Set the server it names as the
    `ENDPOINT` of the secret.
  - Public files that are redirected, such as downloads of a release page, are read as before.

## 0.2.6

This release has only fixes. Most of them are about lost or wrongly deleted data, so please update. The format of database files
stays the same.

### Changes that may need attention

- **After a `COMMIT` that failed with `Out of Memory`, later changes could be lost in a crash, in 0.2.5 and 0.3.0, and probably in
  earlier versions.** It took a transaction that created an index or updated a table with a `STRUCT` column, together with other
  changes, and ran over `memory_limit` as it was committed. The error was shown, but the failed transaction was saved all the same,
  in part or whole. If the program then ended before a checkpoint, rows inserted later into the same tables could be missing, and
  deleted ones could be back.

  **Now the database closes at such an error, for all connections.** Open it again, or detach and attach it; a server has to be
  started again. It then has exactly what was confirmed.

  **What to check:** no query finds the damage. If you had this error, then changed the same tables and had a crash, compare them
  with a backup. **Until you can update,** run `CHECKPOINT` right after the error: nothing confirmed is lost then, but the failed
  transaction is saved too, so undo its changes yourself ([#277](https://github.com/pintaildb/pintaildb/pull/277)).

- **A `DELETE`, `UPDATE` or `TRUNCATE` of a table in an attached database could change another table instead, in all versions up to
  0.2.5,** without an error. If the attached database `b` has no table `t`, `DELETE FROM b.main.t` emptied the table `t` of the
  default database. `UPDATE` and `TRUNCATE` did the same, and reading `b.main.t` gave the rows of the wrong table. All of these are
  errors now ([#252](https://github.com/pintaildb/pintaildb/pull/252)).

  **What to check:** tables of your default database, if such a statement named a table that the attached database doesn't have.
  Lost rows can only come back from a backup or their source. **Until you can update,** make sure that the table is there first.

- **A `MERGE` into a table of an attached database was not saved, in all versions up to 0.2.5.** After `ATTACH 'b.db' AS b`, the
  result of `MERGE INTO b.t ...` looked right, but was gone when the file was opened again. It was saved only if the session read or
  changed `b` afterwards, and then also after a `ROLLBACK`. A database attached with `READ_ONLY` didn't refuse the `MERGE`.

  The same is true, in 0.2.5 and probably in earlier versions, for:
  - `CREATE TRIGGER` and `DROP TRIGGER` on a table of an attached database;
  - `nextval` of a sequence of an attached database in a transaction: the next session got the same numbers again.

  **What to check:** the tables that such a `MERGE` changed; run it again if its changes are missing. Look for numbers that a
  sequence gave twice. **Until you can update,** make the attached database the default one: `USE b; MERGE INTO t USING ...`
  ([#260](https://github.com/pintaildb/pintaildb/pull/260)).

- **After a trigger that runs a `MERGE`, or a view over `DESCRIBE`, nothing more was saved, in 0.2.5 and probably in earlier
  versions.** A database file can't hold these yet. Creating one gave an error, but it stayed in the session, and what the
  session wrote from then on never reached the file. It is refused now, and everything else is saved. **Until you can update,**
  remove it before the session ends, with `DROP TRIGGER` or `DROP VIEW`; then everything is saved
  ([#260](https://github.com/pintaildb/pintaildb/pull/260)).

- **`DROP TYPE ... CASCADE` could delete tables that don't use the type, with their rows, in all versions up to 0.2.5.** After
  `CREATE TABLE t(m ENUM('sad', 'ok'))` and `CREATE TYPE mood AS ENUM ('sad', 'ok')`, `DROP TYPE mood CASCADE` deleted `t`, only
  because its column has the same values. The same held for tables that use another type with the same values, or a type of the
  same name in another schema. Without `CASCADE`, the statement was refused and named the tables.

  Now only tables that use the type are deleted, also those that use it through another type made of it, and `CASCADE` deletes none
  that stayed before. Where a database file doesn't say which type a table uses, `DROP TYPE` is refused, with `CASCADE` too, and
  says what to drop first. After the file was opened again, `DROP TYPE` doesn't notice tables of other schemas that use the type, as
  before: the type goes, and the tables stay with their rows ([#261](https://github.com/pintaildb/pintaildb/pull/261)).

- **`DROP MACRO ... CASCADE` could delete tables that don't use the macro, with their rows, in all versions from 0.1.3 to 0.2.5.**
  It affected tables with a generated column that calls a built-in function, or a macro of another schema, with the name of the
  dropped macro. With a macro `s.lower`, `DROP MACRO s.lower CASCADE` deleted every table with a column such as
  `g VARCHAR AS (lower(i))` ([#240](https://github.com/pintaildb/pintaildb/pull/240)).

  **What to check for both:** whether tables are missing after such a statement. A deleted table can only come back from a backup
  or its source. **Until you can update,** leave out `CASCADE`: the statement then deletes nothing and names what is in the way.

- **An `INSERT`, `UPDATE`, `DELETE` or `COPY` inside `WITH` beside a `MERGE` did nothing, without an error, in all versions up to
  0.2.5.** In `WITH new AS (INSERT INTO log VALUES (1) RETURNING *) MERGE INTO t ...`, only the `MERGE` ran. Such changes were
  never made, so look for statements of this form and run their changes again. They also work beside `CREATE TABLE ... AS` now
  ([#233](https://github.com/pintaildb/pintaildb/pull/233)).

- **Committed rows could be lost if the program was killed, in versions up to 0.2.5,** without an error. It affects tables in a
  database file, and it takes these steps while the database is open:
  - a transaction (`BEGIN` ... `COMMIT`) changes a table with `ALTER TABLE` and deletes its last rows, also with `TRUNCATE`;
  - rows had been added to the table since the last checkpoint, before the transaction or in it;
  - the same transaction then adds new rows;
  - the program ends before the next checkpoint, because it is killed or crashes.

  When the database was opened again, the new rows could be missing and deleted ones back. Databases that were closed normally kept
  all rows in our checks, as closing writes a checkpoint.

  **What to check:** tables that such a transaction changed, if the program was killed or crashed soon after. Lost rows are not in
  the file: add them again, and delete those that came back. **Until you can update,** run `CHECKPOINT` right after each
  transaction that has an `ALTER TABLE` and deletes rows ([#193](https://github.com/pintaildb/pintaildb/pull/193)).

- **Three more faults could lose or change data, in 0.2.5 and probably in earlier versions** ([#244](https://github.com/pintaildb/pintaildb/pull/244)):
  - `COPY FROM DATABASE a TO b` was lost if the program was killed before the next checkpoint, and a `ROLLBACK` didn't undo it. Until
    you can update, run `CHECKPOINT b` right after the copy.
  - `ALTER TABLE ... TYPE ... USING` could give other values, or a database that didn't open, after a crash before the next
    checkpoint. It takes an expression that depends on the connection: a temporary macro or one of another database, a setting, or
    `random()`. Until you can update, run `CHECKPOINT` right after it.
  - A UNIQUE index could have duplicates: a transaction didn't notice an index that another one had created after it had started. To
    check a table, group it by the columns of the index and look for groups with more than one row.

- **JSON that is nested very deeply could end the whole program, in all versions up to 0.2.5.** On a server, one query could end
  the sessions of all clients. In our tests, a table made from `read_json` did so from about 600 levels on, and `read_json` alone from
  1,000. In the shell it took about 3,000 and 4,200 levels, and about 26,000 for `json_structure`. `json_transform`, `json_contains`,
  `json_each`, `json_tree` and `json_extract` with wildcards were affected too. Rows that had been committed were all there
  afterwards in our checks. What was running was lost, and `COPY ... TO` could leave a half-written file under its final name.

  Such JSON is read now. Above 100,000 levels, `json_structure`, `json_contains`, `json_each` and `json_tree` give an error, and so
  does `json_transform` for a structure of more than 3,000. `json_contains` and `json_each` took more before.

  **`read_json` now gives what is nested deeper than 200 levels as `JSON`,** also with a higher `maximum_depth`. Before, it
  became nested columns where the program didn't end. A query or saved view that reads a field below that depth now fails with
  `Cannot extract field`. Give the type with `columns = ...` to keep it. Tables that were made from such files keep their types.

  **Until you can update,** set `maximum_depth` for `read_json`, such as `maximum_depth = 20`. In the shell, that helped up to about
  60,000 levels; on a server it is probably less. The functions have no such setting.
  If you take JSON from people you don't know, refuse very deep documents before they reach the database.

  Known limit: a column type nested some hundred levels deep, given in SQL or made by `json_transform`, can still end a server. Don't
  run such statements from people you don't trust ([#268](https://github.com/pintaildb/pintaildb/pull/268)).

- **`VARIANT` values nested deeper than 1,000 levels were saved, but could not be read again, in all versions up to 0.2.5.** If
  the program ended before the next checkpoint, the database didn't open any more. After a checkpoint, the column could not be read,
  and later checkpoints could fail. The same held for Parquet files with such values. They were saved whole, and this version reads them.

  **If a database doesn't open because of this, keep its `.wal` file and open both with this version.** Without the `.wal` file the
  database opens in older versions too, but everything that was only in that file is missing ([#266](https://github.com/pintaildb/pintaildb/pull/266)).

- **A secret for one host or bucket was also used for others whose names start with the same text, in all versions up to 0.2.5.**
  Requests to `s3://bucket-other` or `https://host.other.example` were made with the credentials of `s3://bucket` or
  `https://host`. If you read from a host or bucket like that which isn't yours, change the credentials.

  **A secret for `https://host` no longer covers `https://host:8443` either.** If you use a port, put it in the scope:
  `SCOPE 'https://host:8443'`. Without it, the server gets no credentials and refuses the request.

  `pintaildb_secrets()` also showed the options that a secret is refreshed with, which can contain its key. It now shows
  `refresh_info` as `redacted` ([#243](https://github.com/pintaildb/pintaildb/pull/243)).

- **Known faults that stay in this version** and are fixed in 0.3.0:
  - An `INSERT` whose query reads its own table in a `LATERAL` that can't become a join, in the recursive part of a `WITH RECURSIVE`
    or in a subquery that runs for each row can see rows it has just added, and store wrong values. Read from a copy of the table
    instead ([#124](https://github.com/pintaildb/pintaildb/pull/124)).
  - Processes on different machines or in containers that share a `temp_directory` can mix up each other's files. Give each its
    own folder ([#55](https://github.com/pintaildb/pintaildb/pull/55)).

### Fixes

- `EXPLAIN ANALYZE` of a statement that writes is refused where that statement would be: in a database attached with `READ_ONLY`, and
  for a second database in one transaction ([#260](https://github.com/pintaildb/pintaildb/pull/260)).
- If a database can only be read because its write-ahead log has a damaged value, a write or `CHECKPOINT` now names the table and
  the reason. The manual says how to copy what can be read to a new database ([#276](https://github.com/pintaildb/pintaildb/pull/276)).

## 0.2.5

### Changes that may need attention

- **A `MERGE` that deletes rows could lose changes for good, in all versions up to 0.2.4.** It affects tables in a database file
  that have no constraints, or only CHECK, if the `MERGE` runs outside `BEGIN` ... `COMMIT`. A primary key, UNIQUE or NOT NULL
  keeps a table safe. Until the database was closed, the rows looked right. Once it was opened again:
  - rows that the same `MERGE` updated had their old values;
  - rows inserted into that table later could be missing;
  - in some cases, the file didn't open: "a log names a row that does not exist".

  Checkpoints failed after such a `MERGE` too, also the one at closing, with an error such as "index out of bounds". The rows
  it should delete were deleted. A `MERGE` that inserts at least as many rows as it deletes, and updates none, is not
  affected.

  **If a program with an older version still has such a database open, save its data before you close it.** Everything is still
  there: `ATTACH 'new.db' AS new; COPY FROM DATABASE old TO new`, where `old` is the name of the open database, and use the new
  file from then on. Comments and triggers are not copied.

  **What to check otherwise:** tables that such a `MERGE` changed, and what was inserted into them after it. Lost changes are
  not in the file. After the update, run the `MERGE` again if its source is still the same, compare the rows inserted later with
  where they came from, and add the missing ones; or go back to a backup. If the file doesn't open, copy both files,
  then move the log, `a.db.wal`, away: the database opens as it was at its last checkpoint, without everything that came
  after it.

  **Until you can update:** put `BEGIN` and `COMMIT` around every `MERGE` that deletes rows, and run `CHECKPOINT` right after it,
  because of the next fault. Splitting the `MERGE` in two doesn't help.

- **Committed changes could be lost, in all versions up to 0.2.4,** without an error. It affects tables in a database file, and it
  takes these steps, in one session or several, while the database is open:
  - a transaction (`BEGIN` ... `COMMIT`) updates or deletes rows that were in the table before it, or changes the table itself
    with `ALTER TABLE` or `COMMENT ON`;
  - a later `UPDATE`, `DELETE` or `MERGE` changes the table again;
  - new rows are inserted;
  - another transaction updates or deletes some of these new rows. This last change is lost: updated rows keep their old values,
    and deleted rows are still there.

  A `CHECKPOINT` could then take forever, also the one at closing. If a program doesn't end for that reason, you can stop it:
  the file isn't damaged, and everything but the lost changes is there when you open it again.

  **What to check:** rows that were changed or deleted in a transaction after they had been added in the same session, before the
  database was closed or a checkpoint ran. Lost changes are not in the file, so run them again.

  **Until you can update:** run `CHECKPOINT` right after each transaction that updates or deletes rows, or that has an `ALTER TABLE`
  or `COMMENT ON`.

- **Reports with `GROUP BY` and a subquery could show wrong numbers or wrong groups, in all versions up to 0.2.4,** without an
  error, if three things come together:
  - the query groups by an expression such as `month(o.d)`, also as `GROUP BY 1` or by its alias, and not by a plain column;
  - a subquery in it, in the select list, `HAVING` or elsewhere, uses the same expression over a column of its own that has the
    same name;
  - that column is written without its table.

  In `SELECT month(o.d), (SELECT count(*) FROM refunds WHERE month(d) = month(o.d)) FROM orders o GROUP BY month(o.d)`, every
  month counted all refunds.

  **What to check:** tables that such a query filled with `INSERT` or `CREATE TABLE AS`, or whose rows it changed or removed with
  `UPDATE`, `DELETE` or `MERGE`, and files written from one with `COPY`. Views and macros give the right results after the
  update; you don't need to create them again.

  **Until you can update:** write the column with its table, here `month(refunds.d)`. A lambda parameter with the name of the
  column has the same fault; give it another name.

- **A database opened from a web server, S3 or Azure could be missing its newest rows, in all versions up to 0.2.4,** without an
  error. The newest changes of a database are in a log beside it, `a.db.wal`, until a checkpoint. If the server refused that log,
  for example because it was overloaded, the database was opened without it. For addresses with parameters, such as
  `https://host/a.db?token=x`, the log was looked for at a wrong address and never found. Local files are not affected, and the
  files on the server were never changed.

  **Such a database now stops with an error, also when the server answers 403 (forbidden) for the log,** as in DuckDB. S3
  answers 403 for a log that doesn't exist if the key may not list the bucket, and for every signed link, so some databases
  that opened before no longer do. Give the key the right to list the bucket (`s3:ListBucket`). Instead of a signed link, use an
  `s3://` address with a secret, or download the file.

- **DuckDB could refuse, or read wrongly, some columns of files that PintailDB wrote, in all versions up to 0.2.4.** DuckDB 2.0
  stopped at BOOLEAN, TINYINT and UTINYINT columns with "Corrupted RLE segment: array offset is misaligned", and a filter on the
  values of a MAP column, such as `m['a'] = 5`, could leave out rows without an error. PintailDB itself reads these files
  correctly, so you only need to act if DuckDB opens them too.

  New files are right. The data in a file written before stays as it is until it is written again, with this version of
  PintailDB; a checkpoint or `VACUUM` doesn't do that:
  `ATTACH 'old.db' AS old (READ_ONLY); ATTACH 'new.db' AS new; COPY FROM DATABASE old TO new`. Comments and triggers are not
  copied; create them again in the new file.

- **Known fault: a subquery that aggregates a field of the outer query can give wrong numbers, in all versions up to this one,**
  without an error. `SELECT (SELECT sum(m.a)) FROM t`, where `m` is a STRUCT, UNION or MAP column of `t`, gives one row for each row
  of `t` instead of one row with the sum. `(SELECT count(*) FILTER (WHERE x > 2)) FROM t` has the same fault with ordinary columns,
  if only the FILTER or ORDER BY of the aggregate names a column of the outer query.

  Write the field as `m['a']`, and the condition as `count(CASE WHEN x > 2 THEN 1 END)`; both give the right result. A field in
  such a condition needs the brackets too. The fix comes with 0.3.0, as it makes queries errors that run today, among them `SELECT
  x, (SELECT sum(m.a)) FROM t`: with the aggregate in the outer query, `x` has to be in `GROUP BY`. DuckDB gives the same errors.

- **Known fault: an aggregate in a subquery can be taken for one of the outer query that is written the same way, in all versions
  up to this one.** It needs a subquery in a subquery: in `SELECT (SELECT sum(x) + (SELECT sum(x) FROM u)) FROM t`, the second
  `sum(x)` became that of `t`, which gives a wrong number or an error. Write the column of the inner aggregate with its table,
  here `sum(u.x)`; that gives the right result. The fix comes with 0.3.0.

### Fixes

- A `MERGE` that deletes rows of a table without constraints no longer loses its updates and the rows inserted later when the file is
  opened again, and checkpoints after it work ([#163](https://github.com/pintaildb/pintaildb/pull/163)).
- After a transaction that changed a table or its rows, later transactions no longer lose their changes to rows added since, and a
  checkpoint comes to an end ([#166](https://github.com/pintaildb/pintaildb/pull/166),
  [#175](https://github.com/pintaildb/pintaildb/pull/175)).
- In a correlated subquery of a query with `GROUP BY`, an expression over a column of the subquery's own is no longer taken for
  the same expression in the outer `GROUP BY`. This also holds for a table of the subquery that has the name of an outer one, for
  the parameter of a lambda, and for subqueries in subqueries ([#143](https://github.com/pintaildb/pintaildb/pull/143)).
- BOOLEAN, TINYINT and UTINYINT columns are stored so that DuckDB 2.0 can read them, and the statistics of MAP and UNION columns
  cover the whole table ([#156](https://github.com/pintaildb/pintaildb/pull/156)).
- A database on a web server, S3 or Azure is no longer opened without its log when the server refuses that log or doesn't answer,
  and the log of an address with parameters is found ([#158](https://github.com/pintaildb/pintaildb/pull/158)).

## 0.2.4

### Changes that may need attention

- **Writing to a database file could leave it unreadable, in all versions up to 0.2.3,** for PintailDB and for DuckDB, if the file
  is in the storage format of v1.0.0, v1.2.0 or v1.4.0 and has a view or macro with `UNION`, `EXCEPT` or `INTERSECT`. Files that
  DuckDB made are affected too. Files in the default format of this version are not. This version opens the damaged files, with
  all their tables; only the text of the view or macro is lost, and using it says so. Create it again with `CREATE OR REPLACE`.
  If DuckDB made the file, the old text is often still in it: before you write to the file again, look in a copy with
  `strings COPY.db | grep "CREATE VIEW"`.
- **Statements that use an attached database could read or change the wrong table, in all versions up to 0.2.3,** if the same name
  exists in both databases or as a temporary table. Everyone who uses `ATTACH` with a second database should update; sessions
  with one database are not affected. Until you can update: write every table with its database and schema (`shop.main.t`,
  `second.main.t`), and don't give a temporary table or a macro a name that an attached database uses. The update doesn't repair
  rows that were written to the wrong table or removed from it: check tables that you changed with such statements.
- **A database file with several schemas could fail to open again, in 0.2.3 and earlier,** with an error such as "Sequence with
  name s does not exist!", if a table uses a sequence, macro or type of another schema in a default, a check, a generated
  column or an index. The data is all there: this version opens such files, and you don't need to repair anything.
- **Filters that use a function of a LIST or MAP column could miss rows, in 0.2.3 and earlier,** without an error, for example
  `WHERE len(l) = 3`. It happens in tables of more than 122,880 rows if some rows have no list (NULL), and in Parquet files of any
  size, also without such rows. `DELETE` and `UPDATE` with such a filter left rows out. A `DELETE` can simply be run again after
  the update; check the rows that an `UPDATE` should have changed. Until you can update: write the filter as
  `len(coalesce(l, NULL)) = 3`.
- A statement whose names now mean two databases, where it wrote only one by mistake, can be an error: for example
  `SELECT nextval('s'), nextval('second.s')` with a sequence `s` in both, as one transaction can't write two databases.

### Fixes

- When a statement named an attached database, as in `second.t`, its other names were looked up in `second` first.
  `UPDATE second.w SET x = 'new' WHERE i IN (SELECT i FROM t)` read `second.t` instead of your own `t` and could change the wrong
  rows, and `SELECT abs(-1), second.f(1)` could call a macro `abs` of `second`. These names now follow the search path. One that
  is found nowhere else is still looked up in `second`
  ([#110](https://github.com/pintaildb/pintaildb/pull/110)).
- With a temporary table `t`, `INSERT INTO second.t`, `UPDATE`, `DELETE`, `TRUNCATE`, `ALTER TABLE` and `DROP TABLE` changed the
  temporary table, and so did appenders and triggers that write to such a table
  ([#110](https://github.com/pintaildb/pintaildb/pull/110)).
- Views and generated columns of an attached database could use a macro of the same name from your own database, and gave wrong
  results. They are computed when they are read, so they are right after the update
  ([#110](https://github.com/pintaildb/pintaildb/pull/110)).
- If a file has a schema `shop` and a database is also called `shop`, `shop.t` in a saved macro and `nextval('shop.s')` in a view
  could mean that database. They mean the file's own schema now
  ([#110](https://github.com/pintaildb/pintaildb/pull/110)).
- `PREPARE` of an `INSERT`, `UPDATE` or `DELETE` of a table of an attached database no longer fails with "schema does not exist"
  ([#110](https://github.com/pintaildb/pintaildb/pull/110)).
- A database file opens whatever the order of its schemas; the defaults, checks, generated columns and indexes of a table can use
  sequences, macros and types of any of them
  ([#115](https://github.com/pintaildb/pintaildb/pull/115)).
- A database file also opens if a macro or type that a table uses is gone, such as a temporary one. Only statements that need it
  fail, and say what is missing. If an index needs it, the file can only be read; `EXPORT DATABASE` and `IMPORT DATABASE` into a
  new file, without that `CREATE INDEX` in `schema.sql`, make it writable again
  ([#115](https://github.com/pintaildb/pintaildb/pull/115)).
- Views and macros with `UNION`, `EXCEPT` or `INTERSECT` are saved in full in files of older storage formats
  ([#112](https://github.com/pintaildb/pintaildb/pull/112)).
- A checkpoint checks that what it wrote of the tables, views and macros can be read before the file switches to it. If not, the
  file keeps its last state
  ([#112](https://github.com/pintaildb/pintaildb/pull/112)).
- `SHOW ALL TABLES` no longer fails if a view can't be used, for example because its table was dropped
  ([#112](https://github.com/pintaildb/pintaildb/pull/112)).
- Filters by a function of a LIST or MAP column with NULLs, such as `len(l) = 3` or `list_sum(l) > 0`, find all their rows. They
  could find none, also in Parquet files without NULLs, and DELETE and UPDATE with such a filter left rows out
  ([#127](https://github.com/pintaildb/pintaildb/pull/127)).
- `list_contains` and other searches in filters on a list column of a Parquet file find their rows where the lists have many NULL
  elements ([#127](https://github.com/pintaildb/pintaildb/pull/127)).

## 0.2.3

### Changes that may need attention

- **A crash or power cut during a checkpoint could leave a database file that doesn't open, in 0.2.2 and earlier,** if the
  checkpoint before it, in the same session, had made the file smaller. It is rare, but everyone who keeps data in a database
  file should update. A file that 0.2.1 or 0.2.2 left in this state can be opened with this version. Until you can update: close
  the database and open it again after you dropped a large table or deleted many rows.

### Fixes

- A database file no longer fails to open with "Corrupt database file" after a crash or power cut during a checkpoint, if the
  checkpoint before it, in the same session, had made the file smaller, for example after a large table was dropped. All that
  was committed is there ([#101](https://github.com/pintaildb/pintaildb/pull/101)).

## 0.2.2

### Changes that may need attention

- **Data could be lost or saved wrong, in all versions up to 0.2.1, where several connections of one program use a database at
  the same time.** Most of it needs a transaction or a streamed result that is open meanwhile, or a table with a `DEFERRED` key.
  Everyone who works that way, the server included, should update; see Fixes for what had to come together. One connection alone
  is not affected, and databases in memory only by the problems with `ALTER TABLE`, `COMMENT ON` and `DEFERRED` keys. Until you
  can update: don't run these two in a transaction while others write to the table, insert new rows before you delete or update
  others in the same transaction, don't drop or empty tables while a transaction or a streamed result is open, and let only one
  connection at a time write to a database that has a `DEFERRED` key.
- A transaction that changes both the rows of a table and its definition (`ALTER TABLE`, `COMMENT ON`) now reads the table into
  memory at its commit, if another connection made a checkpoint meanwhile.

### Fixes

- While a transaction or a streamed result was open, a large `INSERT` of another connection could write over rows that were still
  read, after their table was dropped, emptied or changed and a checkpoint ran. Queries then failed with "Corrupt database file"
  or returned wrong values, which later statements could save. Such an `INSERT` now writes elsewhere until nobody reads the old
  rows. A table was also affected if a transaction changed its rows and altered, renamed or commented on it, and committed after
  a checkpoint of another connection ([#88](https://github.com/pintaildb/pintaildb/pull/88)).
- Rows that a transaction inserted after a `DELETE` or `UPDATE` of the same table were missing after its commit, without an
  error, if another connection had changed the table meanwhile. Tables with a primary key were not affected
  ([#89](https://github.com/pintaildb/pintaildb/pull/89)).
- An `ALTER TABLE` or `COMMENT ON` in a transaction dropped, without an error, what other connections had committed to the table
  since the transaction started; in a database in memory, only if the transaction had changed rows of the table before that. Now
  their changes are kept. If the transaction changed rows of the table too, or others changed rows after the `ALTER`, its
  `COMMIT` fails with a transaction conflict and changes nothing: run it again. A `MERGE` or an
  `INSERT ... ON CONFLICT DO NOTHING` of others counts as a change even if it changed no row
  ([#90](https://github.com/pintaildb/pintaildb/pull/90)).
- In a database that has a table with a `DEFERRED` key, a statement that waited for another connection's and was then refused
  because of that key also took back what the other had just committed, in any table and without an error. Now it takes back
  only its own changes. And if another connection created the table while the statement waited, the key was not checked, so a
  duplicate could get in ([#87](https://github.com/pintaildb/pintaildb/pull/87)).

## 0.2.1

### Changes that may need attention

- **A crash or power cut at the wrong moment could leave a database file that doesn't open, in 0.2.0 and earlier,** and a power
  cut right after a large insert could lose its rows. Everyone who keeps data in a database file should update. Each checkpoint
  and each large insert waits for the disk once more, about 4 ms on a Mac and less on Linux. See Fixes.

### Fixes

- A process that is killed, or a power cut, in the middle of a checkpoint no longer can leave a database file that doesn't open
  ("computed checksum ... does not match stored checksum"). Such a file now opens with everything that was committed. A
  file that an earlier version left damaged still does not open
  ([#52](https://github.com/pintaildb/pintaildb/pull/52)).
- After a crash, opening a database whose log has a large insert behind smaller ones could write over the rows of that insert:
  a second crash during that opening then lost them, or gave an error
  ([#52](https://github.com/pintaildb/pintaildb/pull/52)).
- A power cut right after a large `INSERT`, `COPY` or `CREATE TABLE AS` was confirmed could lose its rows or leave a file with
  damaged blocks. Such a commit now waits until its rows are on the disk
  ([#52](https://github.com/pintaildb/pintaildb/pull/52)).
- A filter such as `kind = 3 OR text::INTEGER = 4`, whose first part keeps the cast away from texts that are no numbers, no longer
  gives a conversion error. It did when every part was `= constant`
  ([#48](https://github.com/pintaildb/pintaildb/pull/48)).
- **Remote files:** a read from S3 or a web server that gets stuck no longer holds up its query until `http_timeout` (30 seconds): if
  nothing arrives for 5 seconds, or next to nothing while other reads go on, it is sent again for the part that is missing.
  `http_retries` limits how often
  ([#49](https://github.com/pintaildb/pintaildb/pull/49)).

### Performance

- A filter `column NOT IN (...)` with many constants no longer takes longer with each constant
  ([#45](https://github.com/pintaildb/pintaildb/pull/45)).
- Filters that compare two columns of dates, timestamps or integers with each other, such as `shipped < received`, are faster
  ([#44](https://github.com/pintaildb/pintaildb/pull/44)).
- DOUBLE and FLOAT columns of evenly spaced decimals, such as prices in steps of 0.05, take much less space in a database file: a
  column with the numbers 0.0, 0.1, 0.2 and so on is about a quarter of its size before
  ([#37](https://github.com/pintaildb/pintaildb/pull/37)).

## 0.2.0

### Changes that may need attention

- **Deeply nested queries could end the whole process, in 0.1.5 and earlier,** also a server's: a few hundred subqueries in each
  other were enough. They run now, or give an error. Servers that run queries of users they don't trust should update. See
  Fixes.
- **Breaking:** `time_bucket` can give another type than before, a text as its third argument is no longer ignored, and an
  infinite date with an infinite origin gives NULL. See Breaking changes.
- **Remote files:** queries of S3 and other stores fail less often when the store asks for fewer requests, and read Parquet files
  faster with few threads. See Fixes and Performance.
- **Notebook:** browsers can open the server's notebook with `[tls]` on, which failed in every version before. See Fixes.

### Breaking changes

- `time_bucket` with an origin of another type gives the type that both cast to, as in DuckDB: a DATE with a TIMESTAMP as
  its origin gives a TIMESTAMP, and either with a TIMESTAMPTZ a TIMESTAMPTZ. Before, a DATE stayed a DATE and lost the
  origin's time
  ([#13](https://github.com/pintaildb/pintaildb/pull/13)).
- `time_bucket` no longer ignores a text as its third argument. After a DATE or TIMESTAMP, a constant text is an error, so
  write `DATE '2024-01-01'` for an origin; a column of texts names time zones, which need `LOAD icu`
  ([#13](https://github.com/pintaildb/pintaildb/pull/13)).
- `time_bucket` of an infinite date or timestamp with an infinite origin gives NULL, as in DuckDB. Before, it gave the
  infinity ([#13](https://github.com/pintaildb/pintaildb/pull/13)).

### New features

- Workers (experimental): when a worker dies, the part of a query that it ran runs again on the workers left, or in the
  server when none is left, where the query failed before. It still fails if rows of that part were already passed on
  ([#16](https://github.com/pintaildb/pintaildb/pull/16), [#31](https://github.com/pintaildb/pintaildb/pull/31)).
- Workers (experimental): `network_gbps` in `[cluster]` tells the server how fast the network between its workers is. On one
  slower than the default of 10 Gbit/s, it then keeps queries that the workers would only make slower, as far as it can
  estimate that
  ([#27](https://github.com/pintaildb/pintaildb/pull/27)).
- Workers (experimental): the server expects files on S3 and other remote stores to be read at a speed of their own, measured,
  and no longer as fast as a local disk, so more of the queries that several machines run faster go to the workers.
  `storage_gbps` in `[cluster]` tells it how much one machine gets from the store
  ([#38](https://github.com/pintaildb/pintaildb/pull/38)).
- The server's Docker image starts without a configuration file: `docker run` gives a server with the notebook and the user
  `pintaildb`, whose password is `PINTAILDB_PASSWORD` or a random one that the log shows
  ([#25](https://github.com/pintaildb/pintaildb/pull/25)).

### Fixes

- Queries of S3 and other remote files fail less often when the store asks for fewer requests (`SlowDown`, 503 or 429):
  such a request is sent again up to five times more, after a random wait and no sooner than the store asks for. A query
  that is stopped, or has its rows, no longer waits for its requests
  ([#32](https://github.com/pintaildb/pintaildb/pull/32)).
- Remote files (HTTP, S3 and others) no longer hang when one of a server's addresses does not answer: the next address is
  tried after a quarter of a second. The notebook's webhook and the server's OIDC key requests do the same
  ([#6](https://github.com/pintaildb/pintaildb/pull/6)).
- `time_bucket`, and `range` and `generate_series` with an INTERVAL, take TIMESTAMP_S, TIMESTAMP_MS and TIMESTAMP_NS too, and
  give TIMESTAMPs. Before, they failed ([#7](https://github.com/pintaildb/pintaildb/pull/7)).
- `date_trunc` of a TIMESTAMP_NS rounds to microseconds first, as in DuckDB: a value less than half a microsecond before
  midnight now truncates to the next day ([#7](https://github.com/pintaildb/pintaildb/pull/7)).
- `COPY ... TO` could overwrite a database file, or its log, that another database of the same process had open, and with
  Parquet or Avro even the connection's own. Such a `COPY` is an error now, and so is one with `OVERWRITE` into a folder
  that has an open database file in it ([#10](https://github.com/pintaildb/pintaildb/pull/10)).
- `COPY ... TO` a CSV file with `DATEFORMAT` or `TIMESTAMPFORMAT` writes infinite dates and timestamps as `infinity` and
  `-infinity`. Before, it wrote a date such as `11/07/5881580`
  ([#15](https://github.com/pintaildb/pintaildb/pull/15)).
- `COPY ... TO` a JSON or GeoJSON file with `DATEFORMAT` or `TIMESTAMPFORMAT` writes infinite dates and timestamps as
  `infinity` and `-infinity` too. Before, it wrote a date such as `11/07/5881580`
  ([#26](https://github.com/pintaildb/pintaildb/pull/26)).
- GeoJSON files have TIMESTAMP_S, TIMESTAMP_MS and TIMESTAMP_NS values, and those inside maps and unions, in the format given,
  and a geometry inside a map as GeoJSON. JSON files have the format inside unions, and for all timestamps in maps
  ([#26](https://github.com/pintaildb/pintaildb/pull/26)).
- With `icu` loaded, GeoJSON files have a TIMESTAMPTZ with a format in the session's time zone, as JSON files do. Before, it was
  in UTC ([#26](https://github.com/pintaildb/pintaildb/pull/26)).
- Stop and `max_execution_time` end a query with a window such as `skewness`, `kurtosis` or a user-defined aggregate over
  wide frames at once. Before, it could go on for several seconds
  ([#12](https://github.com/pintaildb/pintaildb/pull/12)).
- With `[tls]` on, browsers can open the server's notebook. In 0.1.5 and earlier, the TLS handshake failed
  ([#23](https://github.com/pintaildb/pintaildb/pull/23)).
- `dbgen` and `dsdgen` leave nothing behind when they fail or are stopped outside a transaction: new tables go, and tables
  that were there keep their old rows. Before, the tables and part of the rows stayed
  ([#29](https://github.com/pintaildb/pintaildb/pull/29)).
- `CALL dbgen(catalog = 'a')`, and `dsdgen` too, writes to the attached database as other statements do: a `ROLLBACK` undoes
  it, and its rows are in the file's log at once. Before, neither was so
  ([#29](https://github.com/pintaildb/pintaildb/pull/29)).
- Deeply nested queries (subqueries, views over views, `UNION`s, `CASE`s) no longer end the process: they run, or past
  `max_expression_depth` levels (1000 by default) they give an error, and so does a query with 100,000 parentheses
  ([#35](https://github.com/pintaildb/pintaildb/pull/35)).

### Performance

- Parquet files on S3 and other remote stores are read with more requests at once where that is faster: PintailDB finds out
  while it reads how many the connection can take
  ([#34](https://github.com/pintaildb/pintaildb/pull/34)).
- `strftime` is about 5 to 10 times as fast: counting 31 million taxi rides by `strftime(pickup, '%Y-%m')` takes 0.1 instead of
  0.9 s at 8 threads ([#8](https://github.com/pintaildb/pintaildb/pull/8)).
- `COPY ... TO` a CSV file is 1.5 to 6 times as fast for dates and timestamps with a format, and for TIMESTAMPTZ, TIME,
  INTERVAL, UUID, HUGEINT, lists, structs and maps. Casts of lists, structs, maps, intervals and UUIDs to VARCHAR are
  faster too ([#15](https://github.com/pintaildb/pintaildb/pull/15)).
- `COPY ... TO` a CSV file, and casts to VARCHAR, write a DOUBLE with many digits in about half the time and a FLOAT in about two
  thirds ([#24](https://github.com/pintaildb/pintaildb/pull/24)).

### Documentation

- The server's image has a description on [Docker Hub](https://hub.docker.com/r/pintaildb/pintaildb-server): how to start it,
  connect to it, turn on TLS and upgrade it. Every release updates it
  ([#19](https://github.com/pintaildb/pintaildb/pull/19)).
- The documentation site has a blog, at [/blog/](https://pintaildb.github.io/pintaildb/blog/). The site is published on every
  merge to `main`, so a post goes live as soon as it merges ([#198](https://github.com/pintaildb/pintaildb/pull/198)).

## 0.1.5

### Changes that may need attention

- **Tables could be lost, in 0.1.0 to 0.1.4,** when several connections of one process attached and detached the same
  database file at the same time, mostly without an error. Programs that do so should update. See Fixes.
- **Breaking:** a process can no longer open a database file that it has open already, unless both only read it. See
  Breaking changes.

### Breaking changes

- Opening a database file that the same process has open already is an error now, unless both only read it. Before, it gave
  a second database that could damage the file. Open it once and make several connections from that `Database`; in the C
  API, open it through the instance cache. Python's `connect` does this already. An `ATTACH` of a file that is still
  being detached can fail, so try again
  ([#5](https://github.com/pintaildb/pintaildb/pull/5)).

### New features

- `pintaildb notebook --listen ADDRESS` lets other computers open the notebook without an ssh tunnel. The link's token is
  still needed, but nothing is encrypted, so use it only on networks you trust. In Python: `pintaildb.notebook(listen=...)`.
- `pintaildb notebook --stop-after 2h` stops the server when nobody has used the notebook for that long. A running cell
  or changes that wait to be committed keep it going. In Python: `pintaildb.notebook(stop_after="2h")`.
- The notebook shows an open transaction in its header, with **Commit** and **Roll back**, and warns before a restart
  loses changes. Its **Tables** panel and completion list temporary tables and views too.
- Started over ssh, `pintaildb notebook` prints the `ssh` command that opens it on the computer you connected from.

### Fixes

- Tables could be lost, mostly without an error, when several connections of one process attached and detached the same
  database file at the same time. An `ATTACH` while the file is still being detached now fails
  ([#5](https://github.com/pintaildb/pintaildb/pull/5)).
- Statements on other connections, such as `INSERT`, `CREATE` or `COMMIT`, no longer wait while a streamed result is open
  and not read to its end. A `CHECKPOINT` after an `UPDATE` that such a result doesn't see is refused.
- A damaged compressed text column is always reported as corrupt. Before, a query that read only rows before the damage
  gave a result without an error.
- Date functions such as `hour`, `date_part`, `date_trunc`, `date_diff` and `strftime`, and adding an INTERVAL, gave wrong
  results or an error for `infinity` and `-infinity` of the types TIMESTAMP_S, TIMESTAMP_MS and TIMESTAMP_NS. They now
  give NULL or keep the infinity, as for TIMESTAMP ([#3](https://github.com/pintaildb/pintaildb/pull/3)).

### Performance

- `hour`, `minute`, `second`, `millisecond` and `microsecond` of a TIMESTAMP are faster: a filter and average by hour over
  31 million taxi rides takes 15% to 19% less time.
- Queries over `UNION ALL` read only the columns they use, and run its branches side by side below an aggregate. Below a
  `GROUP BY`, they no longer keep all rows in memory, nor fail above 2 GiB of them.
- Reading and filtering text columns with several threads takes less time and memory: for the strings of TPC-H's
  `customer` table, 4.7 instead of 13.0 ms at 8 threads.
- A Parquet text column that a filter and the query both cast, such as `ts::TIMESTAMP`, is converted once for each row.
- A function of a Parquet column that a filter and the query both use, such as `strftime(ts, '%Y-%m')`, is worked out
  once for each row ([#4](https://github.com/pintaildb/pintaildb/pull/4)).
- A `GROUP BY` with many groups copies its counts and sums less, and shares its tables between threads also for `min` and
  `max` of FLOAT, DOUBLE, BOOLEAN and INTERVAL.
- With workers (experimental), all of them read a table filtered by an `IN` list of five or more constants, not just one.

## 0.1.4

### Changes that may need attention

- **Confirmed commits could be lost after a failed write to the log, in 0.1.0 to 0.1.3:** if writing the log (`.wal`)
  failed partway, for example on a full disk, and the program went on, later commits were reported as done but could be
  missing after the database was opened again, or it did not open at all. Killing the process does not cause this. Now
  the database takes no more statements after such a failure until it is opened again. See Fixes.
- **Wrong results in 0.1.0 to 0.1.3, with database files of a storage version before 2.0:** filters on a text column
  could miss rows, also in `DELETE` and `UPDATE`, which may have to be run again. If such a file was raised to 2.0 and
  written to, its statistics may be wrong until you run `CHECKPOINT` on it once with this release. See Fixes.
- **Several connections of one process, in 0.1.0 to 0.1.3:** queries beside a large `INSERT` could count rows twice or
  miss some, and queries just after an `UPDATE` could miss the changed rows. In rare cases, a `CHECKPOINT` beside
  statements that added more than 614,400 rows to a table, together or alone, made part of that table unreadable. See
  Fixes.
- **Wrong results in 0.1.0 to 0.1.3:** `min` and `max` of a text column in a database file could give a cut-off text. See
  Fixes.
- **Security, in 0.1.0 to 0.1.3:** preparing a statement could show the columns of a file that only another database's
  credentials may read. Servers with `external_access = true` are affected, and applications that use several databases
  or credentials on one thread. See Server.
- **Breaking, for servers with `external_access = true`:** clients can't give credentials for remote files any more. See
  Server.

### Attached databases and storage

- `pintaildb_damaged_rows()` and the `SKIP_DAMAGED_ROWS` option of `ATTACH` help with tables that a `CHECKPOINT` of
  0.1.0 to 0.1.3 made unreadable ("Corrupt database file: block ... is past the end of the file", see Fixes). The
  function lists the row groups with lost values, their row ids and the columns that are lost. The other columns of
  those rows can still be read by naming them. `ATTACH 'old.db' AS old (READ_ONLY, SKIP_DAMAGED_ROWS)` leaves those row
  groups out, so that `COPY FROM DATABASE old TO new` saves the rest, and gives the rows left out as its result, with
  how many of them the write-ahead log changes. It also opens a file whose log has an `UPDATE` of such a table. The lost
  values can't be recovered: they were not written to the file, or nothing in it says for certain where. The damaged
  file stays as it is, and without the option reading the table is an error as before.

### Server

- **Breaking, for servers with `external_access = true`:** clients can't give credentials for remote files any more;
  those come only from the server's configuration. `CREATE SECRET`, `DROP SECRET`, the settings with keys, tokens,
  headers or proxy passwords (`s3_access_key_id`, `s3_secret_access_key`, `s3_session_token`, `extra_http_headers`,
  `http_proxy_username`, `http_proxy_password`, `azure_storage_connection_string`, `azure_credential_chain`,
  `azure_proxy_user_name`, `azure_proxy_password`) and URLs with a password or a signature are refused over Postgres,
  Flight SQL and the notebook (SQLSTATE 42501). Statements read remote files anonymously: private files in S3, Google
  Cloud Storage, R2, Azure and on web servers can't be read with SQL on a server, but for the folders that
  `[[remote_files]]` lists (next point). Remote `[[databases]]` open as before.
  The shell, Python, the C API and embedded databases are unchanged; an application can have the same with
  `Database::refuse_client_credentials`.
- `[[remote_files]]` in the server's configuration lists folders on object storage (`paths`) that the statements of some
  databases (`databases`) may read with the server's own keys, those of `[s3]`, `[r2]`, `[gcs]` or `[azure]`. There are
  none by default. The files can be read and not written, users never see the keys, and their settings, such as
  `s3_endpoint`, don't count there. It works with `external_access = false` too: statements then read those folders and no
  other file. Applications have it as `Database::grant_remote_files`.
- Security: with `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` in a server's environment, which `[s3]` takes its keys
  from, any user could show them after `LOAD httpfs`, and with `external_access = true` read files with them. So could they
  use the secrets stored in the server account's home folder. Neither is possible now. If a server ran like that, with
  users who should not have its keys, replace the keys.
- Security, in 0.1.0 to 0.1.3: preparing a statement read the columns of the files it names with the settings and
  credentials of whatever statement had run last on the same thread, also one of another database. So a user could learn
  whether a file that only another database's secrets may read exists, and the names and types of its columns; of a CSV
  file without a header that can be its first line. Running the statement used the user's own access, and gave no rows.
  Affected are servers with `external_access = true` (not the default) whose connections have secrets or keys of their
  own, and applications that prepare statements of several databases, or with different credentials, on one thread:
  upgrade them. Until then, set `external_access = false` on such a server. A prepared statement now uses its own
  connection's settings and credentials. Preparing `SELECT * FROM 's3://...'` also no longer fails now and then on a
  busy server.
- A statement that can't be prepared and returns rows, sent over Postgres' extended protocol as most drivers do, now
  fails with the reason. Before, the client got rows without their columns ("DataRow field count does not match the
  number of columns"). Such an error, also of a statement with parameters, now aborts an open transaction as Postgres
  does, so a `COMMIT` after it keeps nothing, and it counts in `/metrics` and the audit log. A text with nothing but a
  comment is an empty query.
- Workers (experimental): with a `[cluster]` section, a server sends the queries of files that it expects to take longer
  than `target_ms` to worker processes (`pintaildb-server worker`), on its machine or, with TLS, on others. Workers
  need no keys: they read S3 with URLs that the server makes for each object. On a
  server these are the folders of `[[remote_files]]`, and objects that everyone may read.
  `EXPLAIN` shows how many workers a query runs on, and why, and `/metrics` counts them.
- Each release publishes the image of `pintaildb-server` to Docker Hub as `pintaildb/pintaildb-server:<version>` (and
  `:latest`), for `linux/amd64` and `linux/arm64`. The image now has the notebook's web app in it, opens the notebook
  on port 8766 (`[notebook]` in its configuration), and keeps the notebooks in `/var/lib/pintaildb/notebooks`, in the
  data volume. Before, an image built from the `Dockerfile` served only the page that says how to build the web app.

### Notebook

- **Restart the session…** in the notebook's **⋯** menu gives the cells a new connection without stopping the server:
  settings, temporary tables and an open transaction are gone, the database stays. **Restart and run all** then runs
  every cell from the top.
- The Inputs panel: the panel on the right has an **Inputs** tab beside **Tables**, with every input of the notebook
  as a card to set, and **+ New input** to make one with a label, a help line and, for a number, a range. An input
  made there shows in the panel alone unless asked to be a cell too; a cell's **⋯** moves one there, and a card's
  back. **Add an input $name** on a cell opens the form, the kind guessed from the SQL. `--set` refuses a number
  outside the input's range.
- **History…** in the notebook's **⋯** menu shows earlier versions of a notebook, what changed since each, and restores
  one. Versions are kept as you edit: every 5 minutes or so, before a cell is dropped, and before you save over a change
  someone else made.
- Deleting a notebook moves it to the **Trash**, under the list of notebooks, from where it can be restored for 30 days;
  the message after a delete has an **Undo**. Versions and trash are in `.pintaildb-notebook`, a hidden folder of the
  notebook folder.
- **Stop the notebook server…** in the notebook's **⋯** menu and in Commands stops `pintaildb notebook` from the page,
  with no Ctrl+C in the terminal. It asks first and saves the open notebook. `--no-stop` turns it off for a server that
  others use too (in Python, `pintaildb.notebook(no_stop=True)` and `con.notebook(no_stop=True)`), and the notebook of
  `pintaildb-server` never has it.
- Stopping the notebook, with Ctrl+C too, waits at most about 10 seconds for a request that can't be interrupted, and
  ends the runs still queued.

### Python

- A SQL query that names a frame (`con.sql("SELECT * FROM fr")`) on the frame's own connection no longer hangs. The
  frame is read as its query, as a relation is. On its own connection it is made SQL on another connection to the
  database, so it doesn't see that connection's temporary tables or uncommitted changes.

### Object storage

- Azure globs (`az://`, `azure://`, `abfss://`) are listed as the query needs files, as S3's are: a query with a `LIMIT`
  may list only the first page. A filter on their partitions (`WHERE year = 2025`) leaves the other directories out of
  the listing under the same conditions as for S3 (see the next entry). They were listed whole before the query started.
- A filter on the partitions of an S3 glob (`WHERE year = 2025`) lists only the directories it allows, or skips over the
  others' files, when the types of the partitions are known before every file is listed (see the entry on `LIMIT`
  below), for example with `hive_types = {'year': 'INTEGER'}`. It listed the whole glob. `EXPLAIN` then shows how many
  files are read, without how many there are in all. Files in the directories left out are not checked for other
  partitions than the first file's.
- `union_by_name = true` reads the columns of the files on all of the query's threads, and starts while an S3 glob is
  still being listed. It read them one file after another.
- A query with a `LIMIT` over a partitioned S3 glob lists only the pages it needs when the types of the partitions are
  known: `hive_types` gives them, `hive_types_autocast = false`, or, with `hive_partitioning = true`, their values are
  found to be text. A file whose partitions differ from the first one's is then an error only if the query comes to it.
- `EXPLAIN ANALYZE` shows the requests a query sent over HTTP and to S3, R2 and Google Cloud Storage: how many of each
  method, retries included, and the bytes received and sent. The box appears from a connection's first such request on.
- `SET azure_http_stats = true` makes `EXPLAIN ANALYZE` show how many requests the query sent to Azure, by method, and
  the bytes received and sent. The setting had no effect.
- Azure requests go through an HTTP proxy: `azure_http_proxy` with `azure_proxy_user_name` and `azure_proxy_password`, or
  a secret's `HTTP_PROXY`, `PROXY_USER_NAME` and `PROXY_PASSWORD`. Setting one was an error. The `HTTP_PROXY` environment
  variable, which Azure requests ignored, is now used for them too.
- The HTTP log hides of Azure requests what `azure_http_logging_redact_query_params` and
  `azure_http_logging_redact_headers` name, and shows the rest. `azure_http_logging = false` leaves them out, and requests
  that sign in are never logged. These settings had no effect.
- Remote files read by `read_parquet`, `read_csv`, `read_json`, `read_text` and `read_blob` are kept in the
  external file cache, as C++ keeps them: reading the same S3 or HTTP file again sends no GET while its ETag is
  unchanged, and `pintaildb_external_file_cache()` lists its blocks. Before, only local files could be cached.
  `enable_external_file_cache = false` turns it off.
- The first read of a remote Parquet file sends two requests fewer: the checks of its footer asked the server for the
  footer again, and now use what was already read. Over a slow connection, a query on a small file took about twice
  as long as it had to.
- Filters on remote Parquet files send far fewer requests. A bloom filter is read with one request, also for an `IN`
  list and again for `EXPLAIN ANALYZE`, where it took two for each value looked up. A filter that uses a file's page
  index sends no request for the header of each page it reads: on a file of 11 MB that was about 400. `strlen` of a
  column, `parquet_metadata`, `parquet_schema` and `parquet_file_metadata` no longer ask for the footer again.
- The bloom filters of a column that are next to each other in a remote Parquet file are read together, as C++ reads
  them, divided among the threads of the query: with one thread, a lookup in a file of 10 row groups sends 2 requests,
  not 11. `parquet_page_index` reads the page index with one request. With `enable_external_file_cache = false`, a long
  footer is read once, and `EXPLAIN ANALYZE` of a query plans it, and opens its files, once.
- With `validate_external_file_cache = 'NO_VALIDATION'`, a remote file whose blocks are in the external file cache
  is not opened at all, as in C++: reading it again sends no HEAD and no GET. Its size and modification time are
  those it was cached at, and a change on the server is not seen until the blocks leave the cache.
- The external file cache follows what HTTP and S3 servers say of caching (`Cache-Control`, `Expires`), as C++ does:
  a file without an ETag or `Last-Modified` is kept while the server says it is fresh (before, every query read it
  again), and an answer marked `no-store`, `no-cache` or `private`, or one that varies by a header in
  `extra_http_headers`, is not kept. Setting `enable_external_file_cache = true`, or `validate_external_file_cache =
  'NO_VALIDATION'`, ignores what servers say.
- Remote database files (`ATTACH 's3://…'` or `http(s)://`) can keep their blocks in a local disk cache, so a
  database read again, also by a later process, reads them from disk instead of the network:
  `SET remote_block_cache_directory = '/path'` turns it on (off by default), and `remote_block_cache_max_size`
  (10 GB by default) limits it, deleting the blocks of the files used least recently. A changed file is read afresh.
  The server's `[remote_block_cache]` section (`directory`, `max_size`) does the same for its remote databases, so a
  restarted server does not read them from object storage again. The database's write-ahead log is kept there too,
  and read again only when it changed. `pintaildb_remote_block_cache()` lists what the cache holds.
  Several processes may share the folder: `remote_block_cache_max_size` is the limit of all of them together.
- The server reads its `[s3]` `credentials_file` again when S3 refuses its keys, so session tokens that expire can be
  replaced without a restart. In Rust, `Database::open_remote_with` does this with a function of your own.
- The server reads databases on Cloudflare R2, Google Cloud Storage and Azure with sections of their own: `[r2]`,
  `[gcs]` and `[azure]`. On Azure it can use its managed identity. A credentials file that was replaced is read again
  when the store refuses the old credentials.
- `allow_remote_paths = false` keeps the statements of the server's users from Azure paths too. Before, it allowed them.
- What is wrong with a server's credentials file is said by its line. The message quoted the line, with the key in it.
- Opening a remote database read-only with keys that the store refuses gives the store's error. It said that the
  database does not exist.

- A remote file that changed during a query is no longer read from another handle's whole download of the new
  version: a handle that opened the old version gets C++'s error (`Cached contents of file "..." do not match the
  version captured when it was opened`), checking the ETag, and for GCS the generation. The full download after a
  server ignores a range request asks for the ETag the file was opened with and checks it.

- The files an S3 glob finds are read in the region S3 redirected the glob's listing to, as C++ reads them, rather
  than each one sent to the configured region first: a glob of files in another region than `s3_region` costs one
  redirected request, not one more for each file. A file read alone and redirected keeps its region in the database's
  metadata cache (`enable_http_metadata_cache`), so a later query starts there.
- C++'s warnings go to the log (`enable_logging`): `Read S3 file "…" from incorrect region …` and `Ran S3 glob "…"
  from incorrect region …` when S3 redirects a read or a glob's listing, and `S3 throttled listing requests for glob
  "…" - reducing concurrent list requests from N to M` when a glob lists fewer directories at once. With
  `warnings_as_errors` they are errors.
- An `http(s)://` server that answers a range request with the whole file has the file downloaded once for the
  query: every handle of it in the query reads that copy, and a handle opened after sends no HEAD, where before each
  handle asked again. The log says `Falling back to full file download for file '…'`. With
  `auto_fallback_to_full_download = false` it is C++'s error (`Content-Length from server mismatches requested
  range …`), and so it is for S3 files, which C++ never reads that way; a whole file of another size than its HEAD
  said is C++'s error too.
- `glob(...)` finds its files as the query runs, a page of an S3 listing at a time, as C++ does: `SELECT * FROM
  glob('s3://bucket/**') LIMIT 10` lists only the first page of a large bucket, where it listed the whole bucket at
  bind. `read_parquet` and the other readers still list a glob whole. EXPLAIN shows `glob(...)`, and a table function
  a client registered, as a box named after the function with a `Function:` line, as C++ does, where it was
  `Table Scan`.
- `read_parquet` of a glob binds on its first file and finds the rest as the scan comes to them, as C++ does:
  `SELECT * FROM read_parquet('s3://bucket/**/*.parquet') LIMIT 10` lists the first page of the bucket, where it
  listed the whole bucket before the first row. A hive-partitioned glob,
  `union_by_name`, and a scan on several threads still list every file.
- `read_csv` and `read_json` of a glob find their files the same way: the bind reads the first file and the few more
  it samples for the schema (`files_to_sniff`, `maximum_sample_files`), and `SELECT * FROM
  read_csv('s3://bucket/**/*.csv') LIMIT 10` lists only the first page. `read_json` takes a file as GeoJSON when the
  first file's name says so, as C++ does, where any file's name did.
- A `read_parquet` scan of an S3 glob on several threads reads files while the glob is still listed, as C++
  does. Before, it listed the whole glob and read every file's footer before its first row.
- `read_csv` of several files reads them on several threads, a file each, as C++ does; before, it read them one
  after the other on one thread. Rows come in the order of the files, and an error is that of the first bad file, as
  on one thread. A CSV or JSON scan of an S3 glob on threads reads files while the glob is still listed; a JSON scan
  of such a glob no longer reads every file into memory first.

### Performance

- Every part of a DATE column (`week`, `dayofweek`, `epoch`, `date_part('isoyear', d)`, ...), `last_day`, `monthname` and
  `dayname`, also of timestamps, `date_diff` of dates and `date_sub` of dates and timestamps work on whole vectors, where
  they made a general value of each row. Revenue and count of TPC-H SF10 `lineitem` by a function of
  `l_shipdate`, at 8 threads on an M1 Pro: `week` 450 to 148 ms, `dayofweek` 374 to 69 ms, `epoch` 472 to 205 ms,
  `last_day` 370 to 104 ms, `monthname` 743 to 81 ms, `date_diff` in days 1189 to 179 ms.
- Queries clear less memory that they then write over: the results of arithmetic, number casts and packed text keys, the
  rows of a GROUP BY's table and long texts go into memory as it is. TPC-DS Q4 at SF1 takes about 3% less time on
  8 threads, Q78 about 2%.
- Comparing, grouping and joining on `INTERVAL` and `TIMETZ` values works on whole vectors instead of one value at a time,
  for example `WHERE dropoff - pickup < INTERVAL 3 HOUR`, and `date_diff` in hours, minutes, seconds and milliseconds
  takes less time.
- `date_trunc` of a DATE column works on the days of a whole vector, as it did on timestamps, where it made a general
  value of each row. Revenue and count of TPC-H SF10 `lineitem` by `date_trunc('month', l_shipdate)`, at 8 threads on an
  M1 Pro: 1383 to 239 ms; by week 1150 to 169 ms, by year 1227 to 261 ms.
- Casts to `VARCHAR` of numbers, `BOOLEAN`, dates, times, timestamps, `INTERVAL`, `UUID`, `ENUM`, `BLOB` and `BIT`, and
  `||`, `concat` and `concat_ws`, work on whole columns instead of one value at a time.
- Adding intervals to dates, times and timestamps, or taking them away, arithmetic of intervals, `to_days` and the like,
  and dates with days work on whole columns too, and `min` and `max` of `INTERVAL`s no longer make a key of each row.
- `min` and `max` of `DOUBLE`, `FLOAT`, `BOOLEAN`, `INTERVAL` and `VARCHAR` with many groups keep the values themselves
  rather than a key and a value apart for each group.
- An inner join on a text key that is unique on a build side of up to 65,536 keys looks each probe row up as it
  is read, as one on an integer key does.
- Dates become years, months and days, and these dates, without a branch that depends on the date, so that adding
  months to timestamps in no order is faster.
- Intervals are compared by their length in microseconds, without the divisions that normalize them: comparing,
  `min` and `max` of intervals are faster.
- `min` and `max` of texts keep those of up to 30 bytes without an allocation for each group in each thread, and the
  first longer one of each group in an allocation for many: with many groups on several threads, these took most of the
  time.
- Joins that spill to disk copy the strings of the build rows they keep once instead of twice, and the rows a join gives
  are listed without growing the lists for each vector. `strlen` and `octet_length` read the lengths of a whole column
  from its strings' headers.
- A join on several threads takes less time to build from many rows: each thread keeps its rows in blocks, rather than
  in columns that are copied each time they grow.
- A GROUP BY with many groups on several threads takes less time: the threads that put the groups together read what
  each thread summed where it is, rather than copies of it by partition. With the change above, TPC-DS Q78 at SF1 takes
  about 5% less time on 8 threads.
- A scan without a filter of a table with fewer row groups than twice the threads takes less memory: each thread reads
  its own part of a row group, where one decoded the whole group and kept it for the others. The parts start where the
  segments of the longest strings do, so that their dictionaries are not decoded twice. Reading `ps_comment` of TPC-H
  SF1 at 8 threads peaks at 67 MiB instead of 201, and `DISTINCT ON (ps_partkey) *` of `partsupp` at 137 MiB instead of
  240 (the C++ baseline: 132), as fast or faster.
- `epoch_ms`, `epoch_us` and `epoch_ns` of dates and timestamps work on whole vectors instead of one value at a time, and
  text of the form `YYYY-MM-DD HH:MM:SS` casts to a timestamp without going through the parser of all forms.
- Workers (experimental) run more of a query: where rows are gathered in one place in the middle of it, as for a
  scalar subquery or an input of a join that can't be split, that part goes to the workers too, which the server
  ran itself before. Parts that read the rows of a materialized CTE or of a correlated subquery's outer side go to
  workers with those rows, up to 32 MiB of them.
- Where one `GROUP BY` reads the result of another (`count(DISTINCT x)` with other groups, for example), the columns that
  both group by stay compressed between them. Before, the inner one restored them and the outer one compressed them
  again, as C++ does. TPC-H Q16 at SF1 takes 5% fewer instructions on one thread and 4% fewer
  on 8, and about 6% less time on one thread, on x86-64 Linux.
- `UNNEST` gives out its rows a vector at a time and copies the elements in their own type, where it made all rows of
  an input chunk at once as general values. Unnesting 4096 lists into 8.6 million rows and adding them up takes 35 MB
  and 0.04 s instead of 302 MB and 0.40 s, on x86-64 Linux.
- `CREATE TABLE ... AS` whose rows come from one thread, which includes tables of fewer than about 120,000 rows, moves
  them into the table instead of copying them while it still holds them: 200 MB of strings of 8 kB take a peak of
  231 MB instead of 422 MB.
- Consecutive rows that repeat one long string, as after an `UNNEST` or a join, share one copy of it where a query or a
  table stores them, rather than a copy each. On x86-64 Linux, a table made of 400 MB of such rows peaks at 36 MB
  instead of 793 MB, a query that joins and counts them at 39 MB instead of 989 MB, and a join with a
  `count(DISTINCT ...)` of a struct beside another aggregate at 37 MB instead of 416 MB.
- `count(DISTINCT ...)` beside other aggregates, of an argument that can differ from one evaluation to the next
  (`random()`), makes the keys of long strings 128 rows at a time, not those of a whole chunk: 245 to 139 MB for 2000
  strings of 60 to 100 kB.
- Operators that gather rows into new vectors (small chunks put together, the build side of a hash join, collected
  rows) no longer zero the vectors first, and a grouped aggregate sizes its partitions without looking at each row.
  TPC-DS at 8 threads on x86: Q78 5% fewer cycles and 5% less time, Q4 3% fewer cycles.
- TIMESTAMP and TIMESTAMPTZ columns stored in microseconds are read from Parquet files by PintailDB's own decoder.
  One such column in a query sent the whole scan to the slower Arrow reader. And where a filter keeps no row of a
  batch, the other columns' pages are now passed over without decompressing them, in every codec. A `SELECT *` that
  keeps a few rows of a year of New York taxi trips takes about half the time it took.
- `INSERT INTO ... SELECT` reads only the fields it needs of STRUCT and VARIANT columns, as a SELECT does and as C++
  does: `INSERT INTO t SELECT v.a::BIGINT FROM s` scans `v.a`. Before, it read the whole column of a table or
  Parquet file and took the field out of it.
- `UPDATE` does too: `UPDATE t SET i = v.a::BIGINT` scans `v.a`, also of the tables in its `FROM`.
- So do `DELETE ... USING` and `MERGE INTO`. A `MERGE INTO` also reads only the columns its condition and actions
  use; before, it read and joined every column of both tables.
- A `DELETE` no longer passes on columns that only its filters read: `DELETE FROM t WHERE k = 5` read `k` again for the
  rows it deletes, and `DELETE ... USING` joined such columns.
- `GROUP BY` of one integer column whose values fill most of a range of up to about 4 million (ids, codes) is about
  twice as fast for many groups: once a thread has seen enough of the range, it keeps a state for every value of it
  instead of looking groups up. 100 million rows in 1 million groups take about 0.4 of DuckDB 2.0.1's time on an M1 Pro.
  Sums that statistics prove to fit in 64 bits take half the memory, in every `GROUP BY`.
- Such a `GROUP BY` with several aggregates (`sum`, `avg`, `count`, `min` and `max` of numbers, dates and times) keeps
  the states of a group side by side, so that a row finds them in one place: with five aggregates and 1 million groups
  it takes about 0.4 of the time it took.
- `GROUP BY` of up to four integer, text, date or time columns with hundreds of thousands of groups or more takes about half
  the time it took, and less memory: threads put their rows into tables they share, a part of the groups each, rather
  than have a table of all groups each and then put those together, from some 8,000 groups a
  thread on where it is clear by then how many there are. For text,
  from about 85,000 groups on, and where one group has many of the rows, a thread adds
  those to a table of its own, and tells them by their entry in a stored dictionary or by their number,
  without reading or looking up each, also where it has nearly all rows. With some ten
  million groups, the places of the next rows are asked for ahead of time, and threads don't wait for each other's
  tables; long texts are compared in place and go into the result without another copy.
- `GROUP BY` where nearly every row is a group of its own, in no order: the rows wait, by partition and as they are, until
  the last has come, and each partition's groups are then put together and given out at once, which takes less memory
  than a group with its states for every row on each thread.
  The groups are then kept one after another, with a small index to find them, and go into the result a chunk at a
  time, which matters most with several aggregates. Sums and averages are written from where the groups
  have them, not from a copy of each state.
- `GROUP BY` with several aggregates of the same column and many groups: the column's value is kept once for each row on
  its way to its group, not once for each aggregate, and `sum` and `avg` of it share their sum. `min` and
  `max` of numbers no longer look at the type for each group they give.
- `GROUP BY` of a table in the order of the key takes less memory where there are many groups: what the groups of a
  thread have for their aggregates waits for the end in a fraction of the room, 8 bytes rather than 32 for a sum of one
  row.
- Casts of integers to `DOUBLE` convert a vector at a time, and those of a `HUGEINT`, as a `sum` is, without a call for
  each value that fits 64 bits.
- `GROUP BY` of text columns of a table with thousands of groups: a thread looks up each entry of a column's dictionary
  once for all the rows it reads with it, not again in every chunk that has an entry it has not seen. With
  one such column, the rows add up by entry first, and then the entries by group.
- `ORDER BY` on numbers, dates and other fixed-width keys sorts entries of 64 bits rather than 128 where the keys fit:
  each column takes only the bits its values span, and the row only the bits it needs. Those entries are sorted by a
  radix sort, which on several threads first splits them by their top byte. TPC-H SF10 `lineitem` at 8 threads on
  x86-64 Linux: sorting by `l_partkey` 1080 to 650 ms, by `l_shipdate` 1448 to 578 ms, five sorts together 38% less
  time.
- `ORDER BY` fetches the values of the sorted rows ahead of reading them. On x86-64 Linux, sorts of TPC-H `lineitem` at
  SF1 take 23 to 38% less time on one thread and 6 to 9% less on 8; at SF10 on 8 threads, 2 to 5% less.
- `ORDER BY` of many rows takes less time to put the sorted rows together: it looks up where the values of each chunk are
  once, not again for each part of the result, and no longer copies the NULL flags of columns without NULLs, which text
  columns stored with a dictionary were given. On an M1 Pro at 8 threads, sorts of TPC-H SF10 `lineitem` and `orders`
  take 9 to 33% less time, and at SF1 3 to 8% less.
- Window functions over frames that slide no longer go through the rows of every frame. Counts, sums, averages,
  variances, `min`, `max`, `first`, `last`, `any_value`, `median`, `quantile_cont`, `quantile_disc`, `mad`,
  `first_value`, `last_value` and `nth_value`, counts and sums of DISTINCT integers, and `rank`, `row_number`,
  `percent_rank`, `cume_dist` and `ntile` with an ORDER BY of their own look each frame up in an index over the rows,
  also with EXCLUDE and FILTER. `SET debug_window_mode = 'separate'` goes through the rows as before.
- All threads work on a window partition that has more rows than a thread's share, such as that of a window without
  PARTITION BY. One thread did before.
- Windows sort faster, and find the partitions and equal rows in the numbers they sorted by, where the keys are short.
  Rows that arrive in the order of the window are not sorted, and pass through it as they came.
- Window frames with a constant offset, such as `ROWS BETWEEN 10 PRECEDING AND 10 FOLLOWING`, no longer write it out for
  each row, which one thread did.
- The sort of a window's rows keeps all threads busy from its start, where the keys are short, and `count` of a column
  without NULLs no longer copies the column.
- Rows that arrive in the opposite order of a window, as with `ORDER BY id DESC` over a table filled by `id`, are not
  sorted: the window reads them from the last to the first.
- `PARTITION BY` and `ORDER BY` of windows over columns of integers, decimals, dates or times sort one number for each
  row, made from the values themselves, and those over short texts one made from the bytes they differ in.
- Windows no longer make sort keys for columns of texts: those that differ in few bytes are sorted by these, and others
  by their places among the different texts.
- All threads work on running sums and averages of integers and decimals, and on running `min` and `max` of numbers,
  dates and times, within one partition.
- Windows over DISTINCT values: `sum`, `avg` and the deviations of `DOUBLE`s, and sums of 128-bit numbers, no longer go
  through all rows of every frame; counts and sums of other values use all threads.
- Windows of `mode`, `product`, `bool_and`, `bool_or`, `bit_and`, `bit_or`, `bit_xor`, `arg_min`, `arg_max` and
  `approx_count_distinct`, and of counts and sums of DISTINCT values with EXCLUDE, no longer go through all rows of
  every frame; `list` and `string_agg` copy them directly.
- `length` of a list reads only how long it is, not its values.
- Windows no longer make sort keys for columns of texts: those that differ in few bytes are sorted by these, and others
  by their places among the different texts.
- On x86-64 processors with AVX2, a join whose build side has integer keys close together drops the rows of the other
  side without a match faster: the scan tests four keys at a time (at 8 threads, TPC-H Q3 is 6% faster, Q21 12% and
  Q17 20%).
- ASOF joins run on all threads and compare typed keys. They kept the right side as single values, and looked up and
  wrote one row at a time behind a lock: they now sort the right side by key on all threads and look up a chunk of
  left rows at once. 5 million trades against 5 million quotes took 37 times as long as the C++ baseline on an x86
  machine; on an M1 Pro with 8 threads it now takes 0.33 s against the baseline's 0.93 s.
- Joins on two inequalities (`p.t >= i.start AND p.t < i.stop`) compare integers instead of byte strings in their
  index. 1 million points in 1 million intervals: 7.7 times the C++ baseline's time before, on the x86 machine;
  1.2 times now, on the M1 Pro with 8 threads.
- Three joins that ran far behind the C++ baseline now plan as it does. A LATERAL subquery that reads columns of the
  left side runs once for all their distinct values, as a duplicate eliminated join, instead of once per combination
  (a top-3 per outer row over 20M rows: 109 s to under 0.2 s). A subquery in an aggregate's argument, its FILTER or
  ORDER BY, or in GROUP BY is planned as a join under the aggregate, as one in the select list or WHERE already was
  (`sum(CASE WHEN k IN (SELECT ...) ...)`: a MARK hash join, 5.3 s to under 0.2 s). A POSITIONAL JOIN reads only the
  columns the query uses, reads two tables side by side without gathering either, and otherwise copies whole vectors
  instead of single values (20M x 20M rows: 16.8 s to under 0.2 s).
- Hash joins that spill to disk use all threads. The partitions in files were read back and joined one after another
  on one thread, and while the build side went to files its threads waited for each other: they now write their own
  rows and join the partitions at once.
- A FULL join builds its hash table on the side with the narrower rows, as LEFT and RIGHT joins do.
- A join on integer keys that are close together, such as a primary key, finds its rows through an array for builds
  of more than 8 million rows too, and VARCHAR keys of 8 to 31 bytes are compared as four words.
- `length` of a VARCHAR column whose statistics say it is all ASCII takes the lengths from the strings' headers, as
  `strlen` does, without reading the strings to count characters.
- Joins on VARCHAR keys start to probe sooner: the smallest and largest key, which filter the other side's scan, are
  found on all threads without a sort key per row, and the join's hash table is fetched ahead of its lookups.
- A join under an aggregate or a projection no longer copies the VARCHAR columns of its build side that nothing above
  it reads, such as a string key that is only joined on, and VARCHAR keys go into the join's hash table without
  copies on the way. 20 million rows joined to 5 million on an 18-byte key take 10-20% fewer CPU cycles.
- A GROUP BY whose groups are nearly all different (ids, URLs) skips looking rows up in each thread's table once
  a fill of it put together fewer than 5% of its rows, as the C++ baseline does: the rows go to the merge as they
  are, which puts them together anyway, and lookups are tried again after another million rows. With 3 threads or
  more. 100 million distinct ids on an M1 Pro: 4.4 s → 3.3 s; 20 million: 0.27 s → 0.23 s; TPC-H unchanged. Rows that come in the order of their group are left alone: they were never looked up, and stay in runs
  that are put together without a hash.
- A GROUP BY with more groups than a thread's table holds, whose groups come back after they left it, grows the
  table, as the C++ baseline does: a rough count of the distinct groups it gave out shows when a larger table, within
  the thread's part of the memory limit, saves more than it costs. With 3 threads or more. 100 million rows in a
  million groups on an M1 Pro: 1.05 s → 0.37 s, and system time 1.7 s → 0.2 s, as fewer rows reach the merge.
- A grouped aggregate on several threads copies its sums less. A thread's table whose groups pass 8,192 gives
  each list of states room for all the groups the table holds before it goes out, where the lists grew by
  doubling and were copied each time. TPC-DS Q78 at 8 threads: 10% less time, 7% fewer cycles and 60% fewer page
  faults; Q4 unchanged.
- A grouped aggregate copies its sums less as they grow. Past a megabyte, the list of a thread's sums or counts moves
  to a block of its own of 32 MiB, which Linux grows in place rather than copying, and whose pages take memory only
  once written. TPC-DS SF1 Q78 at 1 thread: 11% fewer cycles; all 99 queries within 1%.
- A hash join builds faster on keys that are mostly distinct, as those of a key column. A build on one thread of keys
  other than one integer column puts its keys in the 64 partitions of their hash, as a parallel build does, so that
  each partition's table fits in the caches; a partition whose keys all differ takes its rows in the order they came,
  without counting and placing them again; and each key is hashed once, when it is made, and keeps its hash to the
  partition's table. A join of 600,000 rows on 300,000 unique pairs of integers: 108 -> 64 M cycles at 1 thread;
  TPC-DS SF1 at 1 thread: 2.3% fewer cycles over all 99 queries, Q40 35%, Q80 26% and Q78 16% fewer.
- A scan of strings stored with DICT_FSST compression finds where each row's dictionary entry goes among the strings
  of its vector with one read per row rather than two, and no test of each row for a NULL. TPC-H SF1 on x86-64 Linux:
  ~1% less time over the string-heavy queries, Q13 at 8 threads 26.5 to 25.0 ms.
- On x86-64 processors with AVX-512 VBMI (Intel since Ice Lake, AMD since Zen 4), compressed columns are unpacked by
  hand-written kernels that place each value's bytes with one `vpermb`: bit-packed values and selected rows of them,
  FOR and DELTA_FOR runs (with their running sums), and the doubles and floats of ALP. The AVX2 copies of the hot loops
  are now built for all of x86-64-v3 (BMI2, POPCNT and the rest), and the join filter's selection has one. TPC-H SF1 on
  x86-64 Linux (Zen 5): 6% less time at one thread (676 to 636 ms, all 22 queries), about 1% at eight.
  `PINTAILDB_SIMD=v3` or `PINTAILDB_SIMD=any` keeps to that level, for timing.
- A scan that reads most of a segment of strings stored with dictionary and FSST compression decodes the segment's
  dictionary as streams of a few thousand codes, with room for its text made once, rather than one call per string.
  TPC-H SF1 Q9 at 8 threads on Linux, which filters every `p_name`: about 1.5% less time and CPU.
- A join on one integer key whose build keys are each unique (a foreign key probing its primary key) takes less
  time again. A vector of a scan's chunk reads its part's values where they are, not a copy of them, until something
  writes to it. The join filter's bits for keys in order are set a word at a time, not a key at a time. The probe
  looks up a block of keys at once and no longer writes the probe rows where every row matches. SF1, one thread:
  `orders` with `customer` 5.5 to 4.4 ms, level with DuckDB 2.0.1 (4.4); `partsupp` with `part` 3.9 to 3.3 ms
  (4.4); `lineitem` with `orders` 48 to 43 ms (152); TPC-H unchanged.
- The build side of a join on one integer key takes less time. Its keys go straight into a list of integers, with
  no key or partition made for each row. A build whose keys are all different (a primary key) skips the step that
  puts the rows of each key together. The join filter finds the smallest and largest key in one pass, not three. A
  probe on such a key reads flat keys without NULLs with no per-row checks. SF1, one thread: `partsupp` with `part`
  6.9 to 4.3 ms (DuckDB 2.0.1: 4.4), `orders` with `customer` 8.1 to 5.5 ms (4.5), `lineitem` with `orders` 70 to
  47 ms (152); TPC-H Q14 −19%, Q3 −8%, all 22 queries −2%.
- An INNER join on one integer key whose build rows each have their own key (a primary key) finds each row's match
  with one read of an array however large the build side is, where only builds of up to 65,536 keys did before.
  SF1, one thread: `lineitem` with `orders` 114 to 60 ms (DuckDB 2.0.1: 124), `partsupp` with `part` 13.4 to 6.6 ms,
  `orders` with `customer` 21.4 to 7.5 ms.
- Linux x86_64 releases have a second archive, `x86_64-v3-unknown-linux-gnu`, built for x86-64-v3 processors (AVX2,
  BMI2, FMA: Intel since 2013, AMD since 2015), so that every loop, not only those with an AVX2 copy, uses them. The
  install script takes it where `/proc/cpuinfo` lists all of v3 (`PINTAILDB_X86_64_V3=0` for the plain one) and the
  plain `x86_64-unknown-linux-gnu` archive otherwise, or for a release that has no v3 archive. That one still runs on
  any x86-64. The Linux x86_64 Python wheel carries both builds of the native module, and `import pintaildb` loads the
  v3 one where the processor runs it; the `linux/amd64` image of `pintaildb-server` carries both builds of the server,
  and its entry point runs the v3 one there. `PINTAILDB_X86_64_V3=0` picks the plain build in all three. TPC-H SF1
  on x86-64 Linux (Zen 5): 7.8% less time at one thread (all 22 queries, 634 to 585 ms; 0.77× DuckDB 2.0.1), 4.2% less
  time and 4.9% less CPU at eight.
- The parts of a TIMESTAMP's date (`year`, `month`, `dayofweek`, `week`, …) and its truncation to a year, month,
  week or day keep the last result with the days it holds for, so the rows of the same year, month or day take it
  without working out their date again. Over 26 M taxi trips at one thread, `year(ts)` went from 472 ms to 246 ms,
  `date_trunc('month', ts)` from 575 ms to 226 ms.
- On x86-64 the bit-unpacking of compressed columns, the largest index of a dictionary vector and the arithmetic of two
  vectors run a copy compiled for AVX2 where the processor has it; the build itself still runs on any x86-64. TPC-H
  Q1 (SF1, x86-64 Linux) takes 13% less time at one thread and 10% less CPU at eight, ahead of DuckDB 2.0.1 at one
  thread (0.94×) where it was behind (1.08×).
- A filtered scan that reads strings stored with dictionary and FSST compression over several segments at once makes
  room for their text once, sized from the first segment's codes, rather than growing the buffer and copying what it
  decoded as it goes. TPC-H SF1 Q13 at 8 threads on Linux: 26.9 to 25.6 ms and 4% less CPU (DuckDB 2.0.1: 25.2 ms); on
  macOS the threads also stop waiting on the allocator's lock for large blocks.
- The Parquet reader passes over a run of NULL rows in one step, as it does a run of rows that all have values, and
  marks NULL rows 64 at a time. A column that is NULL in every row of 26 M (`SR_Flag` of the NYC FHV trips) reads
  in 32 ms rather than 224, and one that is NULL in three rows of four in 86 ms rather than 236.
- A SEMI, ANTI or MARK hash join on equalities keeps one build row of each key that each thread sends: its probe only
  asks whether a key is there. A thread stops looking once a sample of its rows is mostly distinct keys, or it has
  seen 65,536 keys; rows with a NULL key are all kept, as a multi-column MARK join compares them column by column.
  TPC-DS Q14, whose INTERSECT builds from 860,000 rows of about 3,800 keys: 257 -> 220 ms at 1 thread, 103 -> 97 at 8
  (cycles 0.91); its semi join takes 19 ms of the threads' time instead of 63.
- `length` of strings counts the bytes that begin a character, eight at a time, as C++'s `Length` does, without
  checking each string for UTF-8 again; and the Parquet scan checks PLAIN strings for UTF-8 in runs that end only at
  a string of 128 bytes or more, where a page with one such string was checked a string at a time. On a Parquet file
  of ClickBench's `SearchPhrase` (8 threads), CPU: `sum(length(...))` 2.15 → 1.4 s (the C++ baseline: 2.0 s),
  `count(*) WHERE SearchPhrase = 'zzz'` 0.82 → 0.56 s (0.86 s).
- `round`, `floor`, `ceil` and `trunc` of a DOUBLE, and `round_even` and `trunc` to a number of digits, work on the
  column's numbers rather than a value at a time. A sum of `round(trip_distance)` over 47 M taxi trips went from
  219 ms to 49 ms.
- `date_diff('…', a, b)` with a constant part and `a - b` of two TIMESTAMP columns work on the columns' numbers
  rather than a value at a time, and `date_diff` reads the part's name once per chunk. A sum of
  `date_diff('second', pickup, dropoff)` over 47 M taxi trips went from 1.98 s to 0.55 s on a loaded machine.
- A `strlen` or `octet_length` the Parquet scan reads in place of a column's strings reads only the lengths before
  each value and of each dictionary entry, as C++'s `ByteArrayLengthColumnReader` does, without copying the strings
  or checking them for UTF-8. ClickBench's `sum(strlen(SearchPhrase))` (16 threads): 2.0 → 0.95 s of CPU, as the
  C++ baseline takes.
- On Linux, the shell sets glibc's malloc to grow and trim each thread's heap 32 MiB at a time, and to map blocks of
  their own from 32 MiB. With glibc's defaults, a query gave the free tops of its threads' heaps back to the system
  and the next one faulted their pages in again: TPC-H SF1 Q18 at 8 threads took about 20,000 page faults per run,
  now 1,600 (DuckDB 2.0.1: 1,700), and 23.2 to 20.1 ms (2.0.1: 19.0), with 21% less CPU; ClickBench Q14 10% less
  time and Q18 20% less. Peak memory is 2-10% more, and TPC-H SF10 under a 400 MB `memory_limit` up to a fifth more
  (Q18 510 to 610 MB). A `GLIBC_TUNABLES` in the environment stays in place of these settings.
- Strings read from Parquet are checked for UTF-8 a page at a time, many bytes at once, rather than one string at a
  time; `length`, `strlen` and `octet_length` read the strings as they lie, rather than as a value for each row; and
  a `strlen` the scan reads in place of the strings no longer makes a value for each row. On ClickBench's
  `SearchPhrase` (100 million rows, 16 threads), CPU per query: `sum(length(...))` 6.3 → 3.0 s, `sum(strlen(...))`
  7.5 → 2.0 s, and `count(*) WHERE SearchPhrase = 'zzz'` 2.4 → 2.0 s, as the C++ baseline takes.
- The parts of a TIMESTAMP (`year`, `month`, `hour`, `dayofweek`, `date_part('…', ts)`, `extract`, …) and
  `date_trunc('…', ts)` with a constant part are worked out on the column's numbers, the part's name read once per
  chunk, rather than a value at a time. A GROUP BY of `date_trunc('month', ts)` over 189 M rows went from 3.1 s to
  0.6 s, of `dayofweek(ts), hour(ts)` from 2.8 s to 0.6 s.
- The merge of a GROUP BY of many groups gathers the values of new groups from the rows of the threads' tables
  straight into its output, rather than into chunks first and then into the output; finds the groups that other
  threads may have too as it builds its table of their hashes, rather than looking each up again; and gives a new
  group the next state as it is, without a record of which groups have one. ClickBench Q18 (24 million groups,
  16 threads): the merge takes about a tenth less, the query about 8% less CPU.
- The merge of a grouped aggregate keeps to the query's threads (`SET threads`). It used one thread for each hardware
  thread, and started all its tasks at once: 16 threads on an 8-core machine with two threads a core, even at
  `SET threads=2`. TPC-H Q18 at 8 threads on such a machine uses 8% less CPU, and Q13 11% less.
- A hash join on several integer columns, or on one with `IS NOT DISTINCT FROM`, packs each row's values (and a bit
  for each null-safe NULL) into two or four words for its key, rather than encoding them as bytes, where they fit
  in 256 bits; and only RIGHT, FULL, RIGHT SEMI and RIGHT ANTI joins mark the build rows that matched. TPC-DS Q14
  (whose INTERSECT is a join on three BIGINTs) 272 to 244 ms at 1 thread, 94 to 88 ms at 8.
- A GROUP BY whose keys are constant in a chunk, such as `filename`, a function of it or a hive partition column,
  finds the group once per chunk, and its counts, sums, minimums and maximums take the whole chunk at once rather
  than row by row. A count of each of 9 Parquet files' 189 M rows by `parse_filename(filename)` went from 0.7 s to
  0.1 s.
- A GROUP BY whose threads' tables fill up again and again puts their groups in 256 partitions rather than 64 on
  a machine of 16 threads, from the second time each table fills, so that each partition the merge puts together is
  a quarter the size; tables that fill once keep 64. ClickBench Q18 (24 million groups, 16 threads): about 10%
  faster, with a tenth less CPU.
- A function whose arguments are all constant in a chunk, such as `parse_filename(filename)` on a file scan, runs
  once per chunk and gives a constant, instead of once per row (not for `random`, `uuid` and other volatile ones).
  Counting the rows of each of 50 NYC taxi files by `parse_filename(filename)` took 9.4 s and now takes 1.8 s (the C++
  baseline: 54 ms; most of the rest is the GROUP BY of a key that is constant in each chunk).
- A GROUP BY of many groups on several threads keeps the rows of each thread's groups in the partition of their
  hash from the second time its table fills, where they stay until the merge reads them, rather than copying every
  group out of the table each time it fills; memory accounting no longer sums every block of a growing table with
  each chunk; and a Top-N over many rows compares an integer first key as numbers against its boundary, making a
  sort key only for ties. ClickBench Q18 (24 million groups, 16 threads): about 6% faster, the Top-N after it about
  three times faster.
- A grouped `min` or `max` of integers, DECIMALs, dates, times or timestamps keeps each group's value as a number
  that orders as the values do, compared once a row, rather than a sort key of bytes and a value behind a pointer:
  a grouped `max` over 3 million rows at 1 thread 52 to 20 ms with 10,000 groups and 37 to 12 ms with 100 (2.0.1:
  22 and 10 ms); TPC-DS Q23 390 to 340 ms at 1 thread and 114 to 102 ms at 8.
- Projections compute their columns from the chunk they are given instead of a copy of it, and a projection's casts
  write into the buffer they gave last once nothing holds it, rather than a new zeroed one each chunk. A perfect
  hash aggregate keeps its slot numbers from chunk to chunk instead of zeroing them. A grouped sum and average over
  30 million rows of a file, 8 threads: about 4% faster (16.1 to 15.4 ms).
- A materialized CTE that puts its threads' rows together keeps their long strings where they are, rather than
  copying their bytes again: TPC-DS Q67 at 8 threads 150 to 140 ms (7% fewer cycles), Q70 16% fewer cycles.
- A join filter of many keys over a wide range of values is set by each thread in words of its own, joined after,
  rather than by atomic writes into shared words, where there are at most 2 words a key for all threads; sparser
  filters still share their words but skip the write for a bit already set. TPC-DS Q14 at 8 threads: 120 to 110 ms,
  9% fewer cycles.
- A GROUP BY of several small integer columns whose first rows have at most 16 groups keeps its groups in tables
  again, which add each group's values together, rather than a state for every possible combination: TPC-H Q1 back
  from 145 to 64 ms on one thread and from 26 to 13 ms on 8.
- On ARM, bit-packed DELTA_FOR integers whose frame is small (within 2^25 either way) add it to each value before
  the running sum, in 32 bits, and ALP doubles whose factor is 1 skip that product. A grouped sum and average over
  30 million rows of a file: about 2% less CPU at 1 and at 8 threads.
- ALP columns of doubles are decoded in one pass on ARM: each run of 32 integers is unpacked, its frame added and
  turned into doubles in registers, never written out as integers first. Integer casts to a narrower type check
  that the values fit with half the work. A grouped sum and average over 30 million rows of a file: about 4%
  faster at 8 threads (16.7 to 16.0 ms) and at 1 (102 to 98 ms).
- A `GROUP BY` that spilled to disk aggregates its spilled partitions on all threads, each partition on one thread,
  instead of one after another on one. While threads spill, a thread writes out the rows it gathered without holding
  up the others adding to that partition, and spill files close between writes when the open ones pass a quarter of
  the process's file descriptors. ClickBench Q34 and Q35 at a 6 GB limit on 16 threads: 7.9 to 4.9 s and 8.2 to
  4.9 s.
- A window over partitions of strings, ordered by a key of a few bytes, sorts its rows as pairs of numbers, as one
  over keys of integers does: the place of a row's partition among the partitions and its order key
  make its whole key. TPC-DS SF1 at 8 threads: Q67 144 to 137 ms, with 8% fewer cycles.
- Each ALP and ALP_RD vector a scan reads no longer allocates for its exceptions or the text of an error it might
  raise. A grouped sum and average over 30 million rows of a file, 1 thread: about 1% faster.
- When threads' groups are put together after a `GROUP BY`, a group whose hash no other thread's group has goes
  straight to the output, without a hash table to find it in: most groups are in one thread's rows only. TPC-DS SF1
  Q23 at 8 threads: 111 to 106 ms, with 6% fewer cycles.
- A perfect hash aggregate of one integer group column whose sums and counts need no NULL handling finds each
  row's slot, counts it and adds its values to every sum in one loop, without a list of slots for the chunk. A
  grouped sum and average over 30 million rows of a file: 1 thread 116 → 103 ms; 8 threads 138 → 124 ms of CPU.
- File scans unpack the integers of ALP-compressed DOUBLE and FLOAT columns 32 at a time with NEON, frame added in
  the same pass, and a parallel scan of a database file lets go of each chunk before reading the next, so its column
  readers fill the same buffers again instead of zeroing new ones for every chunk. A grouped sum and average over 30
  million rows of a file: 1 thread 144 → 118 ms; 8 threads 153 → 136 ms of CPU, 34 → 27 ms.
- A materialized CTE of at least 65,536 rows that its threads sank puts their morsels together on all threads, where
  one thread copied them after each other. TPC-DS SF1 at 8 threads: Q67 187 to 144 ms, Q70 41 to 33, Q14 124 to 109.
- A query that joins Parquet scans works out the statistics of their columns once, and only of the columns it
  reads: join ordering, the estimates of the join filters and of compressed materialization each worked them out
  again, for every column of the files. A self-join of ClickBench's `hits.parquet` takes 83 → 23 ms, and a join of
  it to a grouped subquery of it 149 → 50 ms.

- The optimizer works out the statistics of a Parquet scan's columns from the footers only for the columns the
  query reads, through views of all of a file's columns too; it did every column of every row group, in each of its
  three passes that use them. On ClickBench's `hits.parquet` (105 columns, 226 row groups) every query takes about
  10 ms less: Q1 22 → 14 ms, Q2 46 → 35 ms, Q7 51 → 38 ms, Q43 24 → 14 ms.

- A scan of a few columns of a wide Parquet file makes chunks of only the columns the query reads; it put a
  placeholder in every chunk for each of the others, which was a third of a scan of one column of ClickBench's
  105. A `count(*)` with a filter emits one column, not every column of the file as NULLs. `min` and `max` without
  GROUP BY take each vector in one pass over its values. On one thread, `min(EventDate)` over `hits.parquet` uses
  0.27 → 0.10 s of CPU and `count(*) WHERE AdvEngineID <> 0` 0.29 → 0.12 s; with all threads ClickBench Q2 takes
  62 → 38 ms, Q7 83 → 41 ms and Q43 128 → 65 ms.

- A query on a Parquet file parses the file's footer once, at bind, and planning and reading use it from there; it
  was parsed again up to six more times (for statistics, cardinality, partitions and each reader). On ClickBench's
  `hits.parquet` (a 2.4 MB footer) small queries take about 30 ms less: `count(*) WHERE CounterID = 62` 53 → 19 ms,
  `count(*) WHERE AdvEngineID <> 0` 55 → 26 ms. A prepared statement still reads its files as they are when it runs.

- A hash aggregate of many groups stays in memory where it used to spill. `sum` and `avg` of a BOOLEAN, SMALLINT or
  DECIMAL of a SMALLINT keep their sums in 64 bits, as C++ does: 16 bytes a group rather than 32. And the groups'
  counts and sums are charged to the memory limit for what their lists take, where each was estimated at twice its
  size and 32 bytes more. ClickBench Q33 (`GROUP BY WatchID, ClientIP` with `count(*)`, `sum(IsRefresh)` and
  `avg(ResolutionWidth)`, 100M groups) on 16 threads: 11.9 to 4.3 s, with no spill, at 8.9 GB.
- A Top-N over a Parquet scan (`ORDER BY ... LIMIT`) reads the row groups on all threads; it read them on one. Each
  row group still checks the Top-N's boundary as it starts, and is skipped when its statistics rule it out.
  ClickBench on 16 threads: Q26 (`ORDER BY SearchPhrase LIMIT 10`) 1.83 to 0.26 s, Q24 (`SELECT * ... ORDER BY
  EventTime LIMIT 10`) 1.61 to 0.73 s, Q25 and Q27 0.41 to 0.13 s.
- Scans of database files decode ALP-compressed DOUBLE and FLOAT columns one vector of 1,024 values at a time,
  straight into the scan's vectors, instead of a whole segment at a time read back through a selection; aggregates
  over them take their fast path again. Bit-packed groups of a constant or of a constant step are written where they
  go. A grouped sum and average over 30 million rows of a file: 1 thread about 210 → 155 ms, 8 threads 41 → 28 ms.
- `make_date(INTEGER)` and `epoch_ms(BIGINT)` work on the column's numbers, not one value at a time. ClickBench Q7
  (`MIN(EventDate), MAX(EventDate)` over a view that wraps `EventDate` in `make_date`) on 16 threads: 397 to 89 ms;
  Q43 (`toDateTime`, an `epoch_ms` macro): 117 to 91 ms.
- A window whose partition and order keys have one length each, and differ in at most 16 bytes, sorts its rows as
  pairs of numbers, without comparing keys; a partition key that differs in at most 8 bytes no longer takes ranks of
  its own first. TPC-DS SF1 Q51 at 8 threads: 130 to 100 ms.
- A perfect hash aggregate of one group column works out each row's slot, checks it and counts the row in one pass
  over the chunk, where it took three. `SELECT k, sum(v), avg(d), count(*) FROM t GROUP BY k` over 1M rows in
  memory on one thread took 3.58 ms before and 3.35 ms now (DuckDB 2.0.1: 5.7 ms); over 30M rows on 8 threads it
  is at the memory's speed: 17.8 ms, where reading the three columns alone takes 16.4 ms (DuckDB: 33.4 ms).
- A join filter over build keys with NULLs is set on all threads, as one over keys without NULLs was already, and a
  filter of few words is set in words of each thread's own, so threads don't wait on each other's lines. TPC-DS SF1 at
  8 threads: Q7 24 to 20 ms, Q27 24 to 22, Q14 122 to 120 (it was 186 with shared words).
- A table of one row group but at least 65,536 rows is scanned on all threads, in parts of at least four vectors, so
  the joins and aggregates above its scan no longer run on one thread. Before, a table needed two row groups (on
  disk) or 245,760 rows (in memory). On TPC-DS SF1 at 8 threads, where `customer` is one row group: Q4 91 to 77 ms,
  Q38 42 to 36, Q87 40 to 36, Q31 38 to 35, Q11 53 to 50. Smaller tables stay on one thread, in order.
- The shell parses each line once. It parsed a line with the default parser settings to split it into statements,
  and the engine then parsed each statement again with the session's; now the shell parses with the session's
  settings and runs the statements as parsed. A statement that changes a parser setting (`SET integer_division =
  true; SELECT 7 / 2`) has the rest of its line parsed again. A short query such as `SELECT 1` took 0.141 ms in the
  shell before and 0.075 ms now.
- A Top-N over a table in memory on several threads takes less work per thread. A scan checks the Top-N's boundary
  against each vector's cached zone directly, without copying the zone. Each thread sorts the rows it holds by the
  query's own keys, which on one thread already keep ties in morsel order, so the keys fit one word. And the number
  of the morsel a row came from is a vector of the chunk's rows rather than a constant made into a full vector.
  `SELECT id, d FROM t ORDER BY d DESC LIMIT 10` over 30M rows on 8 threads took 6.7 ms of CPU and 1.49 ms per
  query before, 5.3 ms and 1.34 ms now (DuckDB 2.0.1: 13.9 ms and 3.3 ms).
- `LIKE '%...%'` and `contains` with a constant of up to 12 bytes compare each short string with every byte of it at
  once, in one 16-byte register on ARM (NEON), rather than as 128-bit arithmetic. The loaded-table filter
  `d > 0.5 AND s LIKE '%77%'` over 30M rows went from 131 ms to 91 ms on 1 thread (DuckDB 2.0.1: 333 ms) and from
  27 ms to 21 ms on 8 threads (59 ms).
- `CREATE TABLE ... AS` on several threads finds the minimum and maximum of each chunk once: the statistics of the
  table and the zones of its vectors came from two passes over the same rows, and now the zone of a vector of numbers
  or strings is made from the statistics of its chunk. Loading 30M rows from Parquet into a table in memory went
  from 317 ms to 286 ms on 8 threads (DuckDB 2.0.1: 344 ms), and 10M rows from 108 ms to 98 ms (120 ms).
- `sum` and `avg` of a `DOUBLE` without `GROUP BY` add a whole vector at a time, in the order of its rows as before,
  rather than one row at a time through the grouped path. `SELECT sum(v), sum(d) FROM t` on a loaded table of 30M
  rows went from 163 ms to 55 ms on 1 thread (DuckDB 2.0.1: 46 ms), and from 42 ms to 16 ms on 8 threads (15 ms).
- A `GROUP BY` of integer groups of few values (up to 65,536 combinations, as statistics give them) keeps the states
  of each thread in an array by the value, as the C++ baseline's perfect hash aggregate does, rather than in a table
  of groups it looks each row up in. The rows of each group are counted once, and `count(*)` and the counts of `sum`
  and `avg` over values that are never NULL come from those counts. `SELECT k, sum(v), avg(d), count(*) ... GROUP BY k`
  on a loaded table of 30M rows (1,000 groups) went from 148 ms to 98 ms on 1 thread (DuckDB 2.0.1: 146–150 ms), and
  from 26 ms to 17 ms on 8 threads (27 ms). The groups now come out in the order of their values.
- A hash join whose build side has many integer keys (131,072 or more, without NULLs) finds their smallest and
  largest and sets the bits of its join filter on all threads, where the main thread did that alone while the others
  waited. On TPC-H SF1 at 8 threads Q9 takes 4% less time, Q18, Q21 and Q3 2-3%.
- Threads scanning a table in memory take up to 16 vectors at a time rather than one, so a scan whose filter or
  Top-N skips most vectors no longer spends its time handing them out. `SELECT id, d FROM t ORDER BY d DESC LIMIT 10`
  on a loaded table of 30M rows went from 3.3 ms to 1.5 ms on 8 threads (DuckDB 2.0.1: 3.0 ms).
- On macOS, a thread keeps the memory it freed for 50 ms rather than 5 before giving it back to the system, so that a
  query no longer gives memory back and asks for it again between chunks, and a `GROUP BY` of many groups gives each
  thread's next groups their room at once. On TPC-H SF1 at 8 threads, Q9, Q13 and Q18 take about 10% fewer CPU
  cycles and Q10 and Q21 3–4%; SF10 under a 400 MB `memory_limit` peaks as before, within 4%. Setting
  `MIMALLOC_PURGE_DELAY` (milliseconds) in the environment now overrides the 50 ms.
- `contains`, and the `LIKE '%...%'` it stands for, with a constant needle of up to 12 bytes searches each string of
  12 bytes or fewer where it is stored, comparing every place in it with the needle at once, and searches longer
  strings after. `SELECT count(*), sum(v) ... WHERE d > 0.5 AND s LIKE '%77%'` on a loaded table of 30M rows went
  from 331 ms to 132 ms on 1 thread (DuckDB 2.0.1: 339 ms), and from 61 ms to 33 ms on 8 threads (68 ms).
- `GROUP BY` keeps the states of `sum`, `avg` and `count` as plain sums and counts per group, and takes the group of
  each row as it is, without first pairing rows with groups. The cast that narrows a key to a smaller integer type
  also runs faster. `SELECT k, sum(v), avg(d), count(*) ... GROUP BY k` on a loaded table of 30M rows (1,000 groups)
  went from 166 ms to 145 ms on 1 thread (DuckDB 2.0.1: 145 ms), and from 34 ms to 30 ms on 8 threads.
- `CREATE TABLE ... AS` on several threads finds most of the new table's zone maps and distinct-value counts as each
  thread finishes its share of the rows, instead of reading the whole table again once the load is done. Loading
  30M rows from Parquet at 8 threads went from 343 ms to 318 ms (DuckDB 2.0.1: 338 ms), with 8% less CPU time.
- On macOS the shell takes small memory blocks from mimalloc, which caches them per thread, instead of the system's
  malloc, whose shared free lists made the many small blocks of a query cost twice as much at 8 threads as at 1.
  TPC-H SF10 at 8 threads: Q1 from 209 ms to 156 ms (DuckDB 2.0.1: 194 ms), all 22 queries 5% faster. Freed pages
  are given back after 5 ms, which keeps peak memory within a few percent of before.
- Queries over `DECIMAL` columns scale better across threads. Every thread used to update one shared reference
  count each time it made, copied or freed a vector of a `DECIMAL` column, and the threads slowed each other down.
  A plain `DECIMAL` type now holds its width and scale itself. TPC-H SF10 Q1 at 8 threads went from 213 ms to
  192 ms (about 10% less CPU time), level with DuckDB 2.0.1. Single-thread times are unchanged.
- The first query of a table made by `CREATE TABLE ... AS` no longer reads the whole table on one thread first.
  The zone maps and distinct-value counts its optimizer needs are gathered by all threads while the table is
  loaded. On a 30M-row table the first `count(*)` went from 0.62 s to 1 ms, a first `GROUP BY` from 0.38 s to
  0.04 s and a first filter from 0.58 s to 0.12 s (8 threads). Distinct counts hash only the rows they sample, and
  the minimum and maximum of numbers are found with vectorized loops, which also makes the load itself faster with
  one thread (2.15 s to 1.7 s at 30M rows).
- `ORDER BY ... LIMIT` on a table in memory skips each 2048-row vector that its boundary rules out, also when
  threads scan the table, and a filter of a `FLOAT` or `DOUBLE` column against a constant no longer goes through
  a vector of booleans. A Top-N of a 30M-row table took 21 ms and now takes 3 ms (8 threads).
- `LIKE '%...%'` and `contains` read a constant pattern once per vector, not once per row, and search strings of
  up to 32 bytes byte by byte rather than with a search set up for long texts. `s LIKE '%77%'` on a 30M-row table
  took 100 ms and now takes 61 ms (8 threads).
- `CREATE TABLE ... AS` keeps the full chunks of its query as they are, sharing their values, instead of copying
  them into the table. Loading a 30M-row Parquet file into memory took 2.8 s on one thread and now takes 2.0 s
  (8 threads: 0.50 s to 0.37 s), with the same peak memory.
- `sum` and `avg` in a `GROUP BY` add the rows of a vector without NULLs in a loop that looks up neither where each
  row is nor whether it is NULL: a `GROUP BY` of 1,000 groups over 30M rows went from 183 ms to 169 ms on one
  thread (8 threads: 38 ms to 34 ms).
- `INSERT INTO ... SELECT` from `read_parquet` and `COPY ... FROM` a Parquet file load on all threads, as a CSV load
  does, appending the file's rows in order and keeping full chunks instead of copying them: 30M rows on 8 threads
  went from 1.36 s to about 0.38 s. Into an empty table, they also gather the statistics that the first query
  gathered before, as `CREATE TABLE AS` does: the first `GROUP BY` after the load went from 321 ms to 41 ms.
- `ORDER BY ... LIMIT` over Parquet files reads fewer row groups. The Top-N tightens its boundary sooner, so the
  scan skips more row groups by their statistics, and it checks each row group without parsing the file's footer
  again. The second scan of a late materialization reads only the row groups that hold the rows it kept, by
  `file_row_number`, as does a `WHERE` on `file_row_number`. A Top-N on a 30M-row file took 0.8 s and now takes
  0.08 s. `EXPLAIN ANALYZE` counts the row groups these skip.
- Reading strings from plain-encoded Parquet pages holds each page once per batch, not once per string: a
  filter on a string column of a 30M-row file went from 1.33 s to 1.07 s.
- A `WHERE col IN (...)` of six or more values over Parquet files reads only the row groups that can hold the
  values. The list is still a join, and the scan now gets it as well, to skip row groups by their statistics, or by
  their row numbers for `file_row_number`. Ten row numbers of a 30M-row file took 0.9 s and now take 0.03 s.
- `GROUP BY` of a few hundred to a thousand integer keys is faster: `sum` adds rows straight into their
  groups where its per-chunk banks cost more than they save, and integer keys find their slot without a lookup
  per row. A group-by of 1000 keys over a 30M-row Parquet file went from 0.50 s to 0.44 s.
- A `WHERE` over a Parquet file reads the other columns only for the rows it keeps. The native decoder runs the
  filters on one column each as it reads, a column at a time, and reads the next filter's column and then the rest
  for the rows still left. Strings of rows a filter drops are never built. On a 10M-row file, `max(s)` of the rows
  with `d > 0.9` went from 272 ms to 232 ms, and `SELECT *` of 1% of the rows from 347 ms to 306 ms.
- Snappy-compressed Parquet files are read faster by the native decoder, which now reads their pages itself and
  decompresses them with PintailDB's own Snappy decoder, as fast as the C++ one, into buffers it does not zero
  first. The `snap` crate took 186 ms for the pages of a 10M-row file and the new decoder takes 149 ms; a filter
  over that file uses 29 ms less CPU time per query. Other codecs, and the Arrow reader, are as before.
- The second scan of a Top-N's late materialization, and a `WHERE` on `file_row_number`, put out only the
  2048-row batches that hold the rows they want, not whole row groups: the native decoder checks each batch's row
  numbers against the filter and reads past the others, over whole pages where it can. The fetch of a Top-N of
  10 rows over a 30M-row file puts out 20,480 rows instead of 1.2M, and the query went from 91 ms to 74 ms.
- Opening a Parquet file costs less. The check of its footer for what C++ refuses, which reads the footer a second
  time, runs once per file version (path, size and modification time) instead of at every open: the binder, the
  statistics and each scan open the file. A query that reads one row of a 30M-row file went from 7.9 ms to 4.8 ms.
- Tables in memory skip work they can't use sooner. The zone maps a query builds the first time it filters a
  column (the bounds of its values per vector and per row group) take each bound from the values as they are
  stored, instead of from a sort key, and for strings a `Value`, made for every row: on a fresh 30M-row table the
  first `d > 0.5 AND s LIKE '%77%'` went from 12.7 s to 1.75 s. A Top-N checks its boundary against a row group
  once, not at each of its vectors, and the fetch of its rows by row id skips the row groups and vectors that hold
  none of them: the Top-N of 10 rows went from 24 ms to 13 ms. Bounds of FLOAT and DOUBLE compare without
  evaluating an expression.

- `arg_min`, `arg_max` (`min_by`, `max_by`) and their `_null` and `_nulls_last` forms keep one row of each group,
  the one that decides the result, rather than every row until the end, and run on threads with GROUP BY; packing
  the arguments of an aggregate of several (and `struct_pack`, `{...}`, `row(...)`) no longer copies each row. The
  ORDER BY of `first`, `last` and `any_value` is rewritten to them, so those got faster too. TPC-H SF1, 8 threads:
  `arg_min` over lineitem in 4 groups 1.55 s and 1.3 GB to 30 ms and 66 MB; `arg_max` of a string 4.5 s and 2.6 GB
  to 80 ms and 180 MB; with no GROUP BY 3.0 s and 2.5 GB to 190 ms and 65 MB; `first(x ORDER BY y)` 2.8 s and 1.7 GB
  to 110 ms and 68 MB; over 100,000 groups 1.5 s to 330 ms. Of rows that tie for the least or greatest value, a
  grouped one may now give any, as 2.0.1 does.
- `arg_min` and `arg_max` (and their `_null` and `_nulls_last` forms) of integers, DECIMALs, dates, times and
  timestamps by such a value keep each group's row as two numbers, as the C++ baseline does, rather than as a value
  and a sort key behind a pointer. TPC-H SF1, 8 threads: two of them over orders in 100,000 groups 310 ms and 541 MB
  to 50 ms and 210 MB; over lineitem in 1.5 million groups 460 ms and 467 MB to 30 ms and 214 MB.
- `arg_min` and `arg_max` (and their `_null` and `_nulls_last` forms) of a VARCHAR or BLOB by an integer, DECIMAL,
  date, time or timestamp keep each group's row as the key's number and a copy of the string, made only when a row
  wins. Their states also stay so where a merge combines the groups of its parts, which had undone most of the
  gain. TPC-H SF1, 8 threads: `arg_min(o_comment, o_totalprice)` and an `arg_max` over orders in 100,000 groups 320 ms
  and 486 MB to 80 ms and 336 MB; two string ones 470 ms and 657 MB to 120 ms and 362 MB; `arg_max(l_comment, ...)`
  over lineitem in 1.5 million groups 580 ms and 606 MB to 120 ms and 353 MB; two of integers in 100,000 groups
  210 ms to 50 ms.
- `SELECT DISTINCT ON (keys) ... ORDER BY keys, ...` runs as a grouped aggregate that keeps each group's best row,
  as C++ does, rather than sorting every row first. Rows of numbers, dates, strings and the like are kept as bytes,
  and an ORDER BY of several columns as one sort key. TPC-H SF1, 8 threads: the last line of each order of lineitem
  1.17 s and 922 MB to 180 ms and 406 MB; the latest order of each customer 340 ms to 170 ms; the cheapest supplier
  of each part 220 ms to 70 ms; four groups of lineitem 400 ms and 220 MB to 90 ms and 61 MB.

### Fixes

- A commit whose write to the log (`.wal`) fails now stops the database until it is opened again (or detached and
  attached; a server has to be restarted), and the log is cut back to the last confirmed commit. Before, the database
  went on behind an entry that was only partly written, so that later commits were missing from the file when it was
  opened again, or it did not open ("computed checksum ... does not match"). Tried with 0.1.0 and 0.1.3.
- After a checkpoint fails, nothing more goes to the file or its log, also not from connections that were waiting for
  the checkpoint. Before, their commits could leave a database that did not open: "WAL checkpoint marker must be at the
  end of the WAL" or "WAL file does not match the database file". This was seen only with the test setting
  `debug_checkpoint_abort`, which stops a checkpoint as a crash would. Files left like that open now, with those
  commits, unless the checkpoint had finished writing the file and an `UPDATE` or `DELETE` follows: such a file is still
  refused, and not changed.
- Opening a database whose log is in two parts (`.wal` and `.wal.checkpoint`, as a crash during a checkpoint of DuckDB
  leaves it) puts them together first. Before, a second crash at the wrong moment could have made changes count twice.
- A database that can't be written while it is opened, as on a full disk with changes left in its log, says so when it
  is changed, rather than that writing the file is not ported. It can be read as before.
- **Wrong results in 0.1.0 to 0.1.3:** after an `UPDATE` gave a column values beyond its earlier least or greatest one,
  a query for those values could find no rows when another connection of the same process queried the table at the same
  moment. The same query was right afterwards, but a transaction that began at that moment could keep the mistake until
  its end. `max` and `min` of the column could be wrong in the same way. Until you update,
  `SET disabled_optimizers = 'statistics_propagation'` avoids it.
- **Wrong results in 0.1.0 to 0.1.3:** a query of a table in a database file could count rows twice or miss rows, or fail
  with "index out of bounds", while another connection of the same process added many rows to that table, as an `INSERT`
  of 200,000 rows does. A transaction that began just then could see the same. Each query now sees all rows of such a
  statement or none. The files are not affected, unless what such a query gave was written to them.
- **Wrong results:** in database files that were written with a storage version before 2.0, such as those of the C++
  baseline's 1.x releases, filters missed the rows with the smallest text of a column: `WHERE day = 'Friday'` found
  nothing where `Friday` is the first of the names. `<=`, `<>`, `>`, `IN`, joins and `CASE WHEN` with that text were
  wrong too. **`DELETE` and `UPDATE` with such filters left out rows**, so they may have to be run again. `min` and
  `max` of texts longer than 8 bytes gave a cut-off text. Releases 0.1.0 to 0.1.3 are affected, once a file is opened
  again or after a `CHECKPOINT`; tables in memory, and those written with storage version 2.0 from the start, are not
  affected. Until you update, `SET disabled_optimizers = 'statistics_propagation'` avoids the wrong results.
- **Wrong statistics in files:** a file can be raised from such an older storage version to 2.0 or newer by attaching it
  with `STORAGE_VERSION`, in PintailDB or the C++ baseline. When releases 0.1.0 to 0.1.3 then added rows to a table from
  before that and wrote a checkpoint, they could write a wrong smallest text into its statistics, with which the C++
  baseline misses the same rows. The rows themselves are intact, and files that were never raised are not affected. To
  put such a file right: update to this release, which reads it correctly; open it and run `CHECKPOINT`, which writes
  the statistics again; then run again any `DELETE` or `UPDATE` that may have missed rows. Don't write to it with an
  older release after that. Without updating, `COPY FROM DATABASE` into a new file gives one with the right statistics.
- **Wrong results:** `min` and `max` of a text column, without `GROUP BY`, gave a cut-off text when the table was in a
  database file and had texts longer than 12 bytes: `max` of `Clerk#000001000` gave `Clerk#000002`. This happened after a
  checkpoint or once the file was opened again, in every release so far (0.1.0 to 0.1.3). Tables in memory were not
  affected, nor `min` and `max` with `GROUP BY`. The texts in the files are right, and the same query gives them now.
- `epoch`, `date_sub` and `date_diff` of dates beyond the range of timestamps (about the years 290309 BC to 294247)
  gave wrong numbers. `epoch` and `date_diff` in hours, minutes and seconds are now exact, and the rest is an error, as in
  C++.
- With workers (experimental), the `FileSystem` log now has what the server itself reads of a file for a part of a query
  that could not go to the workers. What worker processes read is still not in the server's log.
- **Unreadable tables, in 0.1.0 to 0.1.3:** a `CHECKPOINT`, also an automatic one, could come between an `INSERT` or
  `CREATE TABLE AS` of another connection and its entry in the log. When more than 614,400 rows were on their way to one
  table then, from one statement or from several connections at once, some of them could not be read after the file was
  opened again ("Corrupt database file: block ... is past the end of the file"). This was rare. A commit now keeps
  checkpoints out until the log has it. This release can't repair such a file, and neither can another `CHECKPOINT`.
  While the database is still open, the table reads correctly: copy it to another file before closing. Afterwards, the
  other tables can still be read and copied one by one; of the damaged table, only the rows in undamaged parts, for
  example those before them with `WHERE rowid < ...`. `COPY FROM DATABASE` stops at the damaged table, and if the log
  beside such a file (`.wal`) has an `UPDATE` of that table, the database does not open at all. `ATTACH` with the new
  option `SKIP_DAMAGED_ROWS` opens it and leaves the damaged rows out (see Attached databases and storage). Keep the file
  and its log until you have what you need, and load the lost rows again from their source or a backup.
- `dense_rank` with an ORDER BY among its arguments, as in `dense_rank(ORDER BY x) OVER ()`, is now an error. The order of
  the window is the one it ranks by.
- A window over many rows stops soon after an interrupt or its deadline in more cases: frames that jump, `FILTER` that
  leaves most rows out, `lag` and `lead` of far rows, and the sorts of one thread.
- `list(DISTINCT x)` over the rows of a window frame keeps a NULL among the values, as it does elsewhere.
- `SET`, `RESET` and `PRAGMA name = value` on a connection no longer wait while another connection's streamed result is
  open. A program that read two results in turn, with `SET threads` on the second connection, could wait forever: the
  `SET` waited for the first result to be read to its end.
- A filter on a table in a database file no longer loses rows that pass it. A scan skips vectors by the statistics of
  the file's segments, and went wrong in four ways. `UPDATE`, `DELETE` and Top-N queries use the same scan, so an
  `UPDATE` or `DELETE` with such a filter left out rows too. The files themselves were right.
  - After a checkpoint dropped a row group whose rows were all deleted, the rows after it were checked by the statistics
    of other rows.
  - Where row groups don't start at a multiple of 2,048 rows (several `INSERT`s with checkpoints), only the statistics
    of some of a vector's rows were checked, when a segment (of strings, mostly) ended within the vector.
  - Segments of strings whose largest value begins with 12 bytes of letters outside ASCII (`'ééééééé'`) were taken for
    segments of only NULLs.
  - In a file that DuckDB wrote, comparisons of LISTs (`l = [1]`) took every segment for one of only NULLs.
- Planning a query with a subquery in an aggregate's argument no longer takes seconds once the subquery's tables are in
  memory: the planner compared such expressions by a text that had all rows of the tables in it (8 s for a table of 20
  million rows, at every run but the first).
- A correlated subquery in an ON clause whose own FROM has a subquery that filters a column of the outer query
  (`EXISTS (SELECT 1 FROM b JOIN (SELECT a.i AS c WHERE a.i > 1) s ON b.k = s.c)`) no longer fails with "Attempted
  to execute an unresolved column reference".
- LATERAL joins and POSITIONAL joins keep the side they gather in a temporary file past the memory limit, instead of
  failing at about 2 GiB.
- `INSERT INTO t SELECT ... FROM t WHERE ...` no longer fails with `INTERNAL Error: index out of bounds` when the
  rows of `t` are still in the database file. The filtered scan looked up the table's row groups again for each one it
  read, and found those the INSERT had added meanwhile; it now reads the rows the table had when the scan started.
- A chain of joins whose build sides each have a million rows or more no longer fails with `INTERNAL Error: a column
  of the child` when a column from below the chain is read above it, as in a row of LEFT joins under an aggregate.
  Each join puts its columns under new names when it compresses them; the operators above now read the last join's.
- A hash join, aggregate or sort gives the memory it holds back when it is done with, not only at the end of the
  query. The recursive part of a recursive CTE is planned again each round, so a recursive CTE with joins in it kept
  the builds of every round counted against `memory_limit`: a query of a few hundred rows (issue 15483's) ran out of
  8 MiB, and now runs in 1 MiB.
- A deep query plan overflowed the stack of a thread with Rust's default 2 MiB when its physical operators were made:
  each level of the plan took 8 KB there, and a chain of 48 EXCEPTs (237 levels) crashed the process, as the corpus
  file `join_order_deep_setop_chain.test` did. A level now takes about a third of that: 64 EXCEPTs plan on 2 MiB, and
  200 on the 8 MiB of a main thread.
- `dynamic_or_filter_threshold` and `join_filter_pushdown` in `disabled_optimizers` were kept for the whole process,
  whichever connection had planned last: a connection's setting could change the join filters of another
  connection, or of another database, planning at the same time. Each connection now plans with its own threshold, and
  each database with its own `disabled_optimizers`. `null_safe_runtime_filter_plan.test` failed 3 to 7 runs in 10 of
  test/sql/join.
- Spill files of a process that was killed (by the system when it ran out of memory, say) stayed in the temporary
  directory for good: one folder had 13 GB of them. The first query of a process that uses a temporary directory now
  deletes the spill files there (`pintail_temp_storage_<pid>_<n>.tmp`) of processes that have ended. Files of running
  processes are kept. Not on Windows yet.
- A hash join that spilled to disk read each spilled partition back whole, and failed with an out-of-memory error
  when the pool had no room for one, as when several joins of a query read theirs at once. A partition that doesn't
  fit is now split into parts by more bits of its keys' hash, its probe rows too, and each part joins on its own
  (up to four times; a key that many rows share can still be too large).
- A hash join with a small build side (under about 32,000 rows) failed with an out-of-memory error when the pool had
  no room left for it, as when in-memory tables fill most of `memory_limit`, though it could have spilled. It now
  spills its rows to the temporary directory instead.
- A join without equality conditions, which can't spill, failed with an out-of-memory error (`could not allocate block
  of size ...`) when hash joins of the same query filled `memory_limit` first, as happened now and then on a busy
  machine. It now takes the room those joins hold, and they spill the rows that come next. What can't spill still has
  to fit in `memory_limit` by itself. Until those joins spill or end, the query can hold more than the limit, by at
  most what they hold.
- A correlated subquery whose join spilled to disk lost the rows of the partitions it spilled: under a tight
  `memory_limit`, `SELECT a.i, (SELECT b.x FROM b WHERE b.x = a.i) FROM a` could return half of `a`'s rows. The join
  inside a DELIM join now gives them after its input, as other joins do.
- `SET debug_force_external = true` makes the operators that can spill (hash joins, aggregates, sorts, results) keep
  at most 64 KiB in memory and spill the rest, as its description says; before, it was accepted and did nothing. It
  doesn't force anything when there is no temporary directory or `max_temp_directory_size` is 0.

- A query that runs past `max_execution_time` fails even when the time runs out while its threads' rows are put
  together into the result, after the last chunk: a `SELECT DISTINCT` of 50 million rows could return them at 57 ms
  with a limit of 50 ms.

- A GROUP BY of many groups stays within `memory_limit`. The groups that threads' tables put into partitions
  weren't counted against the limit, and once some spilled, every thread's groups went into one more table, which
  wasn't counted either: ClickBench's GROUP BY WatchID, ClientIP held over 5 GB with a limit of 2 GB, and the system
  killed it. Those groups now wait in their partitions, each joining its spilled rows as that partition is read
  (2.1 GB). A Parquet scan that adds up groups by their dictionaries gives rows once the aggregate has no room, as
  those totals can't spill, and its read buffers take room that spilling operators hold rather than fail: GROUP BY
  URL with a limit of 2 GB failed with an out-of-memory error and now finishes.

- A `range` or `generate_series` of timestamps or dates too long for a list fails before it builds any of it.
  Planning folds such a range when its bounds are constants, so `EXPLAIN FROM range(<earliest timestamp>, <latest
  timestamp>, INTERVAL '1 hour')` built 100 million values (1.4 s, 4.7 GB of memory) only to drop them for the error;
  it now takes no time and no memory.
- `LOAD` refuses an extension file whose signature slot holds an ed25519 key of small order, such as a slot with
  the scheme byte set and nothing else. For about one file in four such a signature verified, and with
  `allow_unsigned_extensions` on the file loaded as unsigned instead of being refused as corrupt.
- A perfect hash aggregate gives its groups in the order of their values again, the first group column first and
  NULL before the other values, as the C++ baseline does. Since it kept its states by slot, the last group column
  ordered them, so a query with no `ORDER BY` could list its rows in another order: `GROUP BY k, x` gave the groups
  by `x`, and a correlated subquery could put the NULL row first.

- A scan of a table in memory could miss rows after a transaction that deleted rows and committed, when a query
  before the transaction had filtered the table and a write followed the commit (an `INSERT`, say). The commit
  rewrites the rows without saying which moved, and the next write said only what it did itself, so the bounds of
  the table's vectors that the first query worked out were kept although rows had moved into other vectors; a
  filter then skipped a vector that held rows it wanted. A write now drops what was known when one before it went
  unreported.

### Documentation

- A new logo: the pintail now has a neck, an eye and a raised tail. It is the documentation site's icon and
  heads the README.
- The quick start's example table and database file are now `birds` and `birds.db` (were `ducks`).

## 0.1.3

### Changes that may need attention

- Notebook files are saved in format `pintaildb-notebook/2` (each cell's source as a list of its lines), which
  PintailDB 0.1.2 and before can't open. Notebooks of format `/1` are still read.
- Python: `df()` and `fetchdf()` give DECIMAL columns as `float64` and DATE columns as `datetime64[us]`, where they
  gave a `decimal.Decimal` or `datetime.date` object for each value. A `float64` does not hold every decimal exactly:
  `arrow()` and `pl()` keep the exact decimals, and the dates.
- Python: two `pintaildb.connect()` calls on the same file in one process are connections to one database (see
  Python below). Connecting with another `read_only` than the open database has raises `ConnectionException`.
- `SET GLOBAL schema`, `SET GLOBAL search_path` and their `RESET GLOBAL` fail, as these are settings of the session.
  They were taken as settings of the session.
- A bare name given to a table function (`glob(file.csv)`) logs a deprecation warning, which is an error under
  `warnings_as_errors`. Write it as a string (`glob('file.csv')`), or see `table_function_identifier_conversion`
  under COPY and table functions.

### DataFrame API

Queries can be written as method chains over typed expressions, as in Polars, from Python and from Rust. A frame
turns into the same statement SQL parses to, so it is planned and optimized as that SQL is. The manual has a chapter
on it, Frames.

- Python: `con.frame(...)` (a table, a Relation or a pandas, Polars or pyarrow frame), `con.scan_parquet`,
  `scan_csv` and `scan_json` start a frame. Its steps are `filter(col("price") > 3)`, `select`,
  `with_columns(total=col("price") * col("qty"))`, `drop`, `rename`, `group_by(...).agg(...)` (with
  `maintain_order=True` to keep the groups in the order they first come), `sort`, `head` / `slice` / `tail`,
  `unique`, `join` (inner, left, right, full, semi, anti, cross, with expressions as keys:
  `left_on=col("name").str.to_lowercase()`), `join_asof`, `concat`, `union`, `intersect`, `except_`, `pivot`,
  `unpivot`, `explode`, `fill_null`, `drop_nulls`, `with_row_index`, `sample` and `cache`. `collect()` /
  `to_arrow()`, `to_pandas()`, `to_polars()`, `fetchall()`, `show()`, `write_parquet()` and `write_csv()` run it;
  `sql()` and `explain()` show it.
- Python expressions: `col`, `lit`, `when` and `concat` are in `pintaildb`, and `pintaildb.frames` has the rest
  (`len`, `all`, `exclude`, `call`, `sql_expr`). Windows (`col("price").sum().over("region")`,
  `over(order_by=...)`, `rank`, `row_number`, `shift`, `diff`, `cum_sum` / `cum_count` / `cum_min` / `cum_max`,
  `forward_fill` / `backward_fill`), the `Expr.str`, `Expr.dt` and `Expr.list` namespaces, and
  `pintaildb.selectors` (`numeric()`, `string()`, `by_name()`, `matches()`, ..., combined with `|`, `&`, `-`, `~`).
  The type stubs match the module under `mypy.stubtest`.
- A frame's errors name the step that causes them: ``Binder Error: in `select` (step 3): Referenced column
  "pricee" not found``. In Rust, `Frame::diagnose` gives the first step that doesn't bind.
- Rust: `pintaildb::frame` has the same steps and expressions. `Frame::table`, `scan_parquet`, `scan_csv`,
  `scan_json`, `sql` and `values` start a frame; `collect`, `to_arrow`, `stream_arrow`, `schema`, `explain`,
  `to_sql`, `create_table`, `write_parquet` and `write_csv` run or show it. Expressions are `col`, `lit`,
  `when(...).then(...).otherwise(...)`, operators (`+ - * / % ! & |`), comparisons, casts, aggregates, windows
  (`Expr::over`, `over_ordered`, ...), `Expr::str()` / `dt()` / `list()`, selectors (`frame::selectors`) and
  `call(name, args)` for any function.
- Rust: `Connection::query_statement` runs a statement already parsed or built from parts (`pintaildb::ast`), as
  running its text would; `prepare_parsed` prepares one, which gives the names and types of its result without
  running it, and `query_statement_arrow`, `query_statement_stream` and `query_statement_arrow_stream` give its rows
  as their text counterparts do. `Connection::parse` and `Connection::parse_expression` parse with the session's
  settings (`integer_division`, `preserve_identifier_case`, ...); `pintaildb_parser::parse_expression` parses one
  select-list expression.

### SQL

- `strftime` takes TIMESTAMPTZ_NS.
- Syntax errors carry a hint on a second line, found by re-parsing the statement with one token changed: `Did you
  mean "GROUP"?` for a misspelled keyword, `Missing ","` or `Missing ")"`, `Unexpected "WHERE"` for a doubled or
  stray token, or what was expected there (`Expected an expression`). The caret points at the token the hint is
  about.
- `JOIN BY (TYPE single)` works: each left row gets its one match or NULLs. More than one match is an error unless
  `scalar_subquery_error_on_multiple_rows` is off, and then the row gets the last match, as a scalar subquery does.
  `EXPLAIN (SQL)` writes it as `JOIN BY (TYPE SINGLE)`.
- `EXPLAIN` works in a prepared statement. It failed with "EXPLAIN statements is not yet ported" whenever it went
  through one: run with parameters, from Python's `execute()` with values or `con.sql()` with `params=`, and
  `Relation.explain()` of a relation made with `params=`.
- EXPLAIN works on statements that have no query plan (`ALTER`, `SET`, `ATTACH`, `PREPARE`, `CHECKPOINT`, ...),
  showing one operator of the statement's name, and shows the percentage of `LIMIT x%`.
- `@x` is the absolute value of `x`, as `abs(x)`.
- `*COLUMNS(...)` and `UNPACK(expr)` repeat the expression around the star for each column (`[UNPACK(a +
  COLUMNS(['a', 'b']))]` is `[a + a, a + b]`), and an UNPACK without a star, or inside another, is an error.
- `ANALYZE t` and `VACUUM t` count the distinct values of all rows of the table's columns (or the columns named),
  so `stats()` and the join order see a closer `approx_unique` than the sample taken as rows are inserted. They
  checked their arguments and did nothing else.
- A recursive CTE declared `MATERIALIZED`, or any recursive CTE when `cte_inlining` is disabled, runs to the end even
  when a LIMIT reads only part of it, so an error in a later round is raised.
- A recursive CTE with USING KEY runs its recursive part once even when the anchor has no rows.
- A join whose right side has no rows no longer evaluates the join keys of the left side, so a key cast that would
  fail (`BOOLEAN` to `DATE`) does not.
- `EXPLAIN (SQL)` names a `date_part` call with a constant part after the part's own function for every type
  (`main.epoch(ts)`), spells `test_all_types(...)` as the call rather than its rows, and leaves the unread columns
  of DESCRIBE and SHOW rows out. It refuses a Parquet scan that computes `strlen` or `octet_length` itself.
- `FROM t AT (VERSION => ...)` fails with "Catalog type does not support time travel", or with "AT clause cannot
  contain column names" or "... subqueries". It gave "AT clauses is not yet ported".
- `COPY ... (FORMAT name)` of a format no COPY function has fails with "Copy Function with name ... does not
  exist!". `CREATE TABLE ... PARTITIONED BY` / `SORTED BY` say which clause is not supported.
- `CONNECT` and `DISCONNECT` say why they fail, as no database in PintailDB supports `CONNECT`: `CONNECT name` says
  the database is not attached or does not support CONNECT, and `DISCONNECT` that there is no active CONNECT. They
  said they were not yet ported.
- Transaction conflicts quote the table name: `attempting to insert into table "t"`.

### Python

- Two `pintaildb.connect()` calls on the same file in one process are connections to one database, as cursors are, so
  each sees the other's commits. They opened two separate databases on the file, and the one to close last undid the
  other's commits. `Database::open_shared` in the Rust API does the same.
- `close()` and the end of a `with` block close the database when that was its last connection: the write-ahead log
  goes into the file, and the file can be opened again read-only. The database stayed open until Python collected
  the connection object.
- Two streaming results open at once no longer hang: `execute()` of a large query on one connection or cursor, then
  on another, never returned on a machine with 8 or more cores (`SET threads` at the number of cores). The first
  query, with nobody reading its rows, held all the threads, so the second got none. The same held for
  `query_stream` in Rust.
- A relation's `fetchmany` gives `[]` once when its rows run out, so a `while rows := rel.fetchmany(n)` loop ends. It
  ran the query again after the last rows, unless the number of rows was a multiple of `n`. `fetchall`, `df()` and
  `arrow()` after the last rows give none, where they ran the query again.
- Results reach Python faster: the record batches are made on several threads, string columns are copied in one
  piece, and `df()`'s float and datetime columns are made batch by batch on all threads. Of a Parquet file of 9.6
  million rows with 4 DECIMAL and 3 DATE columns, `fetchdf()` takes 0.7 s, where it took 7 to 9 s (with the new
  types of DECIMAL and DATE columns above), `to_arrow_table()` 0.4 s (1.4 s) and `pl()` 0.7 s (1.6 s).

### Notebook

- The **Tables** panel can drop a table or view: the bin at the right of its row asks first, then runs `DROP TABLE` or
  `DROP VIEW` on the notebook's connection. A drop the database refuses says why and keeps the table.
- **Run this and the cells that read name**, in a named SQL cell's ⋯ menu and in Commands, runs the cell and every
  cell that reads its result, directly or through other named cells. Each cell runs after the cells it reads, not in
  the notebook's order, so a cell that joins two named results runs after both, even when it is above them. **Run
  the N cells that read it**, a changed input and **Run the cells that are out of date** use the same order; before,
  a reader placed above what it reads ran first and failed.
- Every cell's result can be scrolled to its end after other cells ran: running a cell, a plan or an export reads the
  rest of the open result first and keeps it, in memory up to 256 MB for all results, then in a file of its own.
  Before, it was closed, and scrolling past its loaded rows asked to run it again. A result whose rest takes over 5
  seconds or 1 GB to read keeps the rows it has, and says how many.
- The chart of a result larger than the rows the page has loaded is worked out by the database, of every row: the
  cell's last statement runs again grouped by the chart's x and split column, with the cell's inputs and the table's
  filter. Before, sums and counts were of the rows loaded, and **Load all rows** went to 1,000,000 rows at most. A
  chart of every row as a point is an even sample of 50,000 rows.
- An HTML report made with `pintaildb notebook FILE --run --report` has the charts of the cells that show their Chart
  tab, of every row of the result, drawn by the notebook itself without a browser. Before, such a report had no
  charts.
- Notebook files diff well under version control: each cell's source is saved as a list of its lines, in a file of
  format `pintaildb-notebook/2` with its keys in one order. Notebooks of format `/1` are still read, and saved as
  `/2`; PintailDB 0.1.2 and before can't open a `/2` notebook.
- `pintaildb notebook diff OLD NEW` shows what changed between two notebooks cell by cell (cells added, removed or
  moved, a source as a line diff), and can be git's diff driver for `.pnb` files.
- Scheduled runs: a notebook keeps a cron line (`"schedule"`, set from the notebook menu's **Schedule…**), and
  `pintaildb notebook schedule DIR` runs the folder's notebooks when theirs say. Each run is recorded with
  `run.json`, an HTML report and a CSV snapshot of each result, compared with the run before (`--history`, also for
  `--run`), and `--webhook URL` is called when a run fails and when the next one succeeds.
- Expectations: a SQL cell can expect something of its result (**+ expect**: rows `= 0`, `≥ 1`, or its first value
  compared with a number or text). The server checks it on every run; a result that doesn't hold fails the cell, so
  Run all, `--run` (exit code 1) and scheduled runs stop there. Notebooks become data tests for CI.
- A notebook as a pipeline step: `--run --set-file inputs.json` takes the inputs from a JSON object, `--output DIR`
  writes each named cell's result as Parquet (or `--output-format csv|json`), and `--json` prints a summary of the
  run (each cell's status, rows and error, the files written) on stdout.
- Connections: the sidebar's Connections section sets up S3 (and S3-compatible), R2, Google Cloud Storage, Azure and
  HTTP credentials as the database's persistent secrets, readable by you alone, checks which one a URL uses, and
  marks the ones the open notebook uses. The notebook file keeps only their names; `--run` stops early, naming any
  the machine lacks.
- A notebook for a team: `pintaildb-server` serves the notebook when its configuration has a `[notebook]` section.
  Users log in with their server password (or through a single sign-on proxy's `trusted_header`), each gets a kernel
  of their own on a database they may open, under its limits and sandbox, and the notebooks are one shared folder.
  Logins count towards the lockout and go to the audit log.
- Building the notebook from source takes its chart library, FacetViz 0.2.3, from npm. It needed a FacetViz checkout
  built next to PintailDB's.

### Extensions

- Extension files can be signed. `pintaildb-pack keygen` makes an ed25519 key pair, `--sign KEY` signs while
  packing, `pintaildb-pack sign` signs a packed file and `pintaildb-pack info` shows who signed one. A file signed
  by a key in the new setting `trusted_extension_keys` loads without `allow_unsigned_extensions`. A file changed
  after it was signed is refused even with unsigned extensions allowed; one signed by a key that is not trusted
  loads only as an unsigned one would. Signed files were refused before.
- `LOAD` of a file that is not a `.pintaildb_extension` file fails with a Permission Error that says so. It gave
  "IO Error: Extension ... not found", or "LOAD statements is not yet ported" for a path without a folder.
- `LOAD` of a name that is neither built in nor installed fails with "Extension "name" not found." and the known
  extensions closest to it (`LOAD motherduk` suggests motherduck). It gave "LOAD statements is not yet ported".
- `ATTACH` of a database file for writing refuses names reserved for extension files (`name.pintaildb_extension`,
  `name.pintaildb_extension.info`), as `COPY ... TO` does. The check ignores case in both.

### Attached databases and storage

- `SET checkpoint_on_detach` (`ENABLED`, `DISABLED`, `DEFAULT`) decides whether DETACH checkpoints the database;
  by default `checkpoint_on_shutdown` does.
- ATTACH of a file whose database was detached while a transaction still holds it fails with "in the process of
  being detached", instead of opening the file twice.
- A checkpoint cuts the free blocks at the end of the database file off it, so the file shrinks after a DROP.
- `RECOVERY_MODE NO_WAL_WRITES` keeps a replayed log until the next CHECKPOINT.
- With `autoload_known_extensions` off, httpfs is no longer loaded on its own, so writing an encrypted database
  needs `force_mbedtls_unsafe`.
- `DROP MACRO` fails if a table's generated column calls the macro, and drops the table under CASCADE.
- `COPY FROM DATABASE ... (SCHEMA)` copies each sequence's current value; `DROP SEQUENCE` finds the tables of other
  schemas that use it; a name that is both a schema and another attached database is an ambiguous reference.
- `CREATE VIEW` and `CREATE MACRO` with a NEAREST join in a database of a storage version before v2.0.0 fail, instead
  of writing what the file can't hold.
- A VARIANT column is refused as the key of an index or a UNIQUE or PRIMARY KEY constraint.
- `force_compression = 'roaring'` on a BOOLEAN column of a file before v1.5.0 stores it uncompressed.
- `pintaildb_memory()` counts the blocks of overflow strings and ZSTD pages as `OVERFLOW_STRINGS`, and
  `pragma_storage_info(..., include_segment_info = true)` lists their block ids.

### COPY and table functions

- `read_csv` and `read_json` with the `schema` option read files whose columns differ: each file is mapped onto the
  schema by its own column names, and a column a file lacks gets the schema's default. `read_csv` failed with
  "Schema mismatch between globbed files"; `read_json` did not take the option.
- A file given as a STRUCT (or VARIANT) of its `filename` and options is read as it is, not as a glob pattern, by
  `read_csv`, `read_json`, `read_parquet` and `glob`. The options `footer_size`, `file_size`,
  `validate_external_file_cache`, `force_full_download` and `last_modified` must have a value of their type, and
  `read_parquet` checks `footer_size` against the file and refuses an `encryption_key` for a file that is not
  encrypted. `read_csv`, `read_json` and `glob` did not take STRUCTs.
- `read_csv(..., file_row_number=true)` and `read_json(..., file_row_number=true)` fail with "The file_row_number
  option is not supported by this reader", as only Parquet has the column. They said it was not yet ported.
- `table_function_identifier_conversion` works: a bare name given to a table function (`glob(file.csv)`) is still
  read as its text but logs a deprecation warning (an error under `warnings_as_errors`); `ENABLE_IMPLICIT_STRING`
  takes it silently and `DISABLE_IMPLICIT_STRING` refuses it. The column lists of COPY (`PARTITION_BY p`,
  `FORCE_QUOTE`, ...) take bare names with no warning. Setting it to anything but the default was refused before.
- `filename_pattern` with `{uuidv7}` names files with a version 7 UUID (it gave a version 4 one), and COPY options
  that need a value (`FILENAME_PATTERN`, `FILE_EXTENSION`, `ROW_GROUP_SIZE`, `ROW_GROUPS_PER_FILE`) are refused
  without one.
- `PER_THREAD_OUTPUT` writes a file for each thread (it wrote one), and with `USE_TMP_FILE false` the file is
  emptied when the copy starts, so a query that fails leaves no old contents behind.
- A table function given the same named parameter twice fails with "Duplicate named argument", before it opens any
  file.
- COPY TO JSON formats TIMESTAMPTZ_NS values and MAP keys with `timestampformat` and `dateformat`, and a list given
  to a BOOLEAN option such as `write_partition_columns` is an error. `read_json` with a `dateformat` or
  `timestampformat` that doesn't parse fails when it is bound.
- `json_execute_serialized_sql` checks VALUES lists as binding does (same lengths, as many expected types and names
  as columns, no incomplete expected types), refuses MAP values whose entries are not key-value pairs and STRUCT
  values with a child of the wrong type, and reads UNION constants.
- The `PARQUET_VARIANT` type name works, as the Parquet extension registers it, and
  `debug_delta_only_variant_encoding_enabled` shows false and can't be set or reset.

### Logging and profiling

- Profiles are written to `profiling_output` in the `html`, `compact`, `graphviz`, `mermaid` and `yaml` formats
  too, not only `json`, and in the `query_tree` format the text profile (its total time and operator tree) is
  written there too, where nothing was. The operator tree of a profile starts at `RESULT_COLLECTOR`, and profiles
  have `parser.total_time`, `planner.binding_time` and the physical planner's `column_binding`, `create_plan` and
  `resolve_types`. The bytes COPY TO writes count in `io.total_bytes_written`.
- With `Metrics` logging on, a profiled query logs each tracked metric with its value, and the timing metrics with
  their start and end time. The metric `storage.wal_replay_entry_count` counts every entry of the log, its version
  and commits too.
- A query that applies OFFSET to rows whose order is not fixed logs a warning that suggests an ORDER BY.
- A failed `LOAD` logs `Failed to load extension <name>: <error>` at INFO.
- The database file logs its opening, its writes (with size and position) and its closing as `FileSystem` trace
  entries.
- `SET warnings_as_errors = true` is refused while logging is off, as there is no logger to turn warnings into
  errors, and NULL is refused.

### Performance

- The threads of a `read_csv` scan wait less for each other: each finds where the part after its own starts while
  the threads before it still look for theirs, from where its own most likely starts, and uses that if it guessed
  right. On a 5 GB file the threads spent 0.8% of their time waiting instead of 6.4%.
- Parquet files are read faster, most of all by queries that read a few of a file's columns or group by a column
  the file stores as a dictionary. The times below are each change's own, on a file of 108 million rows:
  - PintailDB's own page decoder reads pages straight into vectors, where the Arrow reader decoded them into Arrow
    arrays that were then copied. It reads flat columns of integers, decimals stored as integers, dates, floats,
    booleans and strings, in PLAIN and dictionary pages of either version; other files, and files whose pages the
    page index skips, are still read by the Arrow reader, and `parquet_native_decoder = false` reads every file that
    way. `sum` of one column takes 0.25 s of CPU time instead of 0.32 s.
  - A scan sends on only the columns the rest of the query reads, where it sent the unread ones as NULLs through
    every operator above it, and it does the work of the unread columns, the virtual columns and the row numbers
    once per row group, or only when something reads them. Grouping by one column and averaging another takes
    0.25 s, where it took 0.41 s, and `sum` of one column 0.34 s of CPU time instead of 0.43 s.
  - A GROUP BY of string columns with `count`, `sum` and `avg` of integer and decimal columns is worked out by the
    scan, for each row group whose strings are dictionary-encoded: it adds the rows up by dictionary entry and gives
    the aggregate one row per group. `avg` of one column by a string takes 0.37 s of CPU time instead of 0.59 s.
    `parquet_aggregate_in_scan = false` turns it off. Other groupings of a dictionary-encoded column count and sum
    their rows by dictionary index first, then add those totals into the groups.
  - DECIMAL columns stored as INT32 or INT64 are read at that width, where each value was widened to 128 bits and
    narrowed again, and a GROUP BY of up to 16 groups sorts its rows into their groups in one copy. Grouping by one
    column and averaging a DECIMAL takes 0.19 s, where it took 0.41 s.
- Files and queries of thousands of columns bind as fast as narrow ones. Of a Parquet file of 5000 columns and
  40,000 rows, `count(*)` takes 0.06 s (it took 1.3 s), `DESCRIBE` 0.1 s (2.7 s), `SELECT *` 2.1 s (5.7 s) and
  `SELECT * ... LIMIT 5` 2 s (4 s).
- `range` and `generate_series` make their values on all threads, so the query over them runs on all threads too:
  summing 100 million values of `range` takes 0.15 s, where it took 0.65 s, and making a table of 20 million rows
  from it 0.36 s, where it took 1.4 s.
- The first filtered query on a table of a database file whose row groups are not all full (written by several
  threads, or by inserts with a checkpoint after each) no longer reads the whole table first. The bounds of each row
  group come from what the file says of the groups it overlaps, as they do for files of full groups. On TPC-H at
  scale factor 10, the first Q6 takes 0.8 s instead of 15 s, and the 22 queries, each run on its own, 11 s instead of
  159 s.

## 0.1.2

### Installing

- One command installs the shell on Linux and macOS:
  `wget -qO- https://pintaildb.github.io/pintaildb/install.sh | bash`. It downloads the latest release and checks its
  SHA-256.
- The archives are smaller: the one for macOS on Apple silicon is about 20 MB, where it was 193 MB. The binaries have no
  line tables, and the archives for Linux and macOS are `.tar.xz` files.
- The static C library is in an archive of its own, whose name ends in `-static`.

### C API

- `pintaildb.h` is now generated from PintailDB's own C API code (with cbindgen), not from the C++ baseline's header,
  and is in the repository at `crates/pintaildb-capi/include/pintaildb.h`, so a build from source has it too. The
  functions, types and values are the same. The header has fewer comments than before, and no longer has the
  `PINTAILDB_API_VERSION_*` and `PINTAILDB_C_API` macros or the loadable-extension structs.

### Python

- The notebook starts from Python: `pintaildb.notebook("sales.db")` and `con.notebook()` serve it in the background,
  the second on the connection's own database, and `python -m pintaildb notebook` is the shell's command.

### Files

- A `**` in the path of files to read, and a directory given as the path, no longer go into links to directories: a link
  to a directory above it gave the rows of the same files 33 times over. A `**` at the end of a path gives all the
  files, where it gave none.
- A database file can be opened again as soon as it is closed. It could fail with "Conflicting lock is held by another
  process" when a program started from this one still had the file open, or when another thread opened it while it was
  being closed.

### Server

- A query that was cancelled, or whose server was stopped, just before it started now stops. It ran to its end. A cancel
  that comes while a session runs nothing no longer stops the next statement of its transaction.

### Performance

- The first query that needs statistics of a new table with LIST, ARRAY, MAP or STRUCT columns gathers them from typed
  columns on all threads, where it took each value by itself: 7 million rows of a struct and a list took over 20 s of
  CPU and take about 1 s. The statistics are the same.
- So does the first query that needs the least and greatest values of the other columns: on 7 million rows of 17
  columns it took 9 s on one thread and takes 0.7 s. A bound that is a zero still has the sign of the first zero of
  the column. `min` and `max` of FLOAT, DOUBLE and BOOLEAN compare the values themselves, and those of strings look at
  the bytes stored with a string before they read it.
- `CREATE TABLE AS` and `INSERT` into a table in memory keep its statistics as they write the rows, so the first query
  that needs them no longer reads the whole table: for 7 million rows of 17 columns, writing takes 0.2 s more and the
  first `COPY` to a Parquet file takes 0.65 s, where it took 1.2 s. Tables with a GEOMETRY, VARIANT or collated VARCHAR
  column, and rows that went to disk, still have their statistics gathered by the first query.
- `CREATE TABLE AS` into a table in memory runs on all threads, and the rows keep the order of the query: 7 million rows
  of 17 columns from a Parquet file take 0.5 s, where they took 1.6 s, and from another table 0.23 s, where they took
  1.1 s. A table in a database file is still written on one thread.
- `COPY ... TO` a Parquet file of a table in memory always encodes on all threads: one thread could be left with the
  whole file when the others had passed on their rows before it.
- `ORDER BY` takes its rows from all threads and needs less memory to sort them: 7 million rows of 17 columns are sorted
  into a CSV or a Parquet file in about 1.5 s, where they took 3.5 s, and sorting two columns of them takes a third of
  the time. Rows with equal keys keep the order they came in, as before.
- `COPY ... TO` a CSV file writes typed columns and works on all threads: 7 million rows of 17 columns, 1 GB of CSV, are
  written in about 1 s, where they took 16 s. The files are the same as before.
- `COPY ... TO` a JSON file writes typed columns, nested ones too, and works on all threads: 7 million rows of 17
  columns, 2.4 GB of JSON, are written in about 2.5 s. The files are the same as before.
- `COPY ... TO` a Parquet file works on whole columns and on all threads, and takes about a twentieth of the time: 7
  million rows of 17 columns are written in about 1 to 1.5 s, where they took 28 s. Partitioned files gain as much. The
  files are the same as before, whatever the number of threads.
- `read_xlsx` takes 60 to 70% less time on large sheets than in 0.1.0; in 0.1.1 it took about 40% less.
- `read_csv` on several threads waits less for memory on files of many columns: counting the rows of a 5 GB file of 17
  columns takes about 20% less time.
- `read_csv` of a large compressed file on several threads no longer looks through the rest of the file for each part of
  it: 1 GB of CSV compressed with gzip takes 1.7 s, where it took 13 s.
- Reading all of a hive-partitioned Parquet dataset into a result takes less than half the time, and `count(*)` of
  Parquet files reads no column of them.
- `pintaildb -c` keeps only the rows it prints of the last query's result: `SELECT *` of a 5 GB CSV file takes about
  140 MB of memory, where it took 9 GB, and about 25% less time.
- Window functions are faster, and so are aggregates of a `CASE` expression: several TPC-DS queries take 20 to 50% fewer
  CPU cycles. Window functions, `UNION ALL`, `ORDER BY ... LIMIT` of up to 65,536 rows and cross products also run on
  all threads, where one thread did their work, and give their rows in the same order as before: the 99 TPC-DS queries
  take about 28% less time on 8 threads, 2.5 s where they took 3.4 s.
- Joins with small tables are faster, and so are grouping by their columns and sums with a condition on them. A scan
  skips the row groups that no key of the join can match. The 99 TPC-DS queries take about 15% fewer CPU cycles in
  total, and the one that gains most takes 40 ms on one thread, where it took 250 ms.
- Queries on several threads wait less when other programs keep the machine busy: the 22 TPC-H queries took about 30%
  less time next to 8 busy processes.
- `median` of integers takes much less memory: 0.33 GB for 20 million rows, where it took 12.9 GB.

## 0.1.1

### Python

- `df()` gives HUGEINT and UHUGEINT columns to pandas as `float64`, where they were `decimal.Decimal` objects. This
  includes `sum()` of an integer column. Integers beyond 2^53 are rounded: for exact ones, cast in the query
  (`sum(amount)::BIGINT`) or use `fetchall()`. DECIMAL columns, `arrow()` and `pl()` are as before.
- The package's page on PyPI is written for its users: features, examples, supported platforms and links.

### Performance

- `read_xlsx` takes about 40% less time on large sheets.
- Grouping on several threads waits less for memory when the machine is busy, and grouping by a few
  dictionary-compressed columns is a little faster.

## 0.1.0

The first release of PintailDB, a port of the C++ baseline to Rust. It follows the C++ baseline commit `d4eea3f208d`
(see [`docs/UPSTREAM_SYNC.md`](docs/UPSTREAM_SYNC.md)) and is measured against that commit's test
suite.

### Name

- The project is PintailDB. While it was being ported it was called duckrs; the crates are now
  `pintaildb-*`, the shell is `pintaildb` and the C library is `libpintaildb_capi`. The C API keeps
  the C++ baseline's `pintaildb_*` functions and `pintaildb.h`.

### SQL

- 5,666 of the 6,090 test files that run pass (**93.0%**; 6,367 in all, 277 skipped), against the C++ baseline's test suite at commit `d4eea3f208d`. The v1 target was 90%. The phase gates are met: `test/parquet` at 87.4% of its files (gate 80%), `test/sql/cte` at 84.5%.
- The C++ baseline's PEG parser runs the C++ baseline's own grammar: 99.99% of the statements the corpus expects to
  parse are accepted, and every one that parses also transforms and renders back like the C++ baseline's
  `ToString`.
- The binder, the logical planner, the C++ baseline's optimizer rules (filter pushdown, join order,
  statistics propagation, common subplans, CTE inlining, ...) and a vectorized executor with
  hash joins, hash aggregation (with a perfect hash for small integer groups), window functions,
  sorting and out-of-core spilling to the temporary directory.
- The C++ baseline's database file format and write-ahead log: files written by the C++ baseline can be read, and
  checkpoints, compression (including ZSTD, ALP, Roaring and dictionary) and recovery follow C++.
  Corrupt files are reported as C++ reports them. A database file open for writing is locked, so
  another process can't open it at the same time ("Could not set lock on file"), as in the C++ baseline.
- Parquet, CSV (with the C++ baseline's sniffer) and JSON reading and writing.
- TPC-H and TPC-DS: `dbgen` / `dsdgen` (as `CALL` and in a FROM clause), `PRAGMA tpch(n)` /
  `PRAGMA tpcds(n)`, and their queries and answers. TPC-H at scale factor 10 ran at 0.58× of
  the C++ baseline's time in the last measurement.

### Extensions

- Built in, with nothing to install: files over HTTP(S), S3, Google Cloud Storage and Azure, Excel, Avro and
  Iceberg, time zones and collations (ICU), full-text search, `INET` and text encodings.
- Extensions of your own, written in Rust, with `LOAD 'name.pintaildb_extension'`.

### Interfaces

- The `pintaildb` shell, ported from the C++ baseline's CLI (dot commands, output modes, highlighting).
- `pintaildb notebook`: a notebook in the browser, served on this machine. SQL and Markdown cells,
  results that scroll through millions of rows, charts, plans, export to CSV, Parquet or JSON
  lines, and notebooks saved as `.pnb` files. See [`docs/NOTEBOOK.md`](docs/NOTEBOOK.md).
- The Rust API (`pintaildb::Database`, `Connection`, prepared statements, appenders, user-defined
  scalar, aggregate and table functions, replacement scans).
- The C++ baseline's C API (`pintaildb.h`, v1): all 548 functions, including prepared statements, appenders
  (also over a query), data chunks and vectors, Arrow, user-defined functions, casts, types, copy
  functions, config options, profiling, logging, the instance cache, the catalog and threading.
  167 of the 179 test cases of the C++ baseline's C API tests pass.

### Not in 0.1.0

- An event-driven executor and streaming CTEs, and the C API v2. See [`docs/REMAINING_WORK.md`](docs/REMAINING_WORK.md).
