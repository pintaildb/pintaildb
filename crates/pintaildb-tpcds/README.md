# pintaildb-tpcds

**THE TPC SOFTWARE IS AVAILABLE WITHOUT CHARGE FROM TPC.**

Generates the data of the TPC-DS benchmark, and has its 99 queries and their expected answers.

## Do you need this crate?

To run the benchmark in PintailDB, no: it is built into [`pintaildb`](../pintaildb/), the shell and the Python
package. Add it to generate the rows for another program:

```bash
cargo add pintaildb-tpcds
```

## Examples

### In SQL

```sql
CALL dsdgen(sf = 1);  -- makes the 24 tables; scale factor 1 is about 1 GB
PRAGMA tpcds(1);      -- runs query 1

SELECT query FROM tpcds_queries() WHERE query_nr = 6;  -- the text of a query
```

### In Rust, with a database

```rust
use pintaildb::{Database, Result};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("CALL dsdgen(sf = 0.01)")?;
    con.query("PRAGMA tpcds(1)")?;
    Ok(())
}
```

### On its own

The generator gives column chunks of up to 2,048 rows:

```rust
use pintaildb_tpcds::{dsdgen, query};

let mut rows = 0;
for (_table, chunk) in dsdgen(0.01).unwrap() {
    rows += chunk.len();
}
assert!(rows > 0);

println!("{}", query(1).unwrap());
```

Expected answers are included for scale factors 0.01 and 1.

## Learn more

- [Benchmarks in the manual](https://pintaildb.github.io/pintaildb/more/benchmarks/)
- [API documentation](https://docs.rs/pintaildb-tpcds)
- [`DESIGN.md`](DESIGN.md): how rows are generated, and what each file does

This crate is under the TPC's end user licence agreement, in [`LICENSE-TPC`](LICENSE-TPC), not the MIT licence of the
rest of PintailDB.
