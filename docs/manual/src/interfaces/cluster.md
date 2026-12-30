# Set up a cluster

PintailDB can split one large SQL query over several processes, on one machine or on many. This guide sets up
a server with two workers on your own computer in seven steps, checks that the workers really do the work, and
then moves the same setup to several machines.

It pays off in two cases: your files are large and sit on S3 or a web server, or a query needs more memory
than one machine has. For data that one machine handles well, the server alone is usually just as fast.

Distributed queries are experimental. You need version 0.3.0 or later. To try them in containers, see [Set up
a cluster with Docker](cluster-docker.md); the reference is [Workers](server.md#workers) on the server's page.

## How it works

Clients connect to one server and never talk to the workers. The server decides for each query whether to run
it alone or to split it.

```text,no-check
                 your client, such as psql
                             |
                       SQL and results
                             |
 +-------------------------------------------------------+
 | server: plans every query, runs small ones itself,    |
 |         splits large ones and gathers the results     |
 +-------------------------------------------------------+
         |                                      |
 +----------------+                     +----------------+
 |    worker 1    | -- rows for joins --|    worker 2    |
 +----------------+                     +----------------+
         |                                      |
 +-------------------------------------------------------+
 | Parquet, CSV and JSON files: on S3, on a web server,  |
 | or on the disk, if everything runs on one machine     |
 +-------------------------------------------------------+
```

Each worker reads a different part of the files. For joins and groupings, workers send each other the rows
that belong together. The server needs at least two workers before it splits a query.

## Part 1: a server and two workers on one machine

Everything here runs on your computer and accepts connections from it only. You need Git, Rust 1.95 or later,
`openssl` and `psql`.

### 1. Build the server

```bash
git clone https://github.com/pintaildb/pintaildb.git
cd pintaildb
cargo build --release -p pintaildb-server
export PATH="$PWD/target/release:$PATH"
```

The build takes several minutes. The server and the workers are the same program, `pintaildb-server`.

### 2. Make a folder and a secret

```bash
mkdir -p ~/pintail-cluster/data
cd ~/pintail-cluster
openssl rand -hex 32 > cluster-secret
chmod 600 cluster-secret
```

A worker must show this secret before the server accepts it. Only the file's owner may read it, or the server
refuses to start.

### 3. Write server.toml

```toml
listen = "127.0.0.1:5433"
plaintext = true          # no TLS for clients: only for use on one machine
external_access = true    # users may read files that the server can read

[http]                    # health checks and metrics on 127.0.0.1:9187

[cluster]                 # workers register on 127.0.0.1:31338
secret_file = "cluster-secret"
target_ms = 0             # for this trial: consider workers for every query
network_gbps = 100        # processes on one machine exchange data fast
```

Then add a user. The command prints an entry with a salted hash, so the password itself is not in the file:

```bash
echo 'choose-a-password' | pintaildb-server hash-password alice >> server.toml
```

### 4. Start the server

```bash
pintaildb-server serve --config server.toml
```

### 5. Start two workers

Open two more terminals. In each, set the `PATH` as in step 1, go to `~/pintail-cluster`, and run:

```bash
PINTAILDB_CLUSTER_SECRET="$(cat cluster-secret)" pintaildb-server worker \
  --coordinator 127.0.0.1:31338 --memory-limit 2GB
```

The server's terminal now shows this line twice, once for each worker:

```text,no-check
a worker registered: 127.0.0.1:31341, 8 threads, a memory limit of 2000 MB
```

Set `--memory-limit` whenever workers share a machine. Without it, each one may use up to 80% of the machine's
memory.

### 6. Create example data

Connect from another terminal, also in `~/pintail-cluster`:

```bash
psql -h 127.0.0.1 -p 5433 -U alice -d demo
```

Then write three Parquet files with 12 million rows in total:

```sql,no-run
COPY (SELECT i AS id, i % 7 AS shop, (i % 1000) / 10.0 AS amount
      FROM range(3000000) t(i)) TO 'data/sales-1.parquet' (FORMAT parquet);
COPY (
    SELECT i AS id, i % 7 AS shop, (i % 1000) / 10.0 AS amount
    FROM range(3000000, 6000000) t(i)
)
TO 'data/sales-2.parquet' (FORMAT parquet);
COPY (SELECT i AS id, i % 5 AS channel
      FROM range(6000000) t(i)) TO 'data/orders.parquet' (FORMAT parquet);
```

### 7. Run a query

```sql,no-run
SELECT o.channel, count(*) AS sales, sum(s.amount) AS total
FROM 'data/sales-*.parquet' s
JOIN 'data/orders.parquet' o USING (id)
GROUP BY o.channel
ORDER BY o.channel;
```

```text,no-check
 channel |  sales  |   total
---------+---------+------------
       0 | 1200000 | 59700000.0
       1 | 1200000 | 59820000.0
       2 | 1200000 | 59940000.0
       3 | 1200000 | 60060000.0
       4 | 1200000 | 60180000.0
```

The SQL is the same as on a single machine. Nothing in the query says that workers are involved.

## Check that the workers were used

Put `EXPLAIN` in front of the query. A `Fragment Gather` near the top means the query was split and sent to
workers:

```text,no-check
╭─ Fragment Gather ─╮
│ Exchanges: 3      │
│ Fragments: 6      │
╰───────────────────╯
```

The metrics page counts the workers, and the query parts sent to them:

```bash
curl -s http://127.0.0.1:9187/metrics | grep ^pintaildb_cluster
```

```text,no-check
pintaildb_cluster_workers 2
pintaildb_cluster_fragments_total 6
```

### Why a query did, or did not, go to workers

The server estimates how long each query takes on one machine and on more, and picks. To see its reasoning,
ask for the optimized plan:

```sql,no-run
SET explain_output = 'optimized_only';
EXPLAIN SELECT o.channel, count(*) AS sales, sum(s.amount) AS total
FROM 'data/sales-*.parquet' s
JOIN 'data/orders.parquet' o USING (id)
GROUP BY o.channel
ORDER BY o.channel;
```

```text,no-check
╭─ Cost Model ──────────────────────────────────────────╮
│ Nodes: 2                                              │
│ Reason:                                               │
│ target out of reach: nodes while each pays            │
│ Memory limits:                                        │
│ 13744 MB here, 2000 MB on a worker                    │
│ On 1:                                                 │
│ 0.174 s, 108.0 MB held, 0.0 MB spilled, 0.0 MB sent   │
│ On 2:                                                 │
│ 0.134 s, 108.0 MB held, 0.0 MB spilled, 129.0 MB sent │
╰───────────────────────────────────────────────────────╯
```

Here two workers were expected to be faster, so the query was split. Your numbers will differ with your
processor and memory.

Before real use, set `target_ms` back to 1000, its default. Queries that the server expects to finish within a
second then stay on it, which is faster for them.

## Part 2: several machines

Three things change: the files must be where every worker can reach them, the processes need TLS between them,
and the network speed must be set to its real value. The example has a server at `10.1.0.1` and workers at
`10.1.0.11` and `10.1.0.12`.

### 1. Put the files on S3 or a web server

Once a worker may be on another machine, local files are read by the server alone, even if every machine has
the same folder. Use S3 or another S3-compatible store, Google Cloud Storage, or a web server. Files on Azure
are read by the server only.

### 2. Make certificates for the cluster

Use a certificate authority (CA) of its own for the cluster. Anyone with a certificate it signed, and the
secret, can join.

```bash
# the cluster's own CA
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
  -days 3650 -subj "/CN=pintaildb cluster CA" \
  -keyout cluster-ca.key -out cluster-ca.crt

# a key and a certificate for the cluster's processes
openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
  -subj "/CN=pintaildb-cluster" -keyout cluster.key -out cluster.csr

printf '%s\n' 'basicConstraints=CA:FALSE' \
  'subjectAltName=DNS:pintaildb-cluster' \
  'extendedKeyUsage=serverAuth,clientAuth' > cluster.ext

openssl x509 -req -in cluster.csr -CA cluster-ca.crt -CAkey cluster-ca.key \
  -CAcreateserial -days 365 -extfile cluster.ext -out cluster.crt

chmod 600 cluster-ca.key cluster.key
```

Copy `cluster-ca.crt`, `cluster.crt`, `cluster.key` and `cluster-secret` to each machine over a safe channel
such as `scp`. Keep `cluster-ca.key` off them: it can sign new members. You can also sign one certificate for
each machine, all with the same name.

### 3. Configure the server

```toml
listen = "0.0.0.0:5432"
data_dir = "/var/lib/pintaildb"

[tls]                                 # for the clients
cert = "/etc/pintaildb/server.crt"
key = "/etc/pintaildb/server.key"

[s3]
region = "eu-central-1"
credentials_file = "/etc/pintaildb/s3.toml"   # access_key_id, secret_access_key

[[remote_files]]                      # what queries may read, and in which database
paths = ["s3://my-bucket/sales"]
databases = ["demo"]

[cluster]
listen = "10.1.0.1:31338"
secret_file = "/etc/pintaildb/cluster-secret"
target_ms = 1000
network_gbps = 10                     # between the machines
storage_gbps = 10                     # from S3 to one machine

[cluster.tls]                         # between the server and the workers
ca = "/etc/pintaildb/cluster-ca.crt"
cert = "/etc/pintaildb/cluster.crt"
key = "/etc/pintaildb/cluster.key"
name = "pintaildb-cluster"
```

Add users with `hash-password` as in Part 1, and make `s3.toml` readable by its owner only (`chmod 600`).
`external_access` is left out on purpose: queries then read the listed folders and no other files.

At the start, the server warns about `[cluster] without external_access`. With `[[remote_files]]` set, you can
ignore it.

The workers never get your S3 keys. The server sends them a signed link for each file, which works for 15
minutes.

### 4. Start a worker on each machine

```bash
PINTAILDB_CLUSTER_SECRET="$(cat cluster-secret)" pintaildb-server worker \
  --coordinator 10.1.0.1:31338 --listen 10.1.0.11:31339 \
  --tls-ca cluster-ca.crt --tls-cert cluster.crt --tls-key cluster.key \
  --tls-name pintaildb-cluster \
  --temp-directory /var/tmp/pintaildb-spill
```

On the second machine, use its own address after `--listen`. Open port 31338 on the server and 31339 on the
workers for each other: workers also send rows directly to one another.

### 5. Query the files

```sql,no-run
SELECT shop, sum(amount) AS total
FROM 's3://my-bucket/sales/*.parquet'
GROUP BY shop
ORDER BY total DESC;
```

## Settings that matter

| Setting | Where | Default | What it does |
| --- | --- | --- | --- |
| `target_ms` | server | 1000 | Queries expected to finish within this time stay on the server. |
| `network_gbps` | server | 10 | Speed between the machines, or of the slowest link. At 1, most queries that fit on one machine are faster there. |
| `storage_gbps` | server | 10 | How fast one machine reads remote files. The lower it is, the sooner several machines read them. |
| `--memory-limit` | worker | 80% of memory | What the worker's queries may hold before they write to disk. Leave some room: not all memory is counted yet. |
| `--threads` | worker | all cores | The most threads for each part of a query. |
| `--temp-directory` | worker | `.tmp` | Where the worker writes what does not fit in memory. Each machine or container needs its own. |
| `--max-temp-directory-size` | worker | no limit | A query that needs more fails, and the worker goes on. |

## When a worker stops

The server runs the lost part again, once, on the workers that are left. With none left, it runs the part
itself. A query fails only if rows of that part were already passed on, or if a worker is lost in the second
run too.

You can try it: stop one worker with Ctrl-C and run the example query again. It gives the same result. With
fewer than two workers, new queries run on the server until another worker registers.

## Common problems

| What you see | What to do |
| --- | --- |
| `the cluster secret is missing or wrong` | Give the worker the same secret as the server's `secret_file`. |
| The worker does not register | Check that the server can reach the worker's `--listen` address. If the worker listens on `0.0.0.0`, add `--advertise` with its real address. |
| The server refuses the worker's version | Run the same build of `pintaildb-server` everywhere. |
| `Nodes: 1` in the Cost Model, with times | The server expects no gain from workers. This is normal for small queries. |
| `the workers cannot run this query` | The query reads a database table, or files the workers cannot reach. |
| Queries got slower with workers | Set `network_gbps` to the real speed of your network. |

## Limits today

- Workers read Parquet, CSV and JSON files. A query that reads a database table runs on the server, even if it
  also reads files.
- There is one server. If it stops, queries stop too, until it is back.

## Read more

- [Workers](server.md#workers) and the other settings of the [server](server.md)
- [Remote files in statements](server.md#remote-files-in-statements): what queries on a server may read
- [The design of distributed queries](https://github.com/pintaildb/pintaildb/blob/main/docs/DISTRIBUTED.md)
