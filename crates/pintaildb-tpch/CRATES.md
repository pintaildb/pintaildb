# pintaildb-tpch

**THE TPC SOFTWARE IS AVAILABLE WITHOUT CHARGE FROM TPC.**

Generates the data of the TPC-H benchmark in pure Rust, and has its 22 queries and their expected answers. It is part
of [PintailDB](https://crates.io/crates/pintaildb), an analytical SQL database that runs inside your program.
PintailDB is a Rust port of [DuckDB](https://duckdb.org).

## With SQL

It is built into [`pintaildb`](https://crates.io/crates/pintaildb), so you don't need to add it to run the benchmark:

```rust
use pintaildb::{Database, Result};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("CALL dbgen(sf = 0.01)")?; // scale factor 1 is about 1 GB
    let result = con.query("PRAGMA tpch(1)")?; // query 1
    assert_eq!(result.row_count(), 4);
    Ok(())
}
```

## On its own

Use the crate directly to generate the rows for another program:

```bash
cargo add pintaildb-tpch
```

```rust
use pintaildb_tpch::{DBGenGenerator, TpchTable, get_query};

let mut orders = 0;
for (table, chunk) in DBGenGenerator::new(0.01, 1, None).unwrap() {
    if table == TpchTable::Orders {
        orders += chunk.len();
    }
}
assert_eq!(orders, 15_000);

println!("{}", get_query(1).unwrap());
```

Rows come in column chunks of up to 2,048, so any scale factor fits in memory. The generator itself uses about 300 MB.
Expected answers are included for scale factors 0.01, 0.1 and 1.

## Project status

PintailDB is in beta, and its 0.x versions may still change. It needs Rust 1.95 or later.

## Where it comes from

PintailDB is a Rust port of [DuckDB](https://duckdb.org) and keeps its SQL dialect and file format. DuckDB's code is
used under its MIT licence. PintailDB is not affiliated with or endorsed by DuckDB Labs or the DuckDB Foundation.

## Links

- [Benchmarks](https://pintaildb.github.io/pintaildb/more/benchmarks/)
- [The `pintaildb` crate](https://crates.io/crates/pintaildb)
- [API documentation](https://docs.rs/pintaildb-tpch)
- [Source code](https://github.com/pintaildb/pintaildb)
- [Report a problem](https://github.com/pintaildb/pintaildb/issues)

This crate is a port of the TPC's own generator and is under the TPC's end user licence agreement, in `LICENSE`, not
the MIT licence of the rest of PintailDB.
