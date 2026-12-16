# pintaildb-azure

Reads and writes files in Azure Blob Storage and Azure Data Lake Storage Gen2. It is part of
[PintailDB](https://crates.io/crates/pintaildb), an analytical SQL database that runs inside your program. PintailDB
is a Rust port of [DuckDB](https://duckdb.org).

## Do I need this crate?

Usually not. It is built into `pintaildb`, so this is all you need:

```bash
cargo add pintaildb
```

## What it adds

| URL | Meaning |
|---|---|
| `az://container/path`, `azure://container/path` | A blob |
| `abfss://container/path`, `abfs://container/path` | A file of an ADLS Gen2 account |

It signs in with a connection string, a SAS token, or Microsoft Entra ID (the Azure CLI's login, a service principal,
a managed identity or an access token).

## Example

```rust,no_run
use pintaildb::{Database, Result};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    // Sign in as the Azure CLI does, after `az login`
    con.query("CREATE SECRET (TYPE azure, PROVIDER credential_chain, CHAIN 'cli', ACCOUNT_NAME 'myaccount')")?;
    con.query("SELECT count(*) FROM 'az://my-container/sales/*.parquet'")?;
    Ok(())
}
```

HTTP proxies are not supported for Azure yet.

## Project status

PintailDB is in beta, and its 0.x versions may still change. It needs Rust 1.95 or later.

## Where it comes from

PintailDB is a Rust port of [DuckDB](https://duckdb.org) and keeps its SQL dialect and file format. DuckDB's code is
used under its MIT licence. PintailDB is not affiliated with or endorsed by DuckDB Labs or the DuckDB Foundation.

## Links

- [Azure Blob Storage](https://pintaildb.github.io/pintaildb/data/remote/#azure-blob-storage)
- [The `pintaildb` crate](https://crates.io/crates/pintaildb)
- [API documentation](https://docs.rs/pintaildb-azure)
- [Source code](https://github.com/pintaildb/pintaildb)
- [Report a problem](https://github.com/pintaildb/pintaildb/issues)

Released under the [MIT licence](https://github.com/pintaildb/pintaildb/blob/main/LICENSE).
