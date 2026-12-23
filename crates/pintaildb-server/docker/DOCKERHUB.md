# PintailDB Server

PintailDB is a fast analytical SQL database written in Rust. This image runs it as a server: connect with `psql`, any
Postgres driver or a BI tool, or write SQL in the notebook in your browser.

- **Speaks the Postgres protocol**, so the tools you have connect to it. Arrow Flight SQL can be turned on too.
- **A notebook in the browser**: SQL in cells, with each result as a table or a chart.
- **Built for analytics**: columnar storage, queries on all CPU cores, and spilling to disk when data outgrows memory.
- **Ready to share**: TLS, users with access per database, limits, health checks, Prometheus metrics and backups.

## Tags

- `latest`: the newest release
- `0.1.5` and so on: one release. Use one of these in production.

Every tag is for `linux/amd64` and `linux/arm64`. What changed in each release is in the
[release notes](https://pintaildb.github.io/pintaildb/more/release-notes.html).

## Quick start

This runs a server that only your own machine can reach, without TLS.

**1. Write the configuration.** The server needs a file with at least one user. This writes `pintaildb-server.toml` with
the user `alice`, who may open the database `sales`. Choose your own password in the last line:

```bash
cat > pintaildb-server.toml <<'TOML'
listen = "0.0.0.0:5432"
data_dir = "/var/lib/pintaildb"
plaintext = true

[limits]
memory_limit = "1GB"

[http]
listen = "0.0.0.0:9187"

[notebook]
listen = "0.0.0.0:8766"
dir = "/var/lib/pintaildb/notebooks"

TOML
echo 'choose-a-password' | docker run --rm -i pintaildb/pintaildb-server hash-password alice --database sales >> pintaildb-server.toml
```

The file holds a salted hash, not the password.

**2. Start the server.** The volume `pintaildb-data` keeps your databases:

```bash
docker run -d --name pintaildb \
  -p 127.0.0.1:5432:5432 -p 127.0.0.1:8766:8766 \
  -v "$PWD/pintaildb-server.toml:/etc/pintaildb/pintaildb-server.toml:ro" \
  -v pintaildb-data:/var/lib/pintaildb \
  pintaildb/pintaildb-server
```

If port 5432 is taken, write `-p 127.0.0.1:5433:5432` and connect to port 5433.

**3. Use it.** Open the notebook at <http://localhost:8766> and log in as `alice`, or connect with `psql`:

```bash
psql "host=localhost port=5432 user=alice dbname=sales"
```

```sql
CREATE TABLE orders (city VARCHAR, amount INTEGER);
INSERT INTO orders VALUES ('Pune', 10), ('Delhi', 20), ('Pune', 30);
SELECT city, sum(amount) AS total FROM orders GROUP BY city ORDER BY city;
```

The server makes the database `sales` the first time someone connects to it.

If the container stops at once, `docker logs pintaildb` says why.

## Docker Compose

With the same `pintaildb-server.toml`, as `compose.yaml`:

```yaml
services:
  pintaildb:
    image: pintaildb/pintaildb-server
    restart: unless-stopped
    ports:
      - "127.0.0.1:5432:5432"
      - "127.0.0.1:8766:8766"
    volumes:
      - ./pintaildb-server.toml:/etc/pintaildb/pintaildb-server.toml:ro
      - pintaildb-data:/var/lib/pintaildb

volumes:
  pintaildb-data:
```

## Let others connect: turn on TLS

Without TLS, the notebook's passwords, queries and results cross the network readable. Before other machines connect:

1. Remove `plaintext = true` from the configuration and add your certificate and key (PEM):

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
| `/etc/pintaildb/pintaildb-server.toml` | your configuration |
| `/var/lib/pintaildb` | the databases and notebooks: keep it in a volume |
| `/etc/pintaildb/tls` | the certificate and key |
| `/var/backups/pintaildb` | backups, once the configuration has `[backup]`: mount a volume there |

The server runs as uid 10001, not as root. A folder of the host that you mount for data must be writable by that uid.

## Good to know

- **Settings** are in the configuration file, not in environment variables. The image has a commented example:
  `docker run --rm --entrypoint cat pintaildb/pintaildb-server /etc/pintaildb/pintaildb-server.example.toml`
- **More users**: run `hash-password` again with another name, add what it prints to the file, and run
  `docker restart pintaildb`.
- **Memory**: set `memory_limit` below the container's own limit.
- **Upgrading**: make a backup, `docker pull` the new version, remove the container with `docker stop pintaildb` and
  `docker rm pintaildb`, and start it again with the same volume. The data stays in the volume.

## Links

- [Server manual](https://pintaildb.github.io/pintaildb/interfaces/server.html): every setting, access rules, backups, metrics
- [PintailDB manual](https://pintaildb.github.io/pintaildb/)
- [Source code](https://github.com/pintaildb/pintaildb) and [issues](https://github.com/pintaildb/pintaildb/issues)
- For Python programs: `pip install pintaildb` ([PyPI](https://pypi.org/project/pintaildb/))

PintailDB is under the [MIT license](https://github.com/pintaildb/pintaildb/blob/main/LICENSE).
