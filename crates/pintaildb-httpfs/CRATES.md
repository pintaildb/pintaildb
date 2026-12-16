# pintaildb-httpfs

Reads files over HTTP(S), and reads and writes files in Amazon S3, Google Cloud Storage, Cloudflare R2 and other
S3-compatible stores. It is part of [PintailDB](https://crates.io/crates/pintaildb), an analytical SQL database that
runs inside your program. PintailDB is a Rust port of [DuckDB](https://duckdb.org).

## Do I need this crate?

Usually not. It is built into `pintaildb`, so this is all you need:

```bash
cargo add pintaildb
```

## What it adds

| URL | Read | Write |
|---|---|---|
| `https://`, `http://` | yes | no |
| `s3://` (also `s3a://`, `s3n://`) | yes | yes |
| `gs://`, `gcs://` | yes | yes |
| `r2://` | yes | yes |

Only the parts of a file a query needs are fetched: for Parquet, the footer and the columns and row groups it uses.

## Example

```rust,no_run
use pintaildb::{Database, Result};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    // A file on a web server
    con.query("SELECT count(*) FROM 'https://example.com/data/sales.parquet'")?;

    // Files in S3, with credentials
    con.query("CREATE SECRET (TYPE s3, KEY_ID 'AKIA...', SECRET '...', REGION 'eu-west-1')")?;
    con.query("SELECT * FROM 's3://my-bucket/sales/*.parquet'")?;
    con.query("COPY (SELECT 42 AS answer) TO 's3://my-bucket/answer.parquet'")?;
    Ok(())
}
```

To use the credentials of the AWS command-line tools instead, see
[`pintaildb-aws`](https://crates.io/crates/pintaildb-aws).

## Project status

PintailDB is in beta, and its 0.x versions may still change. It needs Rust 1.95 or later.

## Where it comes from

PintailDB is a Rust port of [DuckDB](https://duckdb.org) and keeps its SQL dialect and file format. DuckDB's code is
used under its MIT licence. PintailDB is not affiliated with or endorsed by DuckDB Labs or the DuckDB Foundation.

## Links

- [Remote files and secrets](https://pintaildb.github.io/pintaildb/data/remote/)
- [The `pintaildb` crate](https://crates.io/crates/pintaildb)
- [API documentation](https://docs.rs/pintaildb-httpfs)
- [Source code](https://github.com/pintaildb/pintaildb)
- [Report a problem](https://github.com/pintaildb/pintaildb/issues)

Released under the [MIT licence](https://github.com/pintaildb/pintaildb/blob/main/LICENSE).
