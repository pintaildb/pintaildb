# Set up a cluster with Docker

One `docker compose up` starts a small PintailDB cluster on your computer: a server, two workers, and a web
server that holds the data files. You then run a query over 12 million rows, see that the workers ran it, add
a third worker, and stop one.

The cluster is for learning and trying things out. On one computer it isn't faster than a single server, but
the parts are the same as in a cluster of several machines.

Distributed queries are experimental. You need version 0.3.0 or later of the image
`pintaildb/pintaildb-server`. You also need Docker with Compose, `openssl` and `psql`.

## What you will build

```text,no-check
                  psql on your computer
                            |
                    SQL on port 5432
                            |
 +------------------- Docker network -------------------+
 |                          |                           |
 |   +----------------------------------------------+   |
 |   |            server, at 172.30.0.2             |   |
 |   +----------------------------------------------+   |
 |          |                              |            |
 |   +--------------+               +--------------+    |
 |   |   worker 1   | --- rows ---- |   worker 2   |    |
 |   +--------------+               +--------------+    |
 |          |                              |            |
 |   +----------------------------------------------+   |
 |   |   files: a web server for the Parquet files  |   |
 |   +----------------------------------------------+   |
 +------------------------------------------------------+
```

You only talk to the server. It splits a large query, each worker reads and joins a part of the data, and the
server puts the results together.

## Step 1: Make the folder, the secret and the certificates

```bash
mkdir -p pintail-docker/data
cd pintail-docker
chmod 777 data        # the server in its container writes the example data here
```

Each container has an address of its own, so the server and the workers must use TLS between them. Save this
as `make-certs.sh`:

```bash
#!/bin/sh
# makes the secret and the TLS files that only this cluster uses
set -eu
mkdir -p tls && cd tls
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
  -days 3650 -subj "/CN=pintaildb cluster CA" -keyout ca.key -out ca.crt
openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
  -subj "/CN=pintaildb-cluster" -keyout cluster.key -out cluster.csr
printf '%s\n' 'basicConstraints=CA:FALSE' \
  'subjectAltName=DNS:pintaildb-cluster' \
  'extendedKeyUsage=serverAuth,clientAuth' > cluster.ext
openssl x509 -req -in cluster.csr -CA ca.crt -CAkey ca.key -CAcreateserial \
  -days 365 -extfile cluster.ext -out cluster.crt
cd ..
echo "PINTAILDB_CLUSTER_SECRET=$(openssl rand -hex 32)" > .env
chmod 600 .env tls/*.key
```

Run it once:

```bash
sh make-certs.sh
```

The folder `tls` now holds the certificates, and `.env` holds the secret that every worker must show. Compose
reads `.env` by itself. Don't put either of them into Git.

On Linux, also let the user in the container (number 10001) read the key. Docker Desktop doesn't need this.

```bash
sudo chown 10001 tls/cluster.key
```

## Step 2: Configure the server

Save this as `server.toml`:

```toml
listen = "0.0.0.0:5432"
data_dir = "/var/lib/pintaildb"
plaintext = true              # no TLS for clients: the port is open to this machine only
external_access = true        # queries may read files that the server can read

[http]
listen = "0.0.0.0:9187"       # health checks and metrics

[limits]
memory_limit = "1GB"

[cluster]
listen = "172.30.0.2:31338"   # where the workers register
target_ms = 0                 # for this trial: consider workers for every query
network_gbps = 100            # containers on one machine exchange data fast

[cluster.tls]
ca = "/etc/pintaildb/tls/ca.crt"
cert = "/etc/pintaildb/tls/cluster.crt"
key = "/etc/pintaildb/tls/cluster.key"
name = "pintaildb-cluster"
```

Then add a user. The file gets a salted hash, not the password:

```bash
echo 'choose-a-password' | docker run --rm -i \
  pintaildb/pintaildb-server hash-password alice >> server.toml
```

## Step 3: Describe the containers

Save this as `compose.yaml`:

```yaml
services:
  server:
    image: pintaildb/pintaildb-server
    environment:
      PINTAILDB_CLUSTER_SECRET: ${PINTAILDB_CLUSTER_SECRET}
    ports:
      - "127.0.0.1:5432:5432"
      - "127.0.0.1:9187:9187"
    volumes:
      - ./server.toml:/etc/pintaildb/pintaildb-server.toml:ro
      - ./tls/ca.crt:/etc/pintaildb/tls/ca.crt:ro
      - ./tls/cluster.crt:/etc/pintaildb/tls/cluster.crt:ro
      - ./tls/cluster.key:/etc/pintaildb/tls/cluster.key:ro
      - databases:/var/lib/pintaildb
      - ./data:/data              # to write the example data
    networks:
      cluster:
        ipv4_address: 172.30.0.2

  worker:
    image: pintaildb/pintaildb-server
    environment:
      PINTAILDB_CLUSTER_SECRET: ${PINTAILDB_CLUSTER_SECRET}
    entrypoint: ["/bin/sh", "-c"]
    command:
      - >-
        exec pintaildb-server worker
        --coordinator 172.30.0.2:31338
        --listen "$$(hostname -i):31339"
        --memory-limit 1GB
        --tls-ca /etc/pintaildb/tls/ca.crt
        --tls-cert /etc/pintaildb/tls/cluster.crt
        --tls-key /etc/pintaildb/tls/cluster.key
        --tls-name pintaildb-cluster
    healthcheck:
      disable: true               # the image's check is for the server
    volumes:
      - ./tls/ca.crt:/etc/pintaildb/tls/ca.crt:ro
      - ./tls/cluster.crt:/etc/pintaildb/tls/cluster.crt:ro
      - ./tls/cluster.key:/etc/pintaildb/tls/cluster.key:ro
    depends_on: [server]
    deploy:
      replicas: 2
    networks: [cluster]

  files:                          # a web server for the data files
    image: nginx:alpine
    volumes:
      - ./data:/usr/share/nginx/html:ro
    networks: [cluster]

volumes:
  databases:

networks:
  cluster:
    ipam:
      config:
        - subnet: 172.30.0.0/24
          ip_range: 172.30.0.128/25   # the other containers, so that .2 stays free
```

Three choices in this file matter:

- **The server has a fixed address.** Workers are given the server's address as numbers, not as a name such as
  `server`.
- **Each worker announces its own address.** `hostname -i` prints the address of the container, so the same
  entry works for any number of workers.
- **A web server holds the files.** Workers in other containers count as other machines, and those can't read
  local files. In real use, S3 takes this place.

## Step 4: Start the cluster

```bash
docker compose up -d
docker compose logs server | grep registered
```

The second command shows one line for each worker. If it shows none, wait a few seconds and run it again.

```text,no-check
a worker registered: 172.30.0.130:31339, 8 threads, a memory limit of 1000 MB
a worker registered: 172.30.0.131:31339, 8 threads, a memory limit of 1000 MB
```

## Step 5: Create example data

Connect with `psql` and the password you chose:

```bash
psql -h 127.0.0.1 -p 5432 -U alice -d demo
```

Write three Parquet files, with 12 million rows in total, into the folder that the web server shares:

```sql,no-run
COPY (SELECT i AS id, i % 7 AS shop, (i % 1000) / 10.0 AS amount
      FROM range(3000000) t(i)) TO '/data/sales-1.parquet' (FORMAT parquet);
COPY (
    SELECT i AS id, i % 7 AS shop, (i % 1000) / 10.0 AS amount
    FROM range(3000000, 6000000) t(i)
)
TO '/data/sales-2.parquet' (FORMAT parquet);
COPY (SELECT i AS id, i % 5 AS channel
      FROM range(6000000) t(i)) TO '/data/orders.parquet' (FORMAT parquet);
```

## Step 6: Run a query on the cluster

Read the files through the web server. Its name in the cluster is `files`:

```sql,no-run
SELECT o.channel, count(*) AS sales, sum(s.amount) AS total
FROM read_parquet(
    ['http://files/sales-1.parquet', 'http://files/sales-2.parquet']
) s
JOIN 'http://files/orders.parquet' o USING (id)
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

A web server can't list its files, so each one is named. On S3 you can write `'s3://my-bucket/sales-*.parquet'`.

## Step 7: See that the workers did the work

The web server's log shows who read the files. Count its requests by address:

```bash
docker compose logs files | grep GET | awk '{print $3}' | sort | uniq -c
```

```text,no-check
  53 172.30.0.130
  52 172.30.0.131
   2 172.30.0.2
```

The two workers read the data, about half each. The server at `172.30.0.2` made only two requests. Your
numbers will differ a little.

Two more places to look:

- `EXPLAIN` in front of the query shows a `Fragment Gather` step when the query is split over workers.
- `curl -s http://127.0.0.1:9187/metrics | grep ^pintaildb_cluster` shows the number of workers and of the
  query parts sent to them.

## Step 8: Add a worker, and stop one

Start a third worker. It registers by itself, and the next query is split in three:

```bash
docker compose up -d --scale worker=3
```

Now stop one the hard way, if you like while a query runs:

```bash
docker kill pintail-docker-worker-2
```

The query still gives the right result: the server runs the lost part again on the workers that are left. With
no worker left, it runs queries itself.

Bring the stopped worker back:

```bash
docker compose up -d --scale worker=3
```

## Step 9: Clean up

```bash
docker compose down -v
```

This removes the containers, the network, and the volume with the server's databases. The folder with your
files stays.

## A shorter setup for local files

To try workers on local files, without TLS or a web server, let all containers share one network. A small idle
container, for example `net`, publishes the ports, and the server and the workers use
`network_mode: "service:net"`. They then reach each other at `127.0.0.1`, and each needs the data folder
mounted at the same path. This works on one machine only.

## Common problems

| What you see | What to do |
| --- | --- |
| `Address already in use` when the server starts | Another container took `172.30.0.2`. Keep the `ip_range` line in `compose.yaml`. |
| A Docker error that the address pool overlaps | Another network uses `172.30.0.0/24`. Choose another subnet in `compose.yaml` and `server.toml`. |
| Port 5432 is taken | A database runs there already. Change the first number, as in `127.0.0.1:5433:5432`, and connect to 5433. |
| `the cluster secret is missing or wrong` | You made a new `.env` after the start. Run `docker compose up -d` again. |
| Permission denied for `cluster.key` on Linux | Run the `chown` command of step 1. |
| `EXPLAIN` shows no `Fragment Gather` | The server expects no gain from workers, or fewer than two are registered. |

## From here to several machines

- Put the data on S3 instead of the example's web server, and list its folder under `[[remote_files]]`. Leave
  `external_access` out, so that queries read nothing else.
- Run a worker on each machine. Each needs an address that the server and the other workers can reach.
- Set `network_gbps` to the real speed of your network, and `target_ms` back to 1000. Small queries then stay
  on the server, which is faster for them.
- Give the server a `[tls]` section and remove `plaintext`, so that clients connect safely too.

[Set up a cluster](cluster.md) explains these settings. The reference is [Workers](server.md#workers) on the
server's page.
