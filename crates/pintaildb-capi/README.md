# pintaildb-capi

The C library of PintailDB, `libpintaildb_capi`, with its header `pintaildb.h`. Programs in C, and in any language that
can call C, use it to run PintailDB inside their own process: open databases, run SQL, read results, load rows, and add
SQL functions of their own.

## Do you need this crate?

Yes, from C, C++ or a language without a PintailDB package. From Rust, use [`pintaildb`](../pintaildb/); from Python,
the [Python package](../pintaildb-python/).

## Get the library

Each [release](https://github.com/pintaildb/pintaildb/releases) has the header and the library for Linux, macOS and
Windows. Or build them from this repository:

```bash
cargo build --release -p pintaildb-capi
```

This writes the library to `target/release/` (`libpintaildb_capi.so`, `.dylib` or `.a`). The header is
[`include/pintaildb.h`](include/pintaildb.h).

## Quick start

Save this as `example.c`:

```c
#include <stdio.h>
#include "pintaildb.h"

int main(void) {
    pintaildb_database db;
    pintaildb_connection con;
    pintaildb_result result;

    /* NULL: a database in memory; or give a file name */
    if (pintaildb_open(NULL, &db) == PintailDBError || pintaildb_connect(db, &con) == PintailDBError) {
        return 1;
    }
    pintaildb_query(con, "CREATE TABLE sales AS SELECT 'Pune' AS city, 40 AS amount", NULL);

    if (pintaildb_query(con, "SELECT city, amount FROM sales", &result) == PintailDBError) {
        fprintf(stderr, "%s\n", pintaildb_result_error(&result));
    } else {
        for (idx_t row = 0; row < pintaildb_row_count(&result); row++) {
            char *city = pintaildb_value_varchar(&result, 0, row);   /* column, row */
            printf("%s: %d\n", city, pintaildb_value_int32(&result, 1, row));
            pintaildb_free(city);
        }
    }
    pintaildb_destroy_result(&result);

    pintaildb_disconnect(&con);
    pintaildb_close(&db);
    return 0;
}
```

Compile and run it from the root of this repository:

```bash
cc -std=c11 -Icrates/pintaildb-capi/include example.c -Ltarget/release -lpintaildb_capi \
   -Wl,-rpath,"$PWD/target/release" -o example
./example
```

It prints `Pune: 40`.

## More examples

### Pass values to a query

Parameters are numbered from 1:

```c
pintaildb_prepared_statement stmt;
if (pintaildb_prepare(con, "INSERT INTO sales VALUES (?, ?)", &stmt) == PintailDBError) {
    fprintf(stderr, "%s\n", pintaildb_prepare_error(stmt));
} else {
    pintaildb_bind_varchar(stmt, 1, "Delhi");
    pintaildb_bind_int32(stmt, 2, 20);
    pintaildb_execute_prepared(stmt, NULL);
}
pintaildb_destroy_prepare(&stmt);
```

### Add many rows

An appender is much faster than `INSERT` statements:

```c
pintaildb_appender appender;
pintaildb_appender_create(con, NULL, "sales", &appender);   /* NULL: the default schema */
for (int i = 0; i < 1000; i++) {
    pintaildb_append_varchar(appender, "Pune");
    pintaildb_append_int32(appender, i);
    pintaildb_appender_end_row(appender);
}
if (pintaildb_appender_close(appender) == PintailDBError) {
    fprintf(stderr, "%s\n", pintaildb_appender_error(appender));
}
pintaildb_appender_destroy(&appender);
```

What you make, you destroy: each `pintaildb_open`, `pintaildb_connect`, `pintaildb_prepare` and result has a function
that frees it. Give each thread a connection of its own.

## Learn more

- [The C API in the manual](https://pintaildb.github.io/pintaildb/interfaces/c-api/): reading large results, errors,
  threads and a complete program
- [`include/pintaildb.h`](include/pintaildb.h): every function, documented
- [`DESIGN.md`](DESIGN.md): how the library works, how to add a function, and what each file does
