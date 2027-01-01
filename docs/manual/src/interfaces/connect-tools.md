# Connect dashboards and SQL tools

Dashboards and graphical SQL tools connect to [`pintaildb-server`](server.md) as if it were a Postgres database. Choose
"PostgreSQL" in the tool and enter the address of the server.

These were tried with the 0.4.2 server:

| Tool | Works | Doesn't work yet |
|---|---|---|
| [Grafana](#grafana) 13.0 | Panels and variables written in SQL, with the time filter of the dashboard | The query builder's list of tables |
| [Metabase](#metabase) 0.66 | Questions written in SQL, with variables | The query builder, as no tables are listed |
| [DBeaver](#dbeaver) 26.2 | The connection, and the queries it sends for tables, views, columns and data | Primary keys |
| [psql](#psql) 18 | Queries, `\dt`, `\d` | |

A tool opens the server's databases, not a file: it can't read a `.db` file by itself. To use a file you have, put it in the
server's `data_dir`, or name it in a [`[[databases]]`](server.md#listening-databases-and-file-access) entry. While the server has
it open, no other program can.

## What to enter

Every tool asks for the same things:

| Field | Value |
|---|---|
| Type | PostgreSQL |
| Host | The machine the server runs on |
| Port | 5432 for the Docker image; otherwise the port of `listen`, 5433 by default |
| Database | The name of the database. `sales` is the file `sales.db` in the server's `data_dir` |
| User and password | Those of a [`[[users]]`](server.md#users) entry |
| TLS or SSL | `require` or stricter if the server has a certificate; `disable` if it has `plaintext = true` |

Two things to know before you start:

- **A name that doesn't exist makes a new database.** If a tool connects and shows nothing, check the spelling of the database
  first.
- **If the tool runs in a container, `localhost` is that container.** With Docker Desktop, use `host.docker.internal` for a server on
  your own machine. For two containers, put both in one Docker network and use the name of the server's container.

Give each tool a user of its own that may open only the databases it needs. Such a user can also change the data. For
dashboards that must not, serve the database with `read_only = true`.

### A server to try it with

With Docker, this starts one on your own machine, without TLS:

```bash
docker run -d --name pintaildb \
  -p 127.0.0.1:5432:5432 \
  -e PINTAILDB_PASSWORD='choose-a-password' \
  -v pintaildb-data:/var/lib/pintaildb \
  pintaildb/pintaildb-server
```

The user is `pintaildb`. The examples below use this table, in the database `sales`:

```sql
CREATE TABLE orders (
    id INTEGER, ordered_at TIMESTAMP, city VARCHAR, amount DECIMAL(10, 2)
);
INSERT INTO orders
SELECT range, TIMESTAMP '2026-03-01' + range * INTERVAL 1 HOUR,
       ['Pune', 'Lyon', 'Oslo'][range % 3 + 1], (range * 37 % 500) / 10
FROM range(700);
```

## Grafana

1. Under **Connections**, add a data source of the type **PostgreSQL**.
2. Enter host and port as one value, such as `db.example.com:5432`, then the database, the user and the password.
3. Set **TLS/SSL Mode** as above, and leave **TimescaleDB** off.
4. Choose **Save & test**. It should say "Database Connection OK".

In a panel, switch the query from **Builder** to **Code**, as the builder can't list the tables yet. Grafana's macros work. This
draws a line for each city:

```sql,no-run
SELECT $__timeGroupAlias(ordered_at, '1d'),
       city AS metric,
       sum(amount) AS revenue
FROM orders
WHERE $__timeFilter(ordered_at)
GROUP BY 1, 2
ORDER BY 1
```

Set **Format** to **Time series** for it. `$__timeFilter` keeps the rows of the time range chosen in the dashboard, and
`$__timeGroupAlias` puts them together by day. Grafana's times are in UTC, so store the timestamps in UTC too.

For a variable with the list of cities, add one of the type **Query** with:

```sql
SELECT DISTINCT city FROM orders ORDER BY city;
```

```text
┌─────────┐
│  city   │
│ varchar │
├─────────┤
│ Lyon    │
│ Oslo    │
│ Pune    │
└─────────┘
```

## Metabase

1. In the admin settings, under **Databases**, add a database of the type **PostgreSQL**.
2. Enter host, port, database name, user and password.
3. Turn on **Use a secure connection (SSL)** only if the server has a certificate.

The connection works, but the list of tables stays empty, so questions made with the query builder, and the automatic charts,
don't work yet. Use **New**, then **SQL query**:

```sql
SELECT date_trunc('week', ordered_at) AS week, sum(amount) AS revenue
FROM orders
GROUP BY ALL
ORDER BY week
LIMIT 3;
```

```text
┌─────────────────────┬───────────────┐
│        week         │    revenue    │
│      timestamp      │ decimal(38,2) │
├─────────────────────┼───────────────┤
│ 2026-02-23 00:00:00 │        521.20 │
│ 2026-03-02 00:00:00 │       4322.00 │
│ 2026-03-09 00:00:00 │       4150.80 │
└─────────────────────┴───────────────┘
```

The results can be drawn, saved and put on a dashboard. Variables in double braces work too, as in `WHERE city = {{city}}`.

## DBeaver

1. Choose **New Database Connection**, then **PostgreSQL**.
2. Enter host, port, database, user and password.
3. Choose **Test Connection**, then **Finish**.

The tables are under the schema `main`, where Postgres has `public`. Primary keys aren't shown yet, so DBeaver may ask you which
columns tell the rows of a table apart before it saves an edit. In the SQL editor, write PintailDB's SQL, not that of Postgres.

Other tools that use the Postgres JDBC driver connect in the same way.

## psql

```bash
psql "host=127.0.0.1 port=5432 user=pintaildb dbname=sales sslmode=disable"
```

`\dt` lists the tables, `\dv` the views, and `\d orders` shows the columns of one.

## If it doesn't work

| What you see | Cause |
|---|---|
| The connection is refused | The server isn't running, or listens on another port or only on `127.0.0.1` (`listen`) |
| An error about SSL or TLS | The tool and the server don't agree: see the TLS line [above](#what-to-enter) |
| The password is wrong, though it is right | The user may not exist on this server: each is a [`[[users]]`](server.md#users) entry |
| The list of tables is empty | The name of the database is misspelled, or the tool is one of those in the table at the top |
| `schema "public" does not exist` | Write `main.orders`, or only `orders` |
| A function or a piece of syntax is unknown | The query is in the dialect of Postgres; see [The SQL dialect](../sql/README.md) |
| Queries wait, then fail after 30 seconds | More queries than `max_running_queries` run at once; see [Limits](server.md#limits) |

If a tool sends a query of its own that fails, please open an
[issue](https://github.com/pintaildb/pintaildb/issues) with the name of the tool and the message.
