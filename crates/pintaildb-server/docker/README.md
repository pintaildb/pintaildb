# pintaildb-server in Docker

Each release is on Docker Hub as `pintaildb/pintaildb-server`, for `linux/amd64` and `linux/arm64`:

```bash
docker pull pintaildb/pintaildb-server
```

The commands below call the image `pintaildb-server`; with the one from Docker Hub, write
`pintaildb/pintaildb-server` (or `pintaildb/pintaildb-server:<version>`) instead. To build it yourself, from the
repository root:

```bash
docker build -t pintaildb-server .
```

To try it, no configuration is needed: the image has a default one, without TLS, with the user `pintaildb` and the
password you give:

```bash
docker run -d --name pintaildb \
  -p 127.0.0.1:5432:5432 -p 127.0.0.1:8766:8766 \
  -e PINTAILDB_PASSWORD='choose-a-password' \
  -v pintaildb-data:/var/lib/pintaildb \
  pintaildb-server
```

Without `PINTAILDB_PASSWORD`, the first start makes a random password, which `docker logs pintaildb` shows once. The volume
keeps it. 0.1.5 and earlier always need a configuration.

For anything that others use, write a configuration. Make a user, and put the `[[users]]` entry it prints into your copy of
[`pintaildb-server.toml`](pintaildb-server.toml):

```bash
echo 'the password' | docker run --rm -i pintaildb-server hash-password alice --database sales
```

Run it with your configuration, your TLS certificate and key, and a volume for the databases:

```bash
docker run -d --name pintaildb \
  -p 5432:5432 -p 8766:8766 -p 127.0.0.1:9187:9187 \
  -v "$PWD/pintaildb-server.toml:/etc/pintaildb/pintaildb-server.toml:ro" \
  -v "$PWD/tls:/etc/pintaildb/tls:ro" \
  -v pintaildb-data:/var/lib/pintaildb \
  pintaildb-server
```

For backups, uncomment `[backup]` in the configuration and add a volume for them, best on another disk than the
data: `-v pintaildb-backups:/var/backups/pintaildb`.

Then connect with any Postgres client:

```bash
psql "host=localhost port=5432 user=alice dbname=sales sslmode=require"
```

or open the notebook at `https://localhost:8766` and log in with the same name and password.

The same image runs the server's workers (experimental): see
[Workers in Docker Compose](../../../docs/manual/src/interfaces/server.md#workers-in-docker-compose).

What the image does:

- It runs as user `pintaildb` (uid 10001), which owns `/var/lib/pintaildb`. A host directory mounted there must be
  writable by that uid.
- The notebook (`[notebook]`, port 8766) keeps the shared notebooks in `/var/lib/pintaildb/notebooks` and each
  user's own files in `/var/lib/pintaildb/notebook`, both in the data volume.
- `HEALTHCHECK` runs `pintaildb-server healthcheck`, which asks `/readyz` of the `[http]` listener; the
  configuration needs an `[http]` section for it.
- `docker stop` sends SIGTERM: the server stops taking clients, gives open sessions `shutdown_grace_ms` (5 s by
  default) to end, interrupts what is left, checkpoints every database and exits. Docker waits 10 s before it
  kills, so keep the grace period below that, or raise `docker stop --time`.
- Set `limits.memory_limit` below the container's memory limit: PintailDB's default is a share of the host's memory.
- A backup is a database file of its own. To restore database `sales` from one: stop the container, copy the backup
  over `/var/lib/pintaildb/sales.db` in the data volume, remove `sales.db.wal` beside it if there is one, and start the
  container again.
- The binary has no debug information beyond its function names (`--build-arg DEBUG=line-tables-only` keeps file
  and line numbers in panics, for a larger image).
- The `linux/amd64` image has two builds of the server: one for x86-64-v3 processors (AVX2, BMI2, FMA: Intel since
  2013, AMD since 2015), which `pintaildb-server` runs where the processor has all of v3, and one that runs on any
  x86-64. `-e PINTAILDB_X86_64_V3=0` runs the second always; `--build-arg X86_64_V3=0` builds an image without the
  first.
