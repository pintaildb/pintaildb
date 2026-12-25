# pintaildb-httpfs

Lets PintailDB read files over HTTP(S), and read and write files in Amazon S3, Google Cloud Storage, Cloudflare R2 and
other S3-compatible stores. A URL works wherever a file name does.

## Do you need this crate?

Usually not: it is built into [`pintaildb`](../pintaildb/), the shell and the Python package. There is nothing to
install or load.

## What it adds

| URL | Read | Write |
|---|---|---|
| `https://`, `http://` | yes | no |
| `s3://` (also `s3a://`, `s3n://`) | yes | yes |
| `gs://`, `gcs://` | yes | yes |
| `r2://` | yes | yes |

Only the parts of a file that a query needs are fetched: for Parquet, the footer and the columns and row groups it
uses.

## Examples

### In SQL

```sql
-- A file on a web server
SELECT count(*) FROM 'https://example.com/data/sales.parquet';

-- Files in S3, with your keys
CREATE SECRET (TYPE s3, KEY_ID 'AKIA...', SECRET '...', REGION 'eu-west-1');
SELECT * FROM 's3://my-bucket/sales/*.parquet' WHERE amount > 100;

-- Write a result back
COPY (SELECT 42 AS answer) TO 's3://my-bucket/answer.parquet';

-- Open a database file in S3, read-only
ATTACH 's3://my-bucket/shop.db' AS shop (READ_ONLY);
```

### In Rust

```rust,no_run
use pintaildb::{Database, Result};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("CREATE SECRET (TYPE s3, KEY_ID 'AKIA...', SECRET '...', REGION 'eu-west-1')")?;
    let result = con.query("SELECT count(*) FROM 's3://my-bucket/sales/*.parquet'")?;
    println!("{}", result.value(0, 0).try_to_string()?);
    Ok(())
}
```

Related crates: [`pintaildb-aws`](../pintaildb-aws/) finds your AWS credentials, so that no keys are in your SQL, and
[`pintaildb-azure`](../pintaildb-azure/) reads Azure storage.

## Learn more

- [Remote files and secrets in the manual](https://pintaildb.github.io/pintaildb/data/remote/)
- [`DESIGN.md`](DESIGN.md): how a read becomes requests, and what each file does
