# pintaildb-aws

Finds AWS credentials where the AWS command-line tools do, so that S3 queries need no keys in your code. It is part of
[PintailDB](https://crates.io/crates/pintaildb), an analytical SQL database that runs inside your program. PintailDB
is a Rust port of [DuckDB](https://duckdb.org).

## Do I need this crate?

Usually not. It is built into `pintaildb`, so this is all you need:

```bash
cargo add pintaildb
```

## Where it looks

- Environment variables, such as `AWS_ACCESS_KEY_ID`
- The shared config and credentials files, with their profiles and `credential_process`
- SSO, after `aws sso login`
- STS: assumed roles and web identity tokens
- Container credentials (ECS, EKS Pod Identity) and EC2 instance metadata

## Example

```rust,no_run
use pintaildb::{Database, Result};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("CREATE SECRET (TYPE s3, PROVIDER credential_chain)")?;
    con.query("SELECT count(*) FROM 's3://my-bucket/sales/*.parquet'")?;

    // Or a named profile
    con.query("CREATE SECRET work (TYPE s3, PROVIDER credential_chain, CHAIN 'config', PROFILE 'work')")?;
    Ok(())
}
```

## Project status

PintailDB is in beta, and its 0.x versions may still change. It needs Rust 1.95 or later.

## Where it comes from

PintailDB is a Rust port of [DuckDB](https://duckdb.org) and keeps its SQL dialect and file format. DuckDB's code is
used under its MIT licence. PintailDB is not affiliated with or endorsed by DuckDB Labs or the DuckDB Foundation.

## Links

- [The AWS credential chain](https://pintaildb.github.io/pintaildb/data/remote/#the-aws-credential-chain)
- [The `pintaildb` crate](https://crates.io/crates/pintaildb)
- [API documentation](https://docs.rs/pintaildb-aws)
- [Source code](https://github.com/pintaildb/pintaildb)
- [Report a problem](https://github.com/pintaildb/pintaildb/issues)

Released under the [MIT licence](https://github.com/pintaildb/pintaildb/blob/main/LICENSE).
