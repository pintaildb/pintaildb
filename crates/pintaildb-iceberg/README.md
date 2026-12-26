# pintaildb-iceberg

Reads [Apache Iceberg](https://iceberg.apache.org) tables with SQL, from local folders and cloud storage.

## Do you need this crate?

Usually not: it is built into [`pintaildb`](../pintaildb/), the shell and the Python package. There is nothing to
install or load.

## What it adds

| SQL | What it gives |
|---|---|
| `iceberg_scan('table')` | the rows of a table, without those its delete files remove |
| `iceberg_snapshots('table')` | its snapshots: one per change |
| `iceberg_metadata('table')`, `iceberg_files('table')`, `iceberg_manifests('table')` | the files it is made of |
| `iceberg_history('table')`, `iceberg_refs('table')`, `iceberg_partition_specs('table')` | its history, branches and tags, and partitioning |

A table is given by its folder, the one that holds `metadata` and `data`.

## Examples

### In SQL

```sql
SELECT country, sum(amount) FROM iceberg_scan('warehouse/orders') GROUP BY country;

-- Which snapshots are there?
SELECT snapshot_id, timestamp_ms, operation FROM iceberg_snapshots('warehouse/orders');

-- A table in S3
CREATE SECRET (TYPE s3, PROVIDER credential_chain);
SELECT count(*) FROM iceberg_scan('s3://my-bucket/warehouse/orders');
```

### In Rust

```rust,no_run
use pintaildb::{Database, Result};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    let result = con.query("SELECT count(*) FROM iceberg_scan('warehouse/orders')")?;
    println!("{} orders", result.value(0, 0).try_to_string()?);
    Ok(())
}
```

Tables can only be read. Writing them and connecting to an Iceberg catalog are not supported yet.

## Learn more

- [Iceberg tables in the manual](https://pintaildb.github.io/pintaildb/data/iceberg/), with reading older snapshots
- [API documentation](https://docs.rs/pintaildb-iceberg), whose first page says what each module does
