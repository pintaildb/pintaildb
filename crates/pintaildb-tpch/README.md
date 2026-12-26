# pintaildb-tpch

**THE TPC SOFTWARE IS AVAILABLE WITHOUT CHARGE FROM TPC.**

Generates the data of the TPC-H benchmark, and has its 22 queries and their expected answers.

## Do you need this crate?

To run the benchmark in PintailDB, no: it is built into [`pintaildb`](../pintaildb/), the shell and the Python
package. Add it to generate the rows for another program:

```bash
cargo add pintaildb-tpch
```

## Examples

### In SQL

```sql
CALL dbgen(sf = 1);   -- makes the 8 tables; scale factor 1 is about 1 GB
PRAGMA tpch(1);       -- runs query 1

SELECT query FROM tpch_queries() WHERE query_nr = 6;  -- the text of a query
```

### In Rust, with a database

```rust
use pintaildb::{Database, Result};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("CALL dbgen(sf = 0.01)")?;
    let result = con.query("PRAGMA tpch(1)")?;
    assert_eq!(result.row_count(), 4);
    Ok(())
}
```

### On its own

The generator gives column chunks of up to 2,048 rows, so any scale factor fits in memory:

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

Expected answers are included for scale factors 0.01, 0.1 and 1.

## Learn more

- [Benchmarks in the manual](https://pintaildb.github.io/pintaildb/more/benchmarks/)
- [API documentation](https://docs.rs/pintaildb-tpch)
- [`DESIGN.md`](DESIGN.md): how rows are generated, and what each file does

This crate is under the TPC's end user licence agreement, in [`LICENSE`](LICENSE), not the MIT licence of the rest of
PintailDB.
