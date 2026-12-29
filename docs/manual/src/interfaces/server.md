# Server

`pintaildb-server` runs PintailDB as a network service. One process serves its databases to many clients at once,
over two protocols:

- the **Postgres wire protocol**, so `psql`, Postgres drivers and BI tools can connect;
- **Arrow Flight SQL**, so data tools (ADBC, pyarrow, Polars) get results as Arrow record batches.

The server adds what a shared service needs: TLS, password and token logins, per-user database access, limits on
connections, queries, memory and database size, query cancel, health checks, Prometheus metrics, an audit log and
scheduled backups.

Use the server when several programs or people share one database. When one program owns the data, open it
in-process instead, from [Rust](rust.md), [C](c-api.md) or Python: there is no network in between.

## Getting the server

Build it from source (see [Install](../getting-started/install.md) for what you need):

```bash
cargo build --release -p pintaildb-server
target/release/pintaildb-server --help
```

The binary has five commands:

| Command | What it does |
|---|---|
| `serve --config <file>` | Loads the configuration and serves its databases. |
| `hash-password <name> [--database <db>]...` | Reads a password from standard input and prints a `[[users]]` entry for the configuration file. Without `--database`, the user may open every database. |
| `healthcheck [--config <file>] [--address <host:port>]` | Asks a running server's `/readyz` whether it takes clients; exits 0 if so, 1 if not. |
| `worker --coordinator <host:port>` | Runs parts of the large queries of a server with a [`[cluster]`](#workers) section. Experimental. |
| `help` | Prints the help of a command. |

### Docker

Each release is on Docker Hub as `pintaildb/pintaildb-server`, for `linux/amd64` and `linux/arm64`, with the
notebook's web app in it:

```bash
docker pull pintaildb/pintaildb-server
```

The commands below call the image `pintaildb-server`; with the one from Docker Hub, write `pintaildb/pintaildb-server`
instead. Or build it yourself with the repository's
[`Dockerfile`](https://github.com/pintaildb/pintaildb/blob/main/Dockerfile), from the repository root:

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

For anything that others use, write a configuration. Copy [`docker/pintaildb-server.toml`](https://github.com/pintaildb/pintaildb/blob/main/crates/pintaildb-server/docker/pintaildb-server.toml),
add your users (the image can make the entries), and run the container with your configuration, your TLS
certificate and key, and a volume for the databases:

```bash
echo 'the password' | docker run --rm -i pintaildb-server hash-password alice --database sales

docker run -d --name pintaildb \
  -p 5432:5432 -p 8766:8766 -p 127.0.0.1:9187:9187 \
  -v "$PWD/pintaildb-server.toml:/etc/pintaildb/pintaildb-server.toml:ro" \
  -v "$PWD/tls:/etc/pintaildb/tls:ro" \
  -v pintaildb-data:/var/lib/pintaildb \
  pintaildb-server
```

What the image does:

- It runs as user `pintaildb` (uid 10001), which owns `/var/lib/pintaildb`. A host folder mounted there must be
  writable by that uid.
- It exposes 5432 (Postgres), 9187 (HTTP), 8766 (the [notebook](#the-notebook)) and 31337 (Flight SQL). The
  configuration turns the notebook on, with its notebooks in `/var/lib/pintaildb/notebooks`; Flight SQL is off until
  you uncomment `[flight]`.
- Its `HEALTHCHECK` runs `pintaildb-server healthcheck`, which needs an `[http]` section in the configuration.
- `docker stop` sends SIGTERM. The server stops taking clients, gives open sessions `shutdown_grace_ms` (5 s by
  default) to end, interrupts what is left, checkpoints every database and exits. Docker kills after 10 s, so keep
  the grace period below that, or raise `docker stop --time`.
- Set `limits.memory_limit` below the container's memory limit. The default is a share of the host's memory, not
  the container's.

For more, see [`docker/README.md`](https://github.com/pintaildb/pintaildb/blob/main/crates/pintaildb-server/docker/README.md).

## A first run

This starts a server on your own machine, without TLS, and connects to it with `psql`.

1. Make a user. The command prints a `[[users]]` entry; the password itself is never stored:

   ```bash
   echo 'secret' | pintaildb-server hash-password alice
   ```

   ```toml
   [[users]]
   name = "alice"
   salt = "f49ca8cbd84962636f7a63a3e34048e4"
   salted_password = "8572924fcad9caccea8e1f15a5f61120637c85453df7688142dc6d0b0dcad024"
   databases = ["*"]
   ```

2. Write `pintaildb-server.toml` with that entry:

   ```toml
   listen = "127.0.0.1:5433"
   data_dir = "./data"
   plaintext = true        # no TLS: only for a server that just this machine reaches

   [http]
   listen = "127.0.0.1:9187"

   [[users]]
   name = "alice"
   salt = "f49ca8cbd84962636f7a63a3e34048e4"
   salted_password = "8572924fcad9caccea8e1f15a5f61120637c85453df7688142dc6d0b0dcad024"
   databases = ["*"]
   ```

3. Start the server and connect:

   ```bash
   mkdir -p data
   pintaildb-server serve --config pintaildb-server.toml
   ```

   ```bash
   psql "host=127.0.0.1 port=5433 user=alice dbname=sales sslmode=disable"
   ```

   ```text
   sales=> CREATE TABLE t AS SELECT range AS i FROM range(5);
   SELECT 5
   sales=> SELECT sum(i) FROM t;
    sum(i)
   --------
        10
   (1 row)
   ```

The database `sales` is the file `data/sales.db`. The server made it the first time `alice` used it.

## The configuration file

The server reads one TOML file. The repository's
[`pintaildb-server.example.toml`](https://github.com/pintaildb/pintaildb/blob/main/crates/pintaildb-server/pintaildb-server.example.toml)
has every section, with comments. An unknown key is an error, so a typo does not go unnoticed. This section walks
through it.

### Listening, databases and file access

```toml
listen = "127.0.0.1:5433"          # where Postgres clients connect; this is the default
data_dir = "/var/lib/pintaildb"      # database `sales` is <data_dir>/sales.db
external_access = false            # may SQL read and write the server's files and URLs?
plaintext = false                  # may clients connect without TLS?
shutdown_grace_ms = 5000           # how long sessions get to end on shutdown
```

- **Databases.** A client names the database it wants when it connects (`dbname` in Postgres; the `database`
  header in Flight SQL). The server opens `<data_dir>/<name>.db`, making it if it does not exist, and shares it
  between all the sessions that use it. Without `data_dir`, each database lives in memory and is gone when the
  server stops. A database name is a file name, so it can't hold a path.
- **`external_access`.** Off by default: SQL can't read or write files and URLs on the server (`read_csv`,
  `COPY ... TO`, `ATTACH`), and clients can't change settings that would allow it. Only `search_path`, `schema`,
  `default_order`, `default_null_order` and `errors_as_json` can then be changed with `SET`. Turn it on only when
  every user may read the server's files: all that the account the server runs as can read, its `credentials_file`s
  included.
- **Credentials for remote files** come only from this file, never from clients, whatever `external_access` is: see
  [Remote files in statements](#remote-files-in-statements).
- **`plaintext`.** Off by default. A server without `[tls]` must set it, and then queries and results cross the
  network readable. Use it only where the network is the machine, or one you trust.
- **`shutdown_grace_ms`.** On SIGTERM or Ctrl-C the server stops taking clients and waits this long for sessions
  to end. Then it interrupts their queries, closes them and checkpoints every database. A second signal stops it at
  once.

To keep a database somewhere other than `data_dir`, give it its own entry. The path may be local, or remote
(`s3://`, `gs://`, `r2://`, `http(s)://`); a remote database must be read-only, and its blocks are read as queries
need them:

```toml
[[databases]]
name = "sales"
path = "s3://analytics/sales.pintaildb"
read_only = true
```

The `[s3]` section says how the server reaches S3 for such databases (`region`, `endpoint`, `url_style`,
`use_ssl`). The keys are not in the configuration: they come from `credentials_file`, a TOML file of
`access_key_id`, `secret_access_key` and optionally `session_token` that only its owner may read (`chmod 600`), or
else from `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN`. Users' statements never see these
keys.

Keys that expire, such as those with a `session_token`, can be replaced while the server runs: when S3 refuses its
keys, the server reads `credentials_file` again and goes on with the new ones, so write them there before the old ones
end. Write a new file (`chmod 600`) and rename it over the old one, so the server never reads half of it. While the
file has no valid keys, statements that need S3 fail with its refusal, and the server's log says why. Keys from the
environment are fixed until a restart.

Databases on Cloudflare R2 (`r2://`), Google Cloud Storage (`gs://`, `gcs://`) and Azure (`az://`, `azure://`,
`abfss://`) each have a section of their own:

```toml
[r2]
account_id = "0123456789abcdef"      # or endpoint = "<account>.eu.r2.cloudflarestorage.com"
credentials_file = "/etc/pintaildb/r2.toml"

[gcs]
user_project = "my-project"          # only for a bucket whose requester pays
credentials_file = "/etc/pintaildb/gcs.toml"

[azure]
account_name = "myaccount"           # not needed where the path or the connection string names the account
credential_chain = "managed_identity"
```

The files follow the rules of the S3 one: only the owner may read them, and the server reads them again when the store
refuses what they hold.

| Section | What `credentials_file` holds |
|---|---|
| `[r2]` | `access_key_id`, `secret_access_key` and optionally `session_token` |
| `[gcs]` | `access_key_id` and `secret_access_key` (an HMAC key), or `bearer_token` (an OAuth token) |
| `[azure]` | `connection_string`, or `access_token`, or `tenant_id`, `client_id` and `client_secret` |

On Azure the server can also get its own tokens, with no file: `credential_chain` takes `managed_identity`,
`workload_identity`, `env`, `cli` or `default`, or several with `;` between, tried in order. For a user-assigned
managed identity, give `managed_identity_client_id` instead. The AWS keys of the environment are never sent to a store
with a section of its own. Without `[r2]` or `[gcs]`, those paths are read with `[s3]`.

A remote database is read from object storage again each time the server starts. To keep its blocks on local disk
instead, so a restarted server reads them from there, give a `[remote_block_cache]` section:

```toml
[remote_block_cache]
directory = "/var/cache/pintaildb"   # a local folder; the blocks go in pintaildb_remote_blocks/ inside it
max_size = "10GB"                    # the default; past it, the blocks of the files used least recently go
```

A remote file that changed (its ETag, modification time or size) is read afresh, and its old blocks are deleted.
Users' statements cannot move the folder while `external_access` is off. The same cache outside the server is the
`remote_block_cache_directory` and `remote_block_cache_max_size` settings. Several servers and shells on one machine can
share a folder: `max_size` then limits what they cache there together, so give them all the same one.

`SELECT * FROM pintaildb_remote_block_cache()` lists what the cache holds: a row per remote database file, with its
size, how many of its blocks are cached, the bytes they and its write-ahead log take, when it was last used, and
its folder. While `external_access` is off, it lists only the database the client is connected to.

#### Remote files in statements

Statements can read private files on object storage (`SELECT ... FROM 's3://...'`) in the folders that you list, for the
databases that you list. The server reads them with its own keys, those of the sections above:

```toml
[[remote_files]]
paths = ["s3://reports/2026", "az://exports"]   # a bucket or a folder of one: all that is under it
databases = ["sales"]                           # whose statements may read them
```

- There are none by default. Everyone who may open a listed database can read everything in its folders, so list the
  narrowest folders, and give the server keys that can read no more than it needs.
- The files can only be read: `COPY ... TO` there is refused (SQLSTATE 42501), even where the keys could write.
- Users never see the keys, and what they set (`s3_endpoint`, `s3_region`, `http_proxy`, `redact_http_logs`) does not
  count for these files. A path must start as it is listed: `s3a://reports/2026/x.csv` is not under `s3://reports/2026`.
- It works with `external_access = false`, which is the safer choice: statements then read these folders and no other
  file. It needs `allow_remote_paths = true`, the default.
- A change needs a restart. Keys in a `credentials_file` can be replaced while the server runs, as above.

With `external_access = true`, statements can read other remote files too, but only those that everyone may read: they
are read without credentials. Clients can't give any. Over every protocol, the server refuses with `Permission Error: ... this database takes
no credentials for remote files from its clients` (SQLSTATE 42501):

- `CREATE SECRET` and `DROP SECRET`, temporary and persistent;
- `SET` of `s3_access_key_id`, `s3_secret_access_key`, `s3_session_token`, `extra_http_headers`, `http_proxy_username`,
  `http_proxy_password`, `azure_storage_connection_string`, `azure_credential_chain`, `azure_proxy_user_name` and
  `azure_proxy_password`, and of a proxy address with a user name in it;
- URLs with a user name, with the signature of a pre-signed S3 or Google Cloud Storage URL or an Azure SAS, or with an
  `access_token`, and S3 URLs with keys as parameters. A key in a parameter that only the web server knows as one can't be
  told from any other parameter, and is sent.

Credentials of the server's machine are not used for statements, nor shown to them: secrets stored by
`CREATE PERSISTENT SECRET`, the AWS and Azure credential chains, and `AWS_ACCESS_KEY_ID` and the like in the environment.
A proxy in `HTTP_PROXY` is used, without its password being shown. Settings that say where files are, such as
`s3_endpoint` and `s3_region`, still work. To serve private data, list its folder in `[[remote_files]]`, make it a remote
database in `[[databases]]`, or load it into a local one.

### Users

```toml
[[users]]
name = "alice"
salt = "<from hash-password>"
salted_password = "<from hash-password>"
databases = ["sales"]   # or ["*"] for every database
```

Make each entry with `hash-password`; repeat `--database` for each database the user may open:

```bash
echo 'the password' | pintaildb-server hash-password alice --database sales --database staging
```

Passwords are checked with SCRAM-SHA-256, the method Postgres uses, and only a salted hash is stored.

Send the server SIGHUP (`kill -HUP <pid>`, or `docker kill -s HUP pintaildb`) to read `[[users]]` again without a
restart. A session whose user is gone, or may no longer open its database, ends at its next statement. Changes to
the other sections need a restart.

### TLS

```toml
[tls]
cert = "/etc/pintaildb/server.crt"   # the certificate chain, PEM
key = "/etc/pintaildb/server.key"    # the private key, PEM
```

With `[tls]`, Postgres clients must use TLS (`sslmode=require` or stricter) unless `plaintext = true`, and the
Flight SQL listener uses the same certificate.

### Limits

Each line shows the default:

```toml
[limits]
max_connections = 100           # client sessions at once; one more is refused (SQLSTATE 53300)
max_running_queries = 8         # queries running at once over all sessions; default: the number of cores
queue_timeout_ms = 30000        # how long a query waits for its turn before it fails (53000)
statement_timeout_ms = 0        # how long one statement may run (57014); 0 is no limit
memory_limit = "4GB"            # per database, before queries spill to disk; default: most of the RAM
threads = 8                     # per database, the threads one query runs on; default: all cores
max_failed_logins = 20          # failed logins from one address, over both protocols, before its logins
failed_login_window_secs = 60   # are refused, until the oldest is this old; 0 refuses none
allow_remote_paths = true       # false: SQL can't read files over HTTP or on object storage
```

To give one database (a tenant) its own limits, add a `[tenants.<name>]` section. What it leaves out comes from
`[limits]`; the server-wide `max_connections` and `max_running_queries` still apply too:

```toml
[tenants.sales]
max_connections = 20
max_running_queries = 4
statement_timeout_ms = 60000
memory_limit = "2GB"
threads = 4
max_database_size = "10GB"      # file plus WAL; past it, writes are refused (53100). Needs data_dir.
```

### Health checks and metrics

```toml
[http]
listen = "127.0.0.1:9187"
```

This serves `GET /healthz` (the process answers), `GET /readyz` (it takes clients) and `GET /metrics` (Prometheus
counters of sessions, queries, rows, bytes and memory). They need no login, so listen on an address only your
operators' network reaches. Without the section, none of them is served.

### Arrow Flight SQL

```toml
[flight]
listen = "127.0.0.1:31337"
session_idle_secs = 600         # a session unused this long is closed
max_message_mb = 256            # the largest message a client may send
compression = "none"            # result buffers: "none", "lz4" or "zstd"
```

Without the section, the server serves no Flight SQL. Flight SQL uses the certificate of `[tls]`.

### The notebook

```toml
[notebook]
listen = "0.0.0.0:8766"          # where browsers connect
dir = "/srv/notebooks"           # the notebooks, one folder every user shares
state_dir = "/srv/notebook-state"  # each user's own files; <data_dir>/notebook when left out
idle_minutes = 30                # a user's kernel unused this long is closed
session_hours = 12               # how long a login lasts
# single sign-on through a proxy that logs users in (oauth2-proxy, a load balancer):
# trusted_header = "X-Forwarded-User"
# trusted_proxies = ["10.0.0.5"]
```

With the section, the server also serves the [notebook](notebook.md) to its users in the browser, over the certificate
of `[tls]` (without one, passwords cross the network as typed: the server warns). A user logs in with the name and
password of their `[[users]]` entry, the same as `psql` takes; failed logins count towards `max_failed_logins` of their
address and go to the audit log as protocol `notebook`. A user who may open more than one database picks one, and can
change it from the notebook's status bar.

Each user gets a kernel of their own: one connection on the database the server shares with its Postgres and Flight
SQL sessions, so tables are shared and temporary tables, settings and running queries are the user's. The database's
limits (`memory_limit`, `threads`, `statement_timeout_ms`) and its file sandbox apply to it: unless
`external_access = true`, a notebook can't read local files, export results to them, or take dropped data files.
Notebook queries don't take the permits of `max_running_queries`. The notebooks are one folder all users read and
save; a save over a newer version is refused, as in the single-user notebook. Each user has an Untitled notebook of
their own. The Connections section is not offered: the server's credentials for remote data are its operator's
(`[s3]` and the database entries).

With `trusted_header`, a request from one of `trusted_proxies` that carries the header is logged in as the user it
names, with no password, if that name is one of `[[users]]` (a user without a password, for token logins, is fine).
From any other address the header is ignored, so a client can't name itself.

### Workers

This is experimental. A server can send its large queries to worker processes, on its own machine or on others:

```toml
external_access = true          # queries may read files; not needed for those of [[remote_files]]

[cluster]
listen = "10.0.0.1:31338"       # where the workers register; default 127.0.0.1:31338
secret_file = "/etc/pintaildb/cluster-secret"  # 16 characters or more, readable by its owner only
target_ms = 1000                # queries expected to take longer than this may go to the workers
network_gbps = 10               # the network between the processes, in Gbit/s; default 10
storage_gbps = 10               # what one machine gets from S3 or another remote store, in Gbit/s; default 10

[cluster.tls]                   # needed unless every process is on this machine
ca = "/etc/pintaildb/cluster-ca.crt"
cert = "/etc/pintaildb/cluster-server.crt"
key = "/etc/pintaildb/cluster-server.key"
```

`external_access` is a key of the top level, so it goes above the first section. Start two or more workers of the same
version, each with the secret in its environment:

```bash
PINTAILDB_CLUSTER_SECRET="$(cat cluster-secret)" pintaildb-server worker \
  --coordinator 10.0.0.1:31338 --listen 10.0.0.2:31339 \
  --tls-ca cluster-ca.crt --tls-cert worker.crt --tls-key worker.key
```

- **What they run.** Queries of Parquet, CSV and JSON files on S3 and web servers, and of local files when every worker
  is on the server's machine. A query that reads a table runs on the server. To see which it is, and why, run `SET explain_output = 'all'` and then
  `EXPLAIN`: the optimized plan has a "Cost Model" box with the number of nodes chosen and what each was estimated to
  take. The estimate can be far below the real time, as for a filter that computes much for each row, and the query then
  stays on the server.
- **When they help.** The server estimates how long a query takes with and without the workers, and what the workers
  would send each other. Set `network_gbps` to the speed of your network, or of its slowest link: at 1 Gbit/s most
  queries that one machine can run are faster there. With the default of 10 on such a network, the server can
  send queries to the workers that they make slower. `storage_gbps` is how fast one machine can read remote files, which
  its network or the store may limit: the slower that is, the sooner the server has several machines read them.
- **What they may read.** Workers have no credentials. The server gives them a URL for each file a query reads, with
  the rights of the user's session and no more. On a server these are the folders of
  [`[[remote_files]]`](#remote-files-in-statements), by URLs signed with the server's keys that are good for one file and
  15 minutes, and files that everyone may read. Files on Azure, and those read through a proxy, are read by the
  server.
- **TLS.** `[cluster.tls]` is apart from the `[tls]` of the clients. Every process has a certificate, for TLS servers and
  clients, of a CA that signs for this cluster only: whoever has one, and the secret, is a member. Certificates are for
  the address each process is called at, or all for one `name` (`--tls-name`).
- **Limits.** A worker's memory and `--threads` are shared by the queries it runs; the limits of `[limits]` and
  `[tenants]` on memory hold on the server only. `--memory-limit` (as `4GB`, or `50%` of the machine's memory) is what
  a worker's queries may hold before they spill to disk. The default is 80 % of the machine's memory, so workers that
  share a machine, or run beside the server, each need a limit. The server plans with these limits and its own: for a
  query that does not fit in memory it counts the time that spilling takes, here and on the workers. `EXPLAIN` shows the
  limits. They spill to `--temp-directory`, by default `.tmp` in
  the folder the worker was started in, and at most `--max-temp-directory-size` (as `100GB`; by default there is no
  limit): a query that needs more fails with an "Out of Memory" error, and the worker goes on. So does one at the
  memory limit when spilling is off (`--temp-directory ""`), or in an operator that cannot spill. Workers in containers
  or on different machines each need a spill folder of their own: in a shared one they could overwrite each other's
  files. Those on one machine, outside containers, may share one. For now, a worker can take more than its limit, as
  not all memory is counted: rows on their way between workers and buffers of file scans are not, nor is much of what
  window functions and sorts hold. In a test with 250 MB, workers took 140 to 650 MB. Leave room for that.
  `statement_timeout_ms` and cancel requests stop a query on the workers too.
- **When a worker dies**, what it ran of a query runs again, once, on the workers that are left. With none left, the server runs it
  itself, within its own limits. The query fails if rows of that part were already passed on (as in a query that only
  filters a large file), or if a worker dies in the second run too. The next queries run on the workers left, or on the
  server when fewer than two are.

#### Workers in Docker Compose

The image runs a worker too: give it the command `worker ...`. This example runs a server and two workers on one
machine, with no TLS, so every process has to reach the others at a loopback address. A small container, `net`, owns the
network that all of them share. It also publishes the server's port, so a restart of the server leaves the workers
connected.

```yaml
services:
  net:
    image: pintaildb/pintaildb-server
    entrypoint: ["sleep", "infinity"]
    init: true
    healthcheck: { disable: true }
    restart: unless-stopped
    ports: ["127.0.0.1:5432:5432"]

  server:
    image: pintaildb/pintaildb-server
    network_mode: "service:net"
    restart: unless-stopped
    environment:
      PINTAILDB_CLUSTER_SECRET: ${PINTAILDB_CLUSTER_SECRET:?set it to 16 characters or more}
    volumes:
      - ./pintaildb-server.toml:/etc/pintaildb/pintaildb-server.toml:ro
      - pintaildb-data:/var/lib/pintaildb
      - ./files:/data:ro

  worker1: &worker
    image: pintaildb/pintaildb-server
    network_mode: "service:net"
    restart: unless-stopped
    command: worker --coordinator 127.0.0.1:31338 --memory-limit 2GB --threads 4
    environment:
      PINTAILDB_CLUSTER_SECRET: ${PINTAILDB_CLUSTER_SECRET:?}
    volumes: ["./files:/data:ro"]
    healthcheck: { disable: true }   # the image's check asks the server

  worker2: *worker

volumes:
  pintaildb-data:
```

`pintaildb-server.toml`, followed by the `[[users]]` entry that `hash-password` prints:

```toml
listen = "0.0.0.0:5432"
data_dir = "/var/lib/pintaildb"
plaintext = true            # no TLS for clients: the port is published to this machine only
external_access = true      # any user's SQL may read any file the server can, this one included

[limits]
memory_limit = "2GB"

[http]
listen = "0.0.0.0:9187"

[cluster]
```

Put the Parquet, CSV or JSON files in `files/`, set `PINTAILDB_CLUSTER_SECRET`, run `docker compose up -d` and query
them, as in `SELECT count(*) FROM '/data/*.parquet'`. The workers and the server read the same files at the same paths.
Set the memory limits and `--threads` to fit your machine. If you recreate `net`, recreate the other containers too.

On one machine the workers share the cores the server would use, so queries are seldom faster: use this to try the
feature. On several machines, each worker needs TLS, `--listen 0.0.0.0:31339`, `--advertise` with an address the others
can reach and that port published, and files on S3 or a web server.

`/metrics` has the workers (`pintaildb_cluster_workers`) and the query parts sent to them
(`pintaildb_cluster_fragments_total`).

### Logs, audit log and backups

```toml
[log]
format = "text"                 # or "json", one object per line
level = "info"                  # error, warn, info or debug
```

Logs go to standard error: a line per statement (user, database, command, rows, duration, outcome; never the SQL
or its values), sessions opening and closing, and failed logins.

```toml
[audit]
path = "/var/log/pintaildb/audit.jsonl"
statements = "all"              # "all", "changes" (all but reads) or "none"
```

The audit log is a file of JSON lines: one per login (failed and refused ones too), session end and statement,
with the statement's SQL but never its parameter values. The file is readable by its owner only. To rotate it,
rename it and send SIGHUP, which opens a new file at the path.

```toml
[backup]
dir = "/var/backups/pintaildb"    # must be outside data_dir
interval_minutes = 60
keep = 24
```

Every `interval_minutes`, each database file changed since its last backup is copied, consistently, to
`<dir>/<name>/<name>-<UTC time>.db`. A backup is a database file of its own. To restore one, stop the server, copy
the backup over `<data_dir>/<name>.db`, remove `<name>.db.wal` beside it if there is one, and start the server.

### When the disk is full

If a commit can't be written, as on a full disk, that statement fails, and so does every later statement of every client
on that database ("database has been invalidated"). Other databases of the server go on. Everything confirmed before
that is safe. Make room on the disk, then restart the server: it opens the database again as it was after the last
confirmed commit.

### Token logins (OpenID Connect)

```toml
[oidc]
issuer = "https://login.example.com/"
audience = "pintaildb"
jwks_uri = "https://login.example.com/.well-known/jwks.json"   # or jwks_path = "<file>"
user_claim = "email"            # default "sub"
leeway_secs = 60
# databases_claim = "pintaildb_databases"
# postgres_auth = "password"    # or "oauthbearer"
```

With `[oidc]`, a client may log in with a JWT that `issuer` signed for `audience`. The server checks the signature
against the provider's keys (fetched from `jwks_uri` over HTTPS, or read from `jwks_path`), the issuer, the
audience and the expiry. Only RS256/384/512 and ES256/384 tokens are accepted. `user_claim` must name one of
`[[users]]`, which may then have no password; its `databases` still say what it may open.

- **Flight SQL:** send the token in the handshake, or as the bearer token of every call.
- **Postgres:** a user without a password sends the token as its password. With `postgres_auth = "oauthbearer"`,
  the user logs in with SASL `OAUTHBEARER` instead, as libpq 18 does with `oauth_issuer` and `oauth_client_id`.
  Most other drivers can't do that, so keep `"password"` if you use them.
- **`databases_claim`:** names a claim that lists the databases a token's user may open. With it, a token can log
  in a user that `[[users]]` lacks, to those databases only.

A session that a token opened ends at its first statement after the token expires.

## Connecting over the Postgres protocol

Any Postgres client can connect. Give the user, the database and the TLS mode:

```bash
psql "host=db.example.com port=5433 user=alice dbname=sales sslmode=require"
```

When the client names no database, the server uses the user's name, as Postgres does. A user may open only the
databases its `databases` list names.

The SQL is PintailDB's, not Postgres's: the server runs your statements as they are. It does answer the catalog
queries that clients and BI tools send (`pg_catalog`, `information_schema`, `SET` and `SHOW` of client settings),
so `\dt` and `\d` work in `psql`. Both the simple and the extended query protocol work, so drivers can prepare
statements and bind parameters, and a cancel request (Ctrl-C in `psql`) stops the running query.

From Python, with psycopg:

```python
import psycopg

with psycopg.connect("host=127.0.0.1 port=5433 user=alice password=secret dbname=sales sslmode=require") as conn:
    rows = conn.execute(
        "SELECT name, population FROM cities WHERE population > %s",
        (1_000_000,),
    ).fetchall()
    print(rows)
```

Result types map to Postgres types:

| PintailDB | Postgres |
|---|---|
| `BOOLEAN` | `bool` |
| `TINYINT`, `SMALLINT`, `UTINYINT` | `int2` |
| `INTEGER`, `USMALLINT` | `int4` |
| `BIGINT`, `UINTEGER` | `int8` |
| `UBIGINT`, `HUGEINT`, `UHUGEINT`, `DECIMAL` | `numeric` |
| `FLOAT`, `DOUBLE` | `float4`, `float8` |
| `VARCHAR` | `varchar` |
| `BLOB` | `bytea` |
| `DATE`, `TIME`, `TIMESTAMP`, `TIMESTAMPTZ`, `INTERVAL` | `date`, `time`, `timestamp`, `timestamptz`, `interval` |
| `UUID` | `uuid` |
| anything else (`LIST`, `STRUCT`, `MAP`, `UNION`, ...) | `text` |

## Connecting over Arrow Flight SQL

With `[flight]` in the configuration, Flight SQL clients log in with a `[[users]]` name and password and get results
as Arrow record batches, with no conversion to rows. A client says which database it wants in a `database` header,
unless the user may open only one.

With the ADBC Flight SQL driver for Python (`pip install adbc-driver-flightsql pyarrow`):

```python
import adbc_driver_flightsql
import adbc_driver_flightsql.dbapi as flightsql

ca = open("server.crt").read()
with flightsql.connect(
    "grpc+tls://db.example.com:31337",          # grpc:// for a server with plaintext = true
    db_kwargs={
        "username": "alice",
        "password": "secret",
        "adbc.flight.sql.rpc.call_header.database": "sales",
        adbc_driver_flightsql.DatabaseOptions.TLS_ROOT_CERTS.value: ca,
    },
    autocommit=True,
) as conn, conn.cursor() as cur:
    cur.execute("SELECT country, sum(population) FROM cities GROUP BY country")
    table = cur.fetch_arrow_table()
    print(table)
```

What Flight SQL supports:

- queries, streamed a batch per chunk while they run; a client that stops reading stops the query;
- updates, which return the number of rows changed;
- prepared statements with parameters, bound as Arrow values (one row for a query, a row per run for an update);
- bulk ingest (ADBC's `adbc_ingest`): create, append to or replace a table from an Arrow stream, all or nothing;
- metadata: catalogs, schemas, tables and their Arrow schemas, table types, primary and foreign keys, type info and
  SQL info (ADBC's `adbc_get_info`, `adbc_get_objects`, `adbc_get_table_schema`);
- transactions (begin, commit, rollback), and the current catalog and schema as session options;
- cancel, and closing a session.

The ADBC driver refuses to send a message over 16 MiB unless you raise
`adbc_driver_flightsql.DatabaseOptions.WITH_MAX_MSG_SIZE`. To ingest large batches, set it, up to the server's
`max_message_mb`.

## What is not supported

- **The Postgres SQL dialect.** Statements are PintailDB SQL. Postgres-only syntax and functions that the catalog
  layer does not cover fail.
- **`COPY ... FROM STDIN` and `COPY ... TO STDOUT`** over the Postgres protocol. Load data with `INSERT`, a
  driver's batched inserts, or Flight SQL bulk ingest.
- **Savepoints**, over either protocol.
- **Server files and URLs** from SQL, unless `external_access = true`.
- **Private remote files** from SQL, as [clients can't give credentials](#remote-files-in-statements).
- **Changing server settings** with `SET` while `external_access` is off, apart from the few listed above.
- **Reloading** anything but `[[users]]` without a restart.
