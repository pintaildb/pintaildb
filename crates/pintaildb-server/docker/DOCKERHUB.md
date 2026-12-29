# PintailDB Server

**[Website](https://pintaildb.github.io/pintaildb/)** |
**[GitHub](https://github.com/pintaildb/pintaildb)** |
**[crates.io](https://crates.io/crates/pintaildb)** |
**[PyPI](https://pypi.org/project/pintaildb/)** |
**[Docker Hub](https://hub.docker.com/r/pintaildb/pintaildb-server)** |
**[Rust API docs](https://docs.rs/pintaildb)** |
**[Release notes](https://pintaildb.github.io/pintaildb/more/release-notes.html)**

PintailDB is a fast analytical SQL database written in Rust. This image runs it as a server: connect with `psql`, any
Postgres driver or a BI tool, or write SQL in the notebook in your browser.

- **Speaks the Postgres protocol**, so the tools you have connect to it. Arrow Flight SQL can be turned on too.
- **A notebook in the browser**: SQL in cells, with each result as a table or a chart.
- **Built for analytics**: columnar storage, queries on all CPU cores, and spilling to disk when data outgrows memory.
- **Ready to share**: TLS, users with access per database, limits, health checks, Prometheus metrics and backups.

## Tags

- `latest`: the newest release
- `0.3.0` and so on: one release. Use one of these in production.

Every tag is for `linux/amd64` and `linux/arm64`. What changed in each release is in the
[release notes](https://pintaildb.github.io/pintaildb/more/release-notes.html).

## Quick start

Start a server that only your own machine can reach. Choose your own password:

```bash
docker run -d --name pintaildb \
  -p 127.0.0.1:5432:5432 -p 127.0.0.1:8766:8766 \
  -e PINTAILDB_PASSWORD='choose-a-password' \
  -v pintaildb-data:/var/lib/pintaildb \
  pintaildb/pintaildb-server
```

If port 5432 is taken, write `-p 127.0.0.1:5433:5432` and connect to port 5433.

Open the notebook at <http://localhost:8766>, log in as `pintaildb` with that password, and run some SQL:

```sql
CREATE TABLE orders (city VARCHAR, amount INTEGER);
INSERT INTO orders VALUES ('Pune', 10), ('Delhi', 20), ('Pune', 30);
SELECT city, sum(amount) AS total FROM orders GROUP BY city ORDER BY city;
```

The volume `pintaildb-data` keeps your databases. If the container stops at once, `docker logs pintaildb` says why.

## Ways to connect

The notebook needs only a browser. The server also speaks the Postgres protocol, so other clients work too. You need no
PostgreSQL server for them: PintailDB runs the queries.

| Client | Good for |
|---|---|
| The notebook, <http://localhost:8766> | writing SQL, seeing results as tables and charts |
| A Postgres driver | your own program |
| `psql`, PostgreSQL's command line | SQL in a terminal, scripts |
| A database app or BI tool, with a PostgreSQL connection | browsing tables, dashboards |
| An Arrow Flight SQL client | large results in data tools; needs `[flight]` in a configuration of your own |

From Python, after `pip install "psycopg[binary]"`:

```python
import psycopg

with psycopg.connect("host=localhost port=5432 user=pintaildb password=choose-a-password dbname=shop") as con:
    con.execute("CREATE OR REPLACE TABLE orders (city VARCHAR, amount INTEGER)")
    con.execute("INSERT INTO orders VALUES (%s, %s), (%s, %s)", ["Pune", 10, "Delhi", 20])
    for city, total in con.execute("SELECT city, sum(amount) FROM orders GROUP BY city ORDER BY city"):
        print(city, total)
# Delhi 20
# Pune 10
```

With `psql`:

```bash
psql "host=localhost port=5432 user=pintaildb dbname=shop"
```

`dbname` is the database. The server makes it the first time someone connects to it; `pintaildb` is there from the start.
Once there are several, the notebook asks which one to open.

If only one program uses the data, you may not need a server: `pip install pintaildb` opens a database file directly
([PyPI](https://pypi.org/project/pintaildb/)).

## User and password

Without a configuration file of your own, there is one user, `pintaildb`, who may open every database:

| You start it | The password is |
|---|---|
| with `-e PINTAILDB_PASSWORD=...` | the one you give. Giving another one later changes it |
| without it, the first time | a random one, which `docker logs pintaildb` shows once |
| without it, on a volume used before | the one from before |

There is no fixed default password, as anyone who reads this page would know it. The volume keeps only a salted hash. If
you lose the password, start a new container on the same volume with `PINTAILDB_PASSWORD`.

## The default configuration

This is what the server runs with, plus the user above:

```toml
listen = "0.0.0.0:5432"
data_dir = "/var/lib/pintaildb"
plaintext = true    # no TLS

[limits]
memory_limit = "1GB"

[http]
listen = "0.0.0.0:9187"

[notebook]
listen = "0.0.0.0:8766"
dir = "/var/lib/pintaildb/notebooks"

# the first database. Connecting to another name makes that one too
[[databases]]
name = "pintaildb"
path = "/var/lib/pintaildb/pintaildb.db"
```

It has no TLS: publish its ports only to your own machine (`127.0.0.1:`), as above, or to a network you trust.

## Your own configuration

For more users, access per database, TLS or backups, write a file of your own. It replaces the default one and its user, and
`PINTAILDB_PASSWORD` then does nothing.

1. Save the configuration above as `pintaildb-server.toml`, and change what you like.
2. Add users. This adds `alice`, who may open only the database `sales`:

   ```bash
   echo 'choose-a-password' | docker run --rm -i pintaildb/pintaildb-server hash-password alice --database sales >> pintaildb-server.toml
   ```

3. Start the server with the file:

   ```bash
   docker run -d --name pintaildb \
     -p 127.0.0.1:5432:5432 -p 127.0.0.1:8766:8766 \
     -v "$PWD/pintaildb-server.toml:/etc/pintaildb/pintaildb-server.toml:ro" \
     -v pintaildb-data:/var/lib/pintaildb \
     pintaildb/pintaildb-server
   ```

0.1.5 and earlier have no default configuration and always need such a file.

## Docker Compose

As `compose.yaml`:

```yaml
services:
  pintaildb:
    image: pintaildb/pintaildb-server
    restart: unless-stopped
    environment:
      PINTAILDB_PASSWORD: choose-a-password
    ports:
      - "127.0.0.1:5432:5432"
      - "127.0.0.1:8766:8766"
    volumes:
      - pintaildb-data:/var/lib/pintaildb
      # with a configuration of your own, instead of the password:
      # - ./pintaildb-server.toml:/etc/pintaildb/pintaildb-server.toml:ro

volumes:
  pintaildb-data:
```

## Workers (experimental)

The same image can run workers that take parts of large queries of Parquet, CSV and JSON files. The
manual shows how to
[set up a cluster with Docker](https://pintaildb.github.io/pintaildb/interfaces/cluster-docker.html).

## Let others connect: turn on TLS

Without TLS, the notebook's passwords, queries and results cross the network readable. Before other machines connect:

1. Write a configuration of your own, as above. Remove `plaintext = true` from it and add your certificate and key (PEM):

   ```toml
   [tls]
   cert = "/etc/pintaildb/tls/server.crt"
   key = "/etc/pintaildb/tls/server.key"
   ```

2. Add `-v "$PWD/tls:/etc/pintaildb/tls:ro"` to `docker run`, with both files in `tls/`. The container's user (uid 10001)
   must be able to read them.
3. Publish port 5432 without `127.0.0.1:`, and connect with `sslmode=require`.

In 0.1.5 and earlier, browsers can't open the notebook while `[tls]` is on. `psql` and drivers are not affected.

## Ports and folders

| Port | For |
|---|---|
| 5432 | Postgres clients |
| 8766 | the notebook (`[notebook]`) |
| 9187 | `/healthz`, `/readyz` and Prometheus `/metrics` (`[http]`); the image's health check needs it. Publish it only to your own network |
| 31337 | Arrow Flight SQL, once the configuration has `[flight]` |

| Path in the container | For |
|---|---|
| `/etc/pintaildb/pintaildb-server.toml` | your own configuration, if you have one |
| `/var/lib/pintaildb` | the databases and notebooks: keep it in a volume |
| `/etc/pintaildb/tls` | the certificate and key |
| `/var/backups/pintaildb` | backups, once the configuration has `[backup]`: mount a volume there |

The server runs as uid 10001, not as root. A folder of the host that you mount for data must be writable by that uid.

## Good to know

- **Settings** other than the password are in the configuration file, not in environment variables. The image has a
  commented example:
  `docker run --rm --entrypoint cat pintaildb/pintaildb-server /etc/pintaildb/pintaildb-server.example.toml`
- **More users**: run `hash-password` again with another name, add what it prints to your own file, and run
  `docker restart pintaildb`.
- **Memory**: set `memory_limit` below the container's own limit.
- **Upgrading**: make a backup, `docker pull` the new version, remove the container with `docker stop pintaildb` and
  `docker rm pintaildb`, and start it again with the same volume. The data stays in the volume.

## Links

- [Server manual](https://pintaildb.github.io/pintaildb/interfaces/server.html): every setting, access rules, backups, metrics
- [PintailDB manual](https://pintaildb.github.io/pintaildb/)
- [Source code](https://github.com/pintaildb/pintaildb) and [issues](https://github.com/pintaildb/pintaildb/issues)
- [PintailDB for Python](https://pypi.org/project/pintaildb/), without a server

PintailDB is under the [MIT license](https://github.com/pintaildb/pintaildb/blob/main/LICENSE).
