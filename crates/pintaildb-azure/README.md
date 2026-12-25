# pintaildb-azure

Lets PintailDB read and write files in Azure Blob Storage and Azure Data Lake Storage Gen2.

## Do you need this crate?

Usually not: it is built into [`pintaildb`](../pintaildb/), the shell and the Python package. There is nothing to
install or load.

## What it adds

| URL | Meaning |
|---|---|
| `az://container/path`, `azure://container/path` | a blob |
| `abfss://container/path`, `abfs://container/path` | a file of an ADLS Gen2 account |

It signs in with a connection string, a SAS token, or Microsoft Entra ID: the Azure CLI's login, a service principal,
a managed identity or an access token.

## Examples

### In SQL

```sql
-- As the Azure CLI does, after `az login`
CREATE SECRET (TYPE azure, PROVIDER credential_chain, CHAIN 'cli', ACCOUNT_NAME 'myaccount');
SELECT count(*) FROM 'az://my-container/sales/*.parquet';
COPY (SELECT 42 AS answer) TO 'az://my-container/answer.parquet';

-- Or with a connection string
CREATE SECRET other (TYPE azure, CONNECTION_STRING '...');
```

### In Rust

```rust,no_run
use pintaildb::{Database, Result};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("CREATE SECRET (TYPE azure, PROVIDER credential_chain, CHAIN 'cli', ACCOUNT_NAME 'myaccount')")?;
    con.query("SELECT count(*) FROM 'az://my-container/sales/*.parquet'")?;
    Ok(())
}
```

HTTP proxies are not supported for Azure yet.

## Learn more

- [Azure Blob Storage in the manual](https://pintaildb.github.io/pintaildb/data/remote/#azure-blob-storage)
- [`DESIGN.md`](DESIGN.md): how requests are made and signed, and what each file does
