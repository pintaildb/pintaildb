# A database file that doesn't open

This page is for a database file that gives an error like this one when it is opened, or when a query reads a table
of it:

```text,no-check
Data Corruption Error: Corrupt database file: computed checksum 11128615889777974250 does not match stored checksum 18224259855313648 in block at location 12288
This block holds metadata. If the damage is from a crash during a checkpoint, the data may all be there: ATTACH the file with (READ_ONLY, IGNORE_METADATA_CHECKSUMS) to read it. See https://pintaildb.github.io/pintaildb/storage/damaged/
```

Every block of the file has a checksum. Here a block does not have the one it says, so the file was not written whole,
or was changed since.

## First, keep the file

Make a copy of the database file **and of the files beside it** whose names start with its name, `shop.db.wal` above
all, and work on the copy. The write-ahead log in `shop.db.wal` has the changes confirmed since the last checkpoint:
without it they are lost, and nothing in the database file says that there were any.

```bash
mkdir rescue
cp shop.db* rescue/
cd rescue
```

If you have a backup that is recent enough, use that: only its checksums say for certain that all is as it was.

## Which damage it is

| The error | What it is | What helps |
|---|---|---|
| `... does not match stored checksum ...` and `This block holds metadata` | A block of the *metadata*, which says what tables there are and where their rows are | This page, if a crash did it |
| `... does not match stored checksum ...` without that | A block of rows | A backup. The other tables and columns can still be read |
| `block ... is past the end of the file` with a number of 19 digits | Rows that a `CHECKPOINT` of 0.1.0 to 0.1.3 lost | [Rescue a damaged table](file.md#rescue-a-damaged-table) |

The first kind is what releases up to 0.2.0 could leave when the process was killed, or the power went, in the
middle of a [checkpoint](file.md#the-write-ahead-log-and-checkpoints). Such a checkpoint wrote new metadata to the
unused parts of a block, and the crash left the block partly written. What the last finished checkpoint needs of the
block is all still there, and the log has everything since. Only the checksum, which is of the whole block, is wrong.
Later releases keep a copy of a block while they write over it, and open such a file on their own.

A failing disk or another program that wrote to the file can give the same error, and then the metadata itself may be
wrong. Most such damage gives an error below too, but some can't be told: a name, a number of rows or a value can then be
another one. That is why this has to be asked for, and why the [last step](#check-the-result) matters.

## Open it

Start the shell without a file, and attach the damaged one with `IGNORE_METADATA_CHECKSUMS`:

```bash
pintaildb
```

```sql,no-run
ATTACH 'shop.db' AS old (READ_ONLY, IGNORE_METADATA_CHECKSUMS);
```

```text,no-check
┌───────────────┬──────────┬─────────────┬──────────────┬───────────────────┬──────────────────────┬───────────┬────────────────────┐
│ database_name │ block_id │ file_offset │ parts_in_use │  stored_checksum  │  computed_checksum   │ log_bytes │ log_bytes_left_out │
│    varchar    │  int64   │    int64    │    int64     │      uint64       │        uint64        │   int64   │       int64        │
├───────────────┼──────────┼─────────────┼──────────────┼───────────────────┼──────────────────────┼───────────┼────────────────────┤
│ old           │        0 │       12288 │            4 │ 18224259855313648 │ 11128615889777974250 │       636 │                  0 │
└───────────────┴──────────┴─────────────┴──────────────┴───────────────────┴──────────────────────┴───────────┴────────────────────┘
```

In Python:

```python
import pintaildb

con = pintaildb.connect()
print(con.execute(
    "ATTACH 'shop.db' AS old (READ_ONLY, IGNORE_METADATA_CHECKSUMS)"
).fetchall())
```

The option needs `READ_ONLY`, and the damaged file is not changed. It is only for this `ATTACH`; no setting turns it on.
The result has a row for each block whose checksum it ignored, and is empty if all of them were right. A warning for each
goes to the log as well.

- `block_id` and `file_offset` say which block it is, and `parts_in_use` how many of its 64 parts the last checkpoint
  uses. Only those are read.
- `log_bytes` is the size of the write-ahead log that was read, and `log_bytes_left_out` how much at its end is not a
  whole commit. After a crash that is the commit that was being written, which was never confirmed.
- **If `log_bytes` is `NULL`, there was no log beside the file.** If you expected one, look for it before you go on: the
  database is then as of its last checkpoint.

All that the metadata says is read right away, and the `ATTACH` fails if it makes no sense. The checksums of the blocks
with rows are checked as always. A damaged log is an error too, or gives [a warning](#part-of-the-log-was-left-out).

If rows are damaged as well (`block ... is past the end of the file`), add `SKIP_DAMAGED_ROWS`. The result is then the
list of the rows left out, and the blocks are in the log.

An encrypted database can't be opened this way: a block that was written over in part can't be decrypted.

## Copy everything into a new file

```sql,no-run
ATTACH 'shop-new.db' AS new;
COPY FROM DATABASE old TO new;
```

This copies the schemas, tables with their rows and constraints, indexes, views, macros, sequences and types. What
`COMMENT ON` said is not copied; write it again if you need it.

If the copy stops with an error at one table, copy the others one by one, with `CREATE TABLE new.orders AS FROM
old.orders`.

## Check the result

Compare the number of rows of each table:

```sql,no-run
SELECT table_name, estimated_size, database_name
FROM pintaildb_tables()
WHERE database_name IN ('old', 'new')
ORDER BY ALL;
```

and the rows themselves, which gives 0 twice if a table is the same in both:

```sql,no-run
SELECT count(*) FROM (FROM old.orders EXCEPT ALL FROM new.orders);
SELECT count(*) FROM (FROM new.orders EXCEPT ALL FROM old.orders);
```

That says that the copy is right, not that the damaged file was. So look at the data too: the newest rows, totals that
you know, what your last changes were. After a crash during a checkpoint all of it should be there. If something is
wrong or the disk may be failing, trust a backup more.

Then use the new file in place of the old one, and **keep the damaged file with its log** until you are sure that nothing
is missing.

## Part of the log was left out

A database can also open with a warning like this one:

```text,no-check
WARNING: Part of the write-ahead log "shop.db.wal" could not be read. Its last 825 of 1386 bytes, from byte 561 on, were left out, and with them the changes of at least 6 commits. Damage to the file or a power cut can be the reason. A copy of the log is in "shop.db.wal.damaged". See https://pintaildb.github.io/pintaildb/storage/damaged/#part-of-the-log-was-left-out
```

The write-ahead log has the changes since the last checkpoint. Somewhere in it is an entry that can't be read, with the
end of a commit behind it. The database has every commit before that entry; **the changes from there on are missing**. A
failing disk, a copy that went wrong or another program that wrote to the file can do this. A crash of PintailDB does not:
it leaves only the last commit unfinished, which was never confirmed, and that gives no warning. A power cut
can be the reason if another program that uses this file format wrote the log: it may write the commits of several
connections together, and then some that it never confirmed can be among those missing.

If you have a backup from after the changes, use it. Otherwise look at what your last changes were, and make those that
are missing again.

### The copy of the log

Opening the database for writing puts what could be read into the database file and removes the log. So before that, the
log is copied, to its name with `.damaged` (`.damaged2` and so on if there are others).

- **It holds data of the database**: the rows of the changes since the last checkpoint. It has the permissions of the log,
  and that of an encrypted database is encrypted.
- PintailDB doesn't read it again, and never deletes it. **You can delete it** once you are sure that you don't need
  what is missing.
- If the log can't be copied, because the disk is full or the folder can't be written, the database can only be read, and
  the log stays as it is. The warning says why, and so does the error of a statement that writes. Free some space or allow
  writing to the folder, then open it again.
- Opened with `READ_ONLY`, nothing is removed, so nothing is copied.

### Where the warning shows

The shell prints it to standard error, Python raises a `RuntimeWarning`, and the server writes it to its log. An `ATTACH`
also writes it to the [log of the engine](../config/pragmas.md), if that is on. Rust programs ask for it with
`Database::take_warnings`.

Programs that use the C library and the browser version don't show it. There, a file with a name that ends in `.wal.damaged` beside
the database tells of it.

Some damage looks the same as a crash and gives no warning: a log that was cut off, one that has only zeros from the end
of a commit on, and some damage of the last commit. Logs of very old versions, which have no checksums, are not checked for
this either.
