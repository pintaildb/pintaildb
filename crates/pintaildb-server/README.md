# pintaildb-server

Serves PintailDB databases to many clients over the network. `psql`, Postgres drivers and BI tools connect over the
Postgres protocol, and data tools such as ADBC and Polars over Arrow Flight SQL. It adds what a shared service needs:
TLS, logins, limits, metrics, an audit log and backups.

## Do you need it?

Use the server when several programs or people share one database. When one program owns the data, open it in that
program instead, with [`pintaildb`](../pintaildb/) or the [Python package](../pintaildb-python/): there is no network
in between.

## Try it with Docker

```bash
docker run -d --name pintaildb \
  -p 127.0.0.1:5432:5432 -p 127.0.0.1:8766:8766 \
  -e PINTAILDB_PASSWORD='choose-a-password' \
  -v pintaildb-data:/var/lib/pintaildb \
  pintaildb/pintaildb-server
```

```bash
psql "host=localhost port=5432 user=pintaildb dbname=sales"
```

Port 8766 is the [notebook](../pintaildb-notebook/) in the browser, with the same name and password. For a server that
others use, see [`docker/README.md`](docker/README.md).

## Run it without Docker

**1. Build it.** The program is then `target/release/pintaildb-server`:

```bash
cargo build --release -p pintaildb-server
```

**2. Make a user.** This prints a `[[users]]` entry; the password itself is never stored:

```bash
echo 'secret' | pintaildb-server hash-password alice
```

**3. Write `pintaildb-server.toml`** with that entry:

```toml
listen = "127.0.0.1:5433"
data_dir = "./data"     # database `sales` is the file data/sales.db
plaintext = true        # no TLS: only for a server that just this machine reaches

[[users]]
name = "alice"
salt = "<from hash-password>"
salted_password = "<from hash-password>"
databases = ["*"]
```

**4. Start it, and connect:**

```bash
mkdir -p data
pintaildb-server serve --config pintaildb-server.toml
```

```bash
psql "host=127.0.0.1 port=5433 user=alice dbname=sales sslmode=disable"
```

The SQL is PintailDB's, not Postgres's. From Python, with `psycopg`:

```python
import psycopg

with psycopg.connect("host=127.0.0.1 port=5433 user=alice password=secret dbname=sales") as conn:
    print(conn.execute("SELECT range FROM range(10) WHERE range > %s", (7,)).fetchall())
```

## What you can configure

| Section | What it does |
|---|---|
| `[tls]` | the certificate clients see |
| `[limits]`, `[tenants]` | limits on connections, queries, memory and database size, for all or per database |
| `[http]` | health checks and Prometheus metrics |
| `[flight]` | Arrow Flight SQL |
| `[notebook]` | the notebook in the browser, with a login per user |
| `[[databases]]`, `[[remote_files]]` | databases outside `data_dir` or in cloud storage, and files queries may read |
| `[audit]`, `[backup]` | an audit log, and scheduled backups |
| `[oidc]` | logins with tokens |
| `[cluster]` | worker processes for large queries (experimental, see [`pintaildb-cluster`](../pintaildb-cluster/)) |

[`pintaildb-server.example.toml`](pintaildb-server.example.toml) has every section, with comments.

## Learn more

- [The server in the manual](https://pintaildb.github.io/pintaildb/interfaces/server/)
- [`DESIGN.md`](DESIGN.md): how a client is served, where to add things, and what each file does
