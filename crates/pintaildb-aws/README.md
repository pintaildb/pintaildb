# pintaildb-aws

Finds AWS credentials where the AWS command-line tools do, so that S3 queries need no keys in your SQL or code.

## Do you need this crate?

Usually not: it is built into [`pintaildb`](../pintaildb/), the shell and the Python package. You use it by making a
secret with the provider `credential_chain`.

## Where it looks

| Name in `CHAIN` | Where the credentials come from |
|---|---|
| `env` | environment variables, such as `AWS_ACCESS_KEY_ID` |
| `config` | the shared config and credentials files, with their profiles |
| `sso` | SSO, after `aws sso login` |
| `sts` | a role to assume, given with `ASSUME_ROLE_ARN` |
| `web_identity` | a web identity token |
| `process` | a profile's `credential_process` |
| `container`, `instance` | container credentials (ECS, EKS Pod Identity), EC2 instance metadata |

Without `CHAIN`, it looks in all of these places that apply, as the AWS tools do. `CHAIN 'env;config'` tries just those,
in that order.

## Examples

### In SQL

```sql
-- Whatever the AWS tools would use
CREATE SECRET (TYPE s3, PROVIDER credential_chain);
SELECT count(*) FROM 's3://my-bucket/sales/*.parquet';

-- A named profile
CREATE SECRET work (TYPE s3, PROVIDER credential_chain, CHAIN 'config', PROFILE 'work');

-- A role to assume
CREATE SECRET reports (
    TYPE s3, PROVIDER credential_chain, CHAIN 'sts',
    ASSUME_ROLE_ARN 'arn:aws:iam::123456789012:role/reports', REGION 'eu-west-1'
);
```

### In Rust

```rust,no_run
use pintaildb::{Database, Result};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("CREATE SECRET (TYPE s3, PROVIDER credential_chain)")?;
    con.query("SELECT count(*) FROM 's3://my-bucket/sales/*.parquet'")?;
    Ok(())
}
```

The files themselves are read by [`pintaildb-httpfs`](../pintaildb-httpfs/).

## Learn more

- [The AWS credential chain in the manual](https://pintaildb.github.io/pintaildb/data/remote/#the-aws-credential-chain)
- [`DESIGN.md`](DESIGN.md): how a secret is resolved, and what each file does
