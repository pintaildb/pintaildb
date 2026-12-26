# C API

The C library `libpintaildb_capi` lets programs in C, and in any language that can call C, use PintailDB in-process.
Its functions are declared in the header `pintaildb.h` and are all named `pintaildb_*`.

## Getting the library

### From a release

Each [release](https://github.com/pintaildb/pintaildb/releases) has archives for Linux, macOS and Windows with
everything you need. This is the one for macOS on Apple silicon, with `VERSION` for the release's version:

```text
pintaildb-vVERSION-aarch64-apple-darwin/
  bin/pintaildb
  include/pintaildb.h
  lib/libpintaildb_capi.dylib      (libpintaildb_capi.so on Linux)
```

```bash
tar xf pintaildb-vVERSION-aarch64-apple-darwin.tar.xz
```

The static library is in an archive of its own, with the header:

```text
pintaildb-vVERSION-aarch64-apple-darwin-static/
  include/pintaildb.h
  lib/libpintaildb_capi.a
```

Up to release 0.1.1, one `.tar.gz` archive has both libraries.

### From source

```bash
git clone https://github.com/pintaildb/pintaildb.git
cd pintaildb
cargo build --release -p pintaildb-capi
```

This writes `target/release/libpintaildb_capi.dylib` (`.so` on Linux) and `target/release/libpintaildb_capi.a`. The
header is `crates/pintaildb-capi/include/pintaildb.h` in the same checkout.

## Compiling and linking

Include the header and link with `-lpintaildb_capi`. Point the compiler at the folders with `-I` and `-L`. In these
commands `pintail/` is the folder you unpacked (or one where you put the header and the library):

```bash
# macOS
cc -std=c11 -Ipintail/include example.c -Lpintail/lib -lpintaildb_capi \
   -Wl,-rpath,"$PWD/pintail/lib" -o example

# Linux
cc -std=c11 -Ipintail/include example.c -Lpintail/lib -lpintaildb_capi \
   -Wl,-rpath,'$ORIGIN/pintail/lib' -o example
```

The `-rpath` option records where the shared library is, so the program finds it when it runs. Without it, set
`DYLD_LIBRARY_PATH` (macOS) or `LD_LIBRARY_PATH` (Linux) to the `lib` folder, or install the library where the
system looks for libraries. On Linux, `$ORIGIN` means the folder the program is in; the single quotes keep the
shell from expanding it.

To link the static library instead, unpack its archive as `pintail/` and give the library's path
(`pintail/lib/libpintaildb_capi.a`) in place of `-lpintaildb_capi`. It needs some system libraries as well. On macOS
this links:

```bash
cc -std=c11 -Ipintail/include example.c pintail/lib/libpintaildb_capi.a \
   -framework CoreFoundation -framework Security -framework SystemConfiguration -liconv -o example
```

In a source checkout, this command lists the libraries your platform needs:

```bash
cargo rustc --release -p pintaildb-capi --crate-type staticlib -- --print native-static-libs
```

## Opening, connecting and querying

The basic objects are handles that you make and then destroy:

| Handle | Made by | Destroyed by |
|---|---|---|
| `pintaildb_database` | `pintaildb_open`, `pintaildb_open_ext` | `pintaildb_close` |
| `pintaildb_connection` | `pintaildb_connect` | `pintaildb_disconnect` |
| `pintaildb_result` | `pintaildb_query`, `pintaildb_execute_prepared` | `pintaildb_destroy_result` |
| `pintaildb_prepared_statement` | `pintaildb_prepare` | `pintaildb_destroy_prepare` |
| `pintaildb_appender` | `pintaildb_appender_create` | `pintaildb_appender_destroy` |
| `pintaildb_data_chunk` | `pintaildb_fetch_chunk` | `pintaildb_destroy_data_chunk` |

Functions that can fail return `pintaildb_state`, either `PintailDBSuccess` or `PintailDBError`.

```c
pintaildb_database db;
pintaildb_connection con;
pintaildb_result result;

if (pintaildb_open("analytics.db", &db) == PintailDBError) {   /* NULL or ":memory:" for in memory */
    /* handle the error */
}
if (pintaildb_connect(db, &con) == PintailDBError) {
    /* handle the error */
}

/* NULL: no result wanted */
pintaildb_query(con, "CREATE TABLE t (i INTEGER, s VARCHAR)", NULL);

if (pintaildb_query(con, "INSERT INTO t VALUES (1, 'a'), (2, NULL)",
                    &result) == PintailDBError) {
    fprintf(stderr, "%s\n", pintaildb_result_error(&result));
}
printf("%llu rows inserted\n", (unsigned long long)pintaildb_rows_changed(&result));
pintaildb_destroy_result(&result);

pintaildb_disconnect(&con);
pintaildb_close(&db);
```

`pintaildb_query` runs one or more statements separated by `;` and keeps the result of the last one. Always call
`pintaildb_destroy_result` on a result you passed in, whether the query succeeded or not.

A file database is made if it does not exist. A commit goes to its write-ahead log first; the log goes into the
file on `CHECKPOINT`, when it gets large, and when the database is closed.

### Configuration

To set options when you open a database, make a configuration and use `pintaildb_open_ext`. It also gives you the
error message if the open fails, which you free with `pintaildb_free`:

```c
pintaildb_config config;
char *error = NULL;

pintaildb_create_config(&config);
pintaildb_set_config(config, "threads", "4");
pintaildb_set_config(config, "memory_limit", "2GB");
pintaildb_set_config(config, "access_mode", "READ_ONLY");

if (pintaildb_open_ext("analytics.db", &db, config, &error) == PintailDBError) {
    fprintf(stderr, "open failed: %s\n", error);
    pintaildb_free(error);
}
pintaildb_destroy_config(&config);
```

`pintaildb_set_config` returns `PintailDBError` for an option it does not know or a value it can't take.
`access_mode` (`READ_ONLY` or `READ_WRITE`) says how the file opens; the other options are set as `SET GLOBAL`
would set them. You can also run `SET` statements once you are connected.

## Reading values

The simplest way to read a result is a value at a time, by column and row:

```c
pintaildb_query(con, "SELECT i, s FROM t ORDER BY i", &result);

idx_t columns = pintaildb_column_count(&result);
idx_t rows = pintaildb_row_count(&result);
for (idx_t col = 0; col < columns; col++) {
    printf("%s\t", pintaildb_column_name(&result, col));
}
printf("\n");
for (idx_t row = 0; row < rows; row++) {
    for (idx_t col = 0; col < columns; col++) {
        if (pintaildb_value_is_null(&result, col, row)) {
            printf("NULL\t");
        } else {
            char *text = pintaildb_value_varchar(&result, col, row);
            printf("%s\t", text);
            pintaildb_free(text);
        }
    }
    printf("\n");
}
pintaildb_destroy_result(&result);
```

There is an accessor per type: `pintaildb_value_boolean`, `pintaildb_value_int32`, `pintaildb_value_int64`,
`pintaildb_value_double`, `pintaildb_value_date`, `pintaildb_value_timestamp`, `pintaildb_value_varchar` and more. A
string from `pintaildb_value_varchar` is yours: free it with `pintaildb_free`. `pintaildb_column_type` gives a
column's type as a `pintaildb_type` (`PINTAILDB_TYPE_INTEGER`, `PINTAILDB_TYPE_VARCHAR`, ...).

These accessors are easy to use but slow for large results, and the header marks them as deprecated. For many rows,
read data chunks.

## Data chunks

A result can be read as data chunks of up to 2048 rows (`pintaildb_vector_size()`). Each column of a chunk is a
vector, whose data is a plain C array of the column's type:

```c
pintaildb_data_chunk chunk;
while ((chunk = pintaildb_fetch_chunk(result)) != NULL) {
    idx_t rows = pintaildb_data_chunk_get_size(chunk);
    pintaildb_vector vector = pintaildb_data_chunk_get_vector(chunk, 0);
    int64_t *data = (int64_t *)pintaildb_vector_get_data(vector);
    uint64_t *validity = pintaildb_vector_get_validity(vector);   /* NULL when no row is NULL */
    for (idx_t row = 0; row < rows; row++) {
        if (pintaildb_validity_row_is_valid(validity, row)) {
            printf("%lld\n", (long long)data[row]);
        }
    }
    pintaildb_destroy_data_chunk(&chunk);
}
```

The C type of the data follows the column type: `int32_t` for `INTEGER`, `int64_t` for `BIGINT`, `double` for
`DOUBLE`, `pintaildb_date` (days) for `DATE`, `pintaildb_timestamp` (microseconds) for `TIMESTAMP`, and
`pintaildb_string_t` for `VARCHAR` and `BLOB`. Read a string's bytes with `pintaildb_string_t_data` and its length
with `pintaildb_string_t_length`; the bytes are not NUL-terminated. Use `pintaildb_vector_get_column_type` to check
a vector's type.

`pintaildb_fetch_chunk` returns `NULL` after the last chunk. Read a result either with the value accessors or with
chunks, not both.

The library also has Arrow functions (`pintaildb_query_arrow`, `pintaildb_data_chunk_to_arrow`,
`pintaildb_arrow_scan`) that use the Arrow C data interface, so results and inputs can be shared with Arrow
libraries without copying them row by row.

## Prepared statements

Prepare a statement once and run it many times with different values. Parameters are written `?` or `$1`, `$2`,
..., and are numbered from 1:

```c
pintaildb_prepared_statement stmt;
if (pintaildb_prepare(con, "INSERT INTO t VALUES (?, ?)", &stmt) == PintailDBError) {
    fprintf(stderr, "%s\n", pintaildb_prepare_error(stmt));
    pintaildb_destroy_prepare(&stmt);
    return 1;
}
for (int i = 10; i < 13; i++) {
    pintaildb_bind_int32(stmt, 1, i);
    pintaildb_bind_varchar(stmt, 2, "x");
    pintaildb_execute_prepared(stmt, NULL);
}
pintaildb_bind_int32(stmt, 1, 99);
pintaildb_bind_null(stmt, 2);
pintaildb_execute_prepared(stmt, NULL);
pintaildb_destroy_prepare(&stmt);
```

There is a bind function per type (`pintaildb_bind_boolean`, `pintaildb_bind_int64`, `pintaildb_bind_double`,
`pintaildb_bind_date`, `pintaildb_bind_blob`, ...) and `pintaildb_bind_value` for a `pintaildb_value`.
`pintaildb_nparams` gives the number of parameters. A prepare that fails still makes a statement handle:
read the error with `pintaildb_prepare_error`, then destroy it.

## The appender

The appender loads rows into a table much faster than `INSERT` statements. Append the values of a row in column
order, then end the row:

```c
pintaildb_appender appender;
if (pintaildb_appender_create(con, NULL, "t", &appender) == PintailDBError) {   /* NULL: the default schema */
    fprintf(stderr, "%s\n", pintaildb_appender_error(appender));
}
for (int i = 0; i < 1000; i++) {
    pintaildb_append_int32(appender, i);
    pintaildb_append_varchar(appender, "row");
    pintaildb_appender_end_row(appender);
}
pintaildb_append_int32(appender, -1);
pintaildb_append_null(appender);
pintaildb_appender_end_row(appender);

if (pintaildb_appender_close(appender) == PintailDBError) {
    fprintf(stderr, "%s\n", pintaildb_appender_error(appender));
}
pintaildb_appender_destroy(&appender);
```

There is an append function per type (`pintaildb_append_bool`, `pintaildb_append_int64`, `pintaildb_append_double`,
`pintaildb_append_date`, `pintaildb_append_timestamp`, `pintaildb_append_blob`, ...), plus
`pintaildb_append_default` for a column's default and `pintaildb_append_data_chunk` to append a whole chunk. A
value of another type is cast to the column's type. Rows are written when you call `pintaildb_appender_flush`,
`pintaildb_appender_close` or `pintaildb_appender_destroy`, and on their own as they pile up. Close the appender and
check the result before you destroy it, so you see an error from the last flush.

## Errors

Every function that can fail returns `PintailDBError`. Where the message is depends on the object:

| Failed call | Message |
|---|---|
| `pintaildb_query`, `pintaildb_execute_prepared` | `pintaildb_result_error(&result)`; `pintaildb_result_error_type(&result)` gives its kind, such as `PINTAILDB_ERROR_CATALOG` |
| `pintaildb_prepare` | `pintaildb_prepare_error(stmt)` |
| `pintaildb_appender_*`, `pintaildb_append_*` | `pintaildb_appender_error(appender)` |
| `pintaildb_open_ext` | the `out_error` string, which you free with `pintaildb_free` |

The messages belong to their object; don't free them, and copy them if you need them after you destroy the object.

## Threads

One `pintaildb_database` can be shared by many threads. Give each thread its own `pintaildb_connection`: calls on
one connection run one at a time, so threads that share a connection wait for each other. A connection has its own
transaction, set with `BEGIN`, `COMMIT` and `ROLLBACK` statements.

`pintaildb_interrupt(con)`, called from another thread, stops the query running on `con`.

## A complete example

This program makes a table, loads it with an appender, runs a prepared query and reads the result as chunks:

```c
#include <stdio.h>
#include <stdlib.h>
#include "pintaildb.h"

int main(void) {
    pintaildb_database db = NULL;
    pintaildb_connection con = NULL;
    pintaildb_result result;

    /* Open a database file (NULL or ":memory:" for one in memory) and connect. */
    if (pintaildb_open("cities.db", &db) == PintailDBError) {
        fprintf(stderr, "could not open the database\n");
        return 1;
    }
    if (pintaildb_connect(db, &con) == PintailDBError) {
        fprintf(stderr, "could not connect\n");
        pintaildb_close(&db);
        return 1;
    }

    /* A statement whose result you don't need: pass NULL. */
    if (pintaildb_query(con,
                        "CREATE OR REPLACE TABLE cities ("
                        "name VARCHAR, country VARCHAR, population BIGINT)",
                        NULL) == PintailDBError) {
        fprintf(stderr, "CREATE TABLE failed\n");
        return 1;
    }

    /* Load rows with an appender. */
    pintaildb_appender appender;
    if (pintaildb_appender_create(con, NULL, "cities", &appender) == PintailDBError) {
        fprintf(stderr, "appender: %s\n", pintaildb_appender_error(appender));
        pintaildb_appender_destroy(&appender);
        return 1;
    }
    const char *names[] = {"Paris", "Lyon", "Berlin", "Atlantis"};
    const char *countries[] = {"FR", "FR", "DE", "FR"};
    const int64_t populations[] = {2100000, 520000, 3600000, 0};
    for (int i = 0; i < 4; i++) {
        pintaildb_append_varchar(appender, names[i]);
        pintaildb_append_varchar(appender, countries[i]);
        if (populations[i] > 0) {
            pintaildb_append_int64(appender, populations[i]);
        } else {
            pintaildb_append_null(appender);
        }
        if (pintaildb_appender_end_row(appender) == PintailDBError) {
            fprintf(stderr, "appender: %s\n", pintaildb_appender_error(appender));
        }
    }
    if (pintaildb_appender_close(appender) == PintailDBError) {
        fprintf(stderr, "appender: %s\n", pintaildb_appender_error(appender));
    }
    pintaildb_appender_destroy(&appender);

    /* A prepared statement with a parameter. */
    pintaildb_prepared_statement stmt;
    if (pintaildb_prepare(con,
                          "SELECT name, population FROM cities "
                          "WHERE country = $1 ORDER BY name",
                          &stmt) == PintailDBError) {
        fprintf(stderr, "prepare: %s\n", pintaildb_prepare_error(stmt));
        pintaildb_destroy_prepare(&stmt);
        return 1;
    }
    pintaildb_bind_varchar(stmt, 1, "FR");
    if (pintaildb_execute_prepared(stmt, &result) == PintailDBError) {
        fprintf(stderr, "execute: %s\n", pintaildb_result_error(&result));
        pintaildb_destroy_result(&result);
        pintaildb_destroy_prepare(&stmt);
        return 1;
    }
    pintaildb_destroy_prepare(&stmt);

    /* Read the result a chunk at a time, as typed column data. */
    pintaildb_data_chunk chunk;
    while ((chunk = pintaildb_fetch_chunk(result)) != NULL) {
        idx_t rows = pintaildb_data_chunk_get_size(chunk);
        pintaildb_vector name_vector = pintaildb_data_chunk_get_vector(chunk, 0);
        pintaildb_vector population_vector = pintaildb_data_chunk_get_vector(chunk, 1);
        pintaildb_string_t *name_data = (pintaildb_string_t *)pintaildb_vector_get_data(name_vector);
        int64_t *population_data = (int64_t *)pintaildb_vector_get_data(population_vector);
        uint64_t *population_validity = pintaildb_vector_get_validity(population_vector);
        for (idx_t row = 0; row < rows; row++) {
            printf("%.*s: ", (int)pintaildb_string_t_length(name_data[row]),
                   pintaildb_string_t_data(&name_data[row]));
            if (pintaildb_validity_row_is_valid(population_validity, row)) {
                printf("%lld\n", (long long)population_data[row]);
            } else {
                printf("NULL\n");
            }
        }
        pintaildb_destroy_data_chunk(&chunk);
    }
    pintaildb_destroy_result(&result);

    /* A failed query: the result holds the error message. */
    if (pintaildb_query(con, "SELECT * FROM no_such_table", &result) == PintailDBError) {
        printf("error: %s\n", pintaildb_result_error(&result));
    }
    pintaildb_destroy_result(&result);

    pintaildb_disconnect(&con);
    pintaildb_close(&db);
    return 0;
}
```

Build and run it (macOS; on Linux use the `$ORIGIN` form shown above):

```bash
cc -std=c11 -Ipintail/include example.c -Lpintail/lib -lpintaildb_capi \
   -Wl,-rpath,"$PWD/pintail/lib" -o example
./example
```

```text
Atlantis: NULL
Lyon: 520000
Paris: 2100000
error: Catalog Error: Table with name no_such_table does not exist!
...
```

## More

The header has much more than this page covers: values and logical types of every kind (lists, structs, maps,
decimals), table descriptions, pending (step-by-step) execution, profiling information, and user-defined scalar,
aggregate, table, cast and copy functions written in C. Each function is documented in `pintaildb.h`. The
crate's [`DESIGN.md`](https://github.com/pintaildb/pintaildb/blob/main/crates/pintaildb-capi/DESIGN.md) lists which
source file implements each area.
