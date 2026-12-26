# pintaildb-cluster

Runs large PintailDB queries on several processes, on one machine or many: a coordinator sends parts of a query to
workers, which exchange rows and send the result back. It is experimental.

## Do you need this crate?

Usually not: [`pintaildb-server`](../pintaildb-server/) has it built in, and a `[cluster]` section in its configuration
turns it on. The crate is not published on crates.io.

## Examples

### With the server

Add the section to the server's configuration. `external_access` is a key of the top level, so it goes above the first
section:

```toml
external_access = true               # queries may read files

[cluster]
listen = "127.0.0.1:31338"           # where the workers register
secret_file = "cluster-secret"       # 16 characters or more, readable by its owner only
```

Then start two or more workers of the same version, with the same secret:

```bash
export PINTAILDB_CLUSTER_SECRET="$(cat cluster-secret)"
pintaildb-server worker --coordinator 127.0.0.1:31338
```

Queries of Parquet, CSV and JSON files that are expected to take long can now go to the workers; queries of tables run
on the server. `EXPLAIN` shows which it is, and why. Between machines, every process also needs a TLS certificate: see
the manual.

### In Rust

A `Cluster` is the coordinator's side. Give it to a database, and its connections use the workers:

```rust,no_run
use pintaildb::Database;
use pintaildb_cluster::{Cluster, ClusterProfile, SecurityOptions};
use std::time::Duration;

fn main() -> pintaildb::Result<()> {
    let security = SecurityOptions { secret: "a-long-shared-secret".to_string(), tls: None };
    let cluster = Cluster::listen("127.0.0.1:31338".parse().unwrap(), &security)?;
    cluster.set_profile(Some(ClusterProfile::default()));
    assert!(cluster.wait_for_workers(2, Duration::from_secs(30)), "no workers came");

    let db = Database::open_in_memory()?;
    db.set_workers(Some(cluster));
    db.connect()?.query("SELECT city, sum(amount) FROM 'sales/*.parquet' GROUP BY city")?;
    Ok(())
}
```

A worker is a process that calls `run_worker` with the coordinator's address and the same secret.

## Learn more

- [Workers in the manual](https://pintaildb.github.io/pintaildb/interfaces/server/#workers): TLS, limits, and when
  workers help
- [`docs/DISTRIBUTED.md`](../../docs/DISTRIBUTED.md): the design
- [`DESIGN.md`](DESIGN.md): what each file does
