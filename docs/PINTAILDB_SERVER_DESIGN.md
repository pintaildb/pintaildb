# pintaildb-server: design draft

Status, 2026-12-03: phases 0 and 1 are built (phases 167–198 of the work); phase 1 waits on the engine's
memory accounting (§10 item 6, §11).

## 1. Goal

Run PintailDB as a network service on one machine. Clients connect over the network, run SQL
and get results back. This is "Level 1" of the cloud plan: one server process, one or more
databases, many concurrent clients. The engine stays single-node and in-process.

Out of scope for this document: data on object storage (S3), stateless compute and distributed
queries. Section 9 says what this design must leave room for.

## 2. Requirements

**Must have**
- Standard clients work unchanged: `psql`, JDBC/ODBC Postgres drivers, BI tools (DBeaver,
  Grafana, Metabase).
- Many concurrent sessions. Each session has its own transaction state and settings.
- Authentication and TLS.
- Per-query limits: timeout and memory, so one client can't take down the server.
- Cancel a running query from the client (Ctrl-C in `psql`).
- Graceful shutdown: stop accepting connections, let running queries finish or cancel them,
  then checkpoint.

**Should have**
- A fast columnar path for data tools (Python, Polars, Spark) via Arrow Flight SQL.
- Metrics (Prometheus) and structured logs.
- Separate databases per tenant.

**Not in this version**
- Replication, high availability, more than one writer process per database file.
- Splitting a query across machines.

## 3. Where it sits in the crate graph

```
common → parser → core (catalog … execution) → main → pintaildb → server
                                                              ↘ cli, capi
```

- New crate **`crates/pintaildb-server`**, a library plus a `pintaildb-server` binary.
- It depends on `pintaildb` (the public `Database` / `Connection` API), never on `pintaildb-core`
  internals. If the server needs something the public API lacks, add it to `pintaildb` (or
  `pintaildb-database`) first.
- Networking dependencies (`tokio`, `rustls`, `pgwire`, `arrow-flight`, `tonic`) are allowed
  **only** in this crate. No engine crate gets an async runtime.
- No `unsafe` (`CLAUDE.md` §3: the server is not on the allowed list).
- Wait for the planned `pintaildb-core` crate split (`CLAUDE.md` §1) before landing this, or at
  least make sure the server only uses the `pintaildb` crate's API, so the split doesn't touch it.

## 4. Protocols

| Protocol | For | Crate | Phase |
|---|---|---|---|
| Postgres wire v3 | psql, drivers, BI tools | `pgwire` | 1 |
| Arrow Flight SQL | Python/Polars/Spark, bulk transfer | `arrow-flight` (gRPC via `tonic`) | 2 |
| HTTP + JSON | curl, simple apps, health checks | `axum` or `hyper` | health/metrics in 1, queries later |

**Why the Postgres protocol first:** every language and BI tool already speaks it, so we get
clients for free. Costs:
- Row-oriented: results are converted from `DataChunk` to rows (text or binary format per
  column). This is a cold, per-row path that lives in the server, so it is fine under
  `CLAUDE.md` §2, but convert from typed vectors where possible, not via `Value` for each cell.
- Type mapping: Pintail types → Postgres OIDs. Types with no Postgres equivalent (`HUGEINT`,
  `UNION`, `MAP`, `STRUCT`, `LIST`) are sent as text (or as `numeric` for `HUGEINT`).
- Catalog queries: BI tools query `pg_catalog` and `information_schema`. The C++ baseline already has a
  `pg_catalog` compatibility layer; check how much of it Pintail has before promising tool support.

**Arrow Flight SQL** second: results are already columnar. Phase 199 made `arrow_export.rs`
convert a chunk's typed vectors to a record batch (`chunk_batch`) and added
`Connection::query_arrow_stream`, which gives a batch per chunk while the query runs. Since phase 212
nested types are copied from their typed child vectors too (a list's or array's items, gathered only
when they are not already in row order, a struct's children, a map's entries). Since phase 217 the types
Arrow gets as text (UUID, BIGNUM, ...) are cast to VARCHAR a column at a time and copied as strings, the text
a SQL CAST gives; only a column that cast refuses goes value by value. Phase 213 gives the rest of the types the
Arrow types C++ gives them by default: UHUGEINT as DECIMAL(38, 0) (its bits), TIME WITH TIME ZONE as
its time of day, TIME_NS and TIMESTAMP_TZ_NS in nanoseconds, BIT as its stored bytes, an ENUM as a
dictionary of its values, an ARRAY as a fixed-size list and a UNION as a sparse union.

Flight SQL as built (phase 200, `[flight] listen`, `src/flight.rs`, on `tonic` with the `[tls]`
certificate):
- **Login:** the handshake takes HTTP Basic credentials of a `[[users]]` entry, checked against its
  SCRAM salted password, and the database from a `database` header (or the user's only one). It
  opens a session (a connection, one of `max_connections`) and answers with a bearer token, which
  every later call sends. A session unused for `session_idle_secs` (600) is closed.
- **Queries:** `GetFlightInfo(CommandStatementQuery)` prepares the statement for its schema and
  gives a ticket holding the SQL; `DoGet` runs it under `max_running_queries` and streams a batch
  per chunk. A client that stops reading interrupts the query. Since phase 228 a client that gives up on any other
  call (its deadline passes, it goes away) interrupts the statement the call runs, or keeps it from starting, so the
  session's connection is free again: an update, an ingest, a prepare, a metadata query. Each call has an
  interrupt handle of its own (§7), so it never stops the session's next statement.
- **Updates:** `DoPut(CommandStatementUpdate)` returns the rows changed.
- Statements are counted in `/metrics` and logged as the Postgres ones are; shutdown ends idle
  sessions at once and interrupts running ones.
- **Prepared statements (phase 202):** `CreatePreparedStatement` gives a handle of the session and
  the result and parameter schemas; `DoPut` binds Arrow values (one row for a query, a row per run
  for an update, as ADBC's bulk bind does); `ClosePreparedStatement` drops it. Since phase 210 the values are read
  as ingest reads Arrow (`pintaildb::arrow_chunks`), so every type ingest takes binds, nested ones too, and a NULL
  keeps its type.
- **Metadata (phase 202):** `GetSqlInfo` (the server's name and version, and since phase 218 its SQL, below),
  `GetCatalogs` (the session's databases), `GetDbSchemas`, `GetTables` (tables and
  views, each table's Arrow schema when asked, filtered by catalog, patterns and types) and
  `GetTableTypes`, read from `pintaildb_databases()`, `pintaildb_schemas()`, `pintaildb_tables()` and
  `pintaildb_views()`.
- **Transactions (phase 204):** `BeginTransaction` and `EndTransaction` (commit or rollback), one at a time per
  session as its connection has. While one is open, a statement (query, update or prepare) must name it, and one
  that names none or another is refused, not run inside it; a prepared statement runs only in the transaction it
  was prepared in. A failed commit leaves no transaction open. `GetSqlInfo` says transactions, no savepoints.
- **Cancel (phase 204):** `CancelFlightInfo`, and the older `CancelQuery`, interrupt the session's query if it
  runs a ticket of the `FlightInfo` (`CANCELLING`), and answer `NOT_CANCELLABLE` otherwise. The handle it
  interrupts is the query's own (§7), so a late cancel can't stop the next statement of a transaction.
- **Schema and poll (phase 223, `src/flight_service.rs`):** `GetSchema` (ADBC's `ExecuteSchema`) gives the schema
  `GetFlightInfo` gives, so a query is prepared and not run; `PollFlightInfo` (ADBC's incremental execution) gives
  the `FlightInfo`, complete at once (no next descriptor, progress 1), since a query runs only when its ticket is
  read. arrow-flight's Flight SQL layer answers both "not implemented" and a `FlightSqlService` can't take them over,
  so the server runs a thin Flight service that answers them and passes every other call to the Flight SQL one.
- **Session options (phase 225, `src/flight_session_options.rs`):** the `SetSessionOptions`, `GetSessionOptions`
  and `CloseSession` actions, with their `Flight.proto` messages written out with prost (arrow-flight 60 has none).
  The options are `catalog` and `schema`, as ADBC's current catalog and schema: setting them runs `USE`, and one
  the session can't set (no such database or schema, a value that is no string, another name) comes back with
  `INVALID_VALUE` or `INVALID_NAME`. `CloseSession` drops the session's token at once (`CLOSED`, or `CLOSING`
  while a query runs, whose connection closes as it ends), rolling back a transaction left open. Phase 233 saw
  the ADBC driver use them: its current schema and its session options (`adbc.flight.sql.session.option.schema`)
  arrive as `schema`, and closing its connection sends `CloseSession`. Preparing now binds with the
  session's search path, as running does (it bound with `main` only), so a query of the current schema prepares.
- **Message size (phase 226):** a client may send messages of up to `[flight] max_message_mb` (256): gRPC's usual 4
  MiB refused a batch over 4 MB that a client sends as one message, as Arrow C++'s Flight client (pyarrow) and the ADBC
  driver do (both seen in phase 233); arrow-rs splits its batches into ~2 MB messages. C++'s Flight server takes any size;
  the limit keeps one message from taking more memory than that. Results the server sends are split into ~2 MB
  messages as before.
- **Compression (phase 229):** `[flight] compression` (`none`, `lz4` or `zstd`; `none` by default) compresses the
  Arrow IPC buffers of query results, as Arrow's IPC compression does, which pyarrow, Arrow C++'s ADBC driver and
  arrow-rs (with `ipc_compression`) read; Flight has no way to ask a client what it reads, so it is the server's
  setting, off unless set. Batches a client sends compressed (to ingest or bind) are read whatever the setting:
  before, a compressed batch was refused.
- **Statements without query rows run at `GetFlightInfo` (phase 233):** a statement that returns no query rows (DDL,
  an update) runs when its `FlightInfo` is asked for, and its result (the rows changed, if any) is kept in the
  session for its ticket's `DoGet`, which gives it once. ADBC's `execute` sends every statement as a query and reads
  its ticket lazily, so a `CREATE SCHEMA` it sent did not run until its result was read, and the next statement
  could not see it. A prepared statement with one row of parameters (or none) does the same; more rows still run
  through `DoPut`. A query still runs only when its ticket is read. The ticket of a result kept so starts with byte
  `0xFF`, which no protobuf message (a query's ticket) starts with.
- **Real clients (phase 233, `tools/flight_acceptance/`):** `run.sh <python> [sf]` builds a TPC-H database and the
  CLI's answers as Parquet, starts the server with TLS and `zstd` compression, and runs `check.py` with the ADBC
  Flight SQL driver (arrow-go, `adbc-driver-flightsql` 1.13.0) and pyarrow.flight (Arrow C++, pyarrow 26.0.1),
  which come from PyPI and so are not part of the tests. At SF 0.1 everything passes: TPC-H Q1–Q22 equal to the CLI's
  answers, `ExecuteSchema`, a bound parameter, `GetInfo`, `GetObjects`, `GetTableSchema`, ingest of 2M rows (one 44
  MB message), session options and `adbc_current_db_schema`, `CloseSession`, and a 24 MB `DoPut` batch from Arrow
  C++. The ADBC driver refuses a message over 16 MiB itself unless given
  `adbc.flight.sql.client_option.with_max_msg_size`, so a client that ingests large batches sets it (up to the
  server's `max_message_mb`).
- **Bulk ingest (phase 205):** `CommandStatementIngest` (ADBC's `adbc_ingest`) creates, appends to or replaces a
  table (temporary if asked) from the Arrow stream of a `DoPut`. Batches are read into typed vectors as they arrive
  (`pintaildb::arrow_chunks`, the types C++ gives Arrow's: a time-zoned timestamp as TIMESTAMPTZ, a dictionary as its
  values) and inserted with the appender's query path, which casts to the table's columns. It is all or nothing:
  in the session's transaction if it names one, else in its own. Nested types are read too (phase 208): a list
  as a LIST, a fixed-size list as an ARRAY, a struct as a STRUCT and a map as a MAP, their children into typed
  child vectors. Phase 216 reads the rest of the layouts C++ reads, as it reads them: a nanosecond time as a TIME_NS,
  a nanosecond timestamp with a time zone as a TIMESTAMP_TZ_NS, a duration as an INTERVAL of micros, a list view as
  a LIST (its offsets and lengths kept), a run-end encoded array as its values, a sparse union as a UNION (a dense
  one is refused, as C++ refuses it) and 32-, 64- and 256-bit decimals of up to 38 digits as a DECIMAL. These apply
  to prepared statements' parameters too.
- **SQL info (phase 218, `src/flight_sql_info.rs`):** `GetSqlInfo` answers what ADBC's `GetInfo` and the Flight SQL
  JDBC driver's `DatabaseMetaData` read. The keywords and the JDBC escape functions (numeric, string, system, date and
  time) the engine has are read from `pintaildb_keywords()` and `pintaildb_functions()` once, at start. The rest is how the
  SQL behaves by default: names fold no case, quoted or not; NULLs sort last both ways (`default_null_order`); `\`
  escapes the name patterns (Arrow's LIKE matches them); full outer joins, every kind of subquery, UNION and UNION
  ALL, GROUP BY of columns not selected; snapshot isolation reported as repeatable read, DDL inside transactions, no
  savepoints; results forward only and read only; no length limits, and `max_connections` as the connection limit.
  Since phase 221 `SqlSupportsConvert` gives, for each JDBC type, those it casts to: each cast between their engine
  types is tried once, at start, on a value, and one the engine answers with "Unimplemented type for cast" (as C++
  does, when it runs the cast) is left out. A test pins those refusals to C++ baseline 2.0.1's 97.
- **Keys and types (phase 207):** `GetPrimaryKeys`, `GetImportedKeys`, `GetExportedKeys` and `GetCrossReference`
  from `pintaildb_constraints()`, one row per key column with its position, the referenced primary or unique key by
  name, and `NO_ACTION` as the update and delete rule (the C++ baseline's foreign keys take no actions). `GetXdbcTypeInfo`
  lists the engine's types as ODBC and JDBC drivers describe them (`SQLGetTypeInfo`, `getTypeInfo`).
- **Not offered:** savepoints, which the engine does not have (C++ baseline has none either).

Simple query (`Q`) and extended query (`Parse` / `Bind` / `Execute`) both map onto Pintail:
- `Q` → `Connection::query` (one or more statements, via `extract_statements`).
- `Parse` → `Connection::prepare`; `Bind` + `Execute` → `Connection::execute` with the bound
  values. Prepared statements are kept per session by name.

## 5. Process and threading model

```
             tokio runtime (network only, few threads)
  ┌────────────────────────────────────────────────────────┐
  │ listener → TLS → auth → Session task (one per client)  │
  └─────────────┬──────────────────────────▲───────────────┘
                │ QueryRequest (channel)   │ DataChunks / errors (bounded channel)
  ┌─────────────▼──────────────────────────┴───────────────┐
  │ worker for this session (blocking thread)              │
  │   owns pintaildb::Connection                             │
  │   runs query → engine uses its own thread pool         │
  └────────────────────────────────────────────────────────┘
```

- **One `Database` per database file**, opened read-write once and shared (`Arc`) by every
  session that uses it. A registry maps database names to open `Database`s.
- **One `Connection` per session.** A `Connection` keeps transaction state and settings, and its
  methods take `&mut self`, so each one is owned by exactly one blocking worker. The tokio task
  never touches it directly; it sends requests over a channel.
- **Engine parallelism stays as it is.** A query uses the engine's own threads (`threads`
  setting). The server sets a server-wide cap so that N concurrent queries × `threads` doesn't
  oversubscribe the machine (see §7).
- **Backpressure:** results flow through a bounded channel. If the client reads slowly, the worker
  waits instead of buffering the whole result in memory.

### Gap: real streaming results

`Connection::stream` returns a `ChunkedResult`, but today it wraps an already materialized
`QueryResult`: the whole result is in memory before the first chunk goes out. For a server
that is the biggest risk (one `SELECT * FROM big_table` uses memory for the whole table).

Needed in `pintaildb-database` / `pintaildb` before production: a streaming result that pulls chunks
from the executor as the client reads them (the C++ baseline's `StreamQueryResult` / `PendingQueryResult`).
Until then: cap result size with a setting, and return an error past it.

## 6. Sessions, auth and tenancy

- **Session state:** the `Connection`, named prepared statements, open portals, current database,
  user, start time, and a cancel handle (§7).
- **Authentication, phase 1:** username + password via SCRAM-SHA-256 (what Postgres uses), with
  users in a config file holding salted hashes, never plain text. Phase 2: tokens (JWT/OIDC) for
  cloud deployments.
- **Token logins (phase 240, `src/oidc.rs`):** with `[oidc]` (`issuer`, `audience`, `jwks_path`, `user_claim`,
  `leeway_secs`), a Flight SQL client logs in with a JWT of its identity provider: in the handshake as `Authorization:
  Bearer <jwt>` in place of Basic credentials, which gives a session token as before; or by sending the JWT as the
  bearer token of every call, as ADBC's and the JDBC driver's token options do, whose first call opens a session for
  it (on the `database` header, or the user's only database). The signature is checked with `ring` against the
  provider's keys, a JWKS document saved as a file; RS256/384/512 and ES256/384 only, so `none` and HMAC tokens are
  refused. Then `iss` must be the issuer, `aud` hold the audience, `exp` be in the future and `nbf` past (each within
  `leeway_secs`), and `user_claim` (`sub` by default) name one of `[[users]]`, whose `databases` still say what it
  may open; such a user may have no password, and then no password logs it in. A token whose key id the file lacks
  makes the server read the file again, at most every 10 s, so a rotated key is taken without a restart. A session
  opened by a JWT ends at the first call after the token expires. Failed token logins are logged and audited with
  why. Since phase 241 the Postgres protocol takes tokens too: a user without a password logs in with cleartext
  password authentication, its password the JWT (inside TLS, which the server requires unless `plaintext`), and the
  token's `user_claim` must name that same user (`psql "user=carol@example.com password=$TOKEN ..."`). Which login a
  connection gets is chosen from the user its startup message names: SCRAM for a user with a password, the token
  for one without. Since phase 248 a Postgres session a token logged in ends, as a Flight one does, at its first
  statement after the token expires (`exp` plus `leeway_secs`): FATAL `28000`, and the connection closes; a
  statement running then runs to its end. Since phase 243 the keys may come from the provider's `jwks_uri`
  (`https://` only) in place of `jwks_path`: a task of the server's fetches them over HTTP/1.1 (hyper over tokio-rustls, checked with Mozilla's
  roots or the CAs of `jwks_ca_path`; 30 s and 1 MiB at most) when it starts serving, every `jwks_refresh_secs`
  (300), and when a token names a key id they lack, no sooner than 10 s after the last fetch. A login with a token of
  a key the server has never waits on the provider; since phase 261 one whose key id the keys lack waits for that
  fetch, 15 s at most, and is checked against the keys it brings, so the first tokens of a provider's new key log in
  (Keycloak signs with a new key as soon as it is made: before 261 they failed for up to 10 s). Such tokens from a
  client guessing count among its failed logins. A fetch that fails keeps the keys fetched last and is logged; until
  the first fetch, token logins wait for it as for a new key. Since phase 247 `databases_claim` names a claim that lists the databases a token's user may open (a JSON
  array of names, or one string of names apart by spaces or commas): with it, a token logs in a user `[[users]]`
  lacks, over Postgres and Flight, to those databases only. `"*"` and names that are not a database's are not taken
  from a token. A user `[[users]]` has keeps its own `databases`, whatever its token lists, and without the claim a
  token logs in no user the configuration lacks. A Flight session of a JWT is the token's and its `database`
  header's (phase 252): the same token sent with another database opens a session of that one, if the user may
  open it.
- **`OAUTHBEARER` (phase 265):** with `[oidc] postgres_auth = "oauthbearer"` (the default is `"password"`), a
  Postgres user without a password logs in with SASL `OAUTHBEARER` (RFC 7628), as PostgreSQL 18's `oauth` method,
  in place of its token as a cleartext password: `psql "host=... user=carol oauth_issuer=<issuer>
  oauth_client_id=<client>"`. A client without a token sends an empty one first, and is told the issuer's discovery
  document (`<issuer>/.well-known/openid-configuration`) and the `scope` to ask for (`[oidc] scope`, `openid` by
  default); libpq 18 then runs the provider's device flow (it shows a URL and a code to enter there), gets a token,
  and connects again with it. That first round is logged at debug level and is no failed login, nor audited; the
  token is then checked as one sent as a password is (signature, issuer, audience, expiry, the user and its
  databases, `databases_claim`), and the session ends with it in the same way. pgwire runs the SASL exchange
  (`pgwire::api::auth::sasl::oauth`); the server gives it the check, `BearerTokens`. The setting is for all token
  users: a client that can't do `OAUTHBEARER` (most drivers other than libpq 18 can't) needs `"password"`.
- **Reloading users (phase 255):** on SIGHUP the server reads its configuration file again and takes its
  `[[users]]` (`Server::reload_users`), so users, passwords and the databases each may open change without a
  restart. Logins from then on check the new list. A session whose user is gone, or may no longer open its
  database, ends at its next statement or call: Postgres FATAL `28000` (the connection closes), Flight
  `UNAUTHENTICATED`, both saying the server's users changed. Other sessions go on, even when their user's password
  changed. A user logged in by a token's `databases_claim` and still not in `[[users]]` keeps its session (its
  token's expiry ends it). A file that doesn't load, has no users, or has a user without a password while the server
  started without `[oidc]`, is refused and logged, and the server keeps its users; the log line of a reload names
  the users added, removed and changed. The rest of the file is not taken: it needs a restart.
- **Failed logins (phase 259, `src/lockout.rs`):** a client address with `[limits] max_failed_logins` (20) failed
  logins within `failed_login_window_secs` (60), over both protocols together, has its logins refused until the
  oldest of them leaves the window: Postgres FATAL `28000` at its startup message, before any password is checked;
  Flight `RESOURCE_EXHAUSTED` (not `UNAVAILABLE`, which gRPC clients retry at once). A wrong password, an unknown
  user, a token refused and a database the user may not open each count; a login that succeeds does not clear
  them. Refusals are logged, audited (`refused`, "too many failed logins") and counted in
  `pintaildb_connections_refused_total{reason="failed_logins"}`. The count is per IP address, so clients behind one NAT or
  proxy share it; 0 turns it off. The server keeps the failures of at most 100,000 addresses.
- **TLS:** `rustls`, required by default; plain TCP only with an explicit flag for local use.
- **Tenancy:** one database file per tenant, picked by the `database` field of the Postgres
  startup message, under one data directory. A user is allowed only the databases the config lists.
- **Sandboxing:** a remote client must not read the server's files. For every session, set
  `enable_external_access = false`, or restrict paths with the existing `FileAccess` /
  `allowed_paths` / `allowed_directories` settings, and lock the configuration
  (`lock_configuration = true`) so the client can't undo it with `SET`. Also block `ATTACH` of
  arbitrary paths and `INSTALL` / `LOAD`. Check each of these against the Pintail code before
  relying on it.

## 7. Resource limits and cancellation

- **Timeout:** the engine already has `max_execution_time` (a deadline set with
  `pintaildb_common::interrupt::with_deadline`, checked by `interrupt::check()`). The server sets a
  default per user or tenant.
- **Cancel:** missing in the engine. `interrupt` holds only a deadline per thread; nothing can stop
  a running query from outside. Add a cancel flag (an `Arc<AtomicBool>` checked next to the deadline
  in `interrupt::check()`) to `pintaildb-common`, plus a `Connection::interrupt_handle()` that the server
  keeps per session. The Postgres `CancelRequest` (sent on a new connection with the session's key)
  and Flight's cancel both set it.
  Since phase 494 the handle is not the session's but one per run (`src/runs.rs`): a query from when the server takes
  it, or a backup. Its statements run under that handle (`Connection::with_interrupt`). A statement outside a
  transaction clears the connection's own handle as it starts, so a cancel or a shutdown that came after the server
  took a query and before it started was lost, and the query ran to its end.
- **Memory:** `memory_limit` is per database in the engine. The server sets it per database file
  and keeps the sum below the machine's RAM. Spilling goes to a per-database temp directory.
  **Gap (found 2026-12-03, phase 188):** the engine accepts `memory_limit` but tracks nothing
  against it: `pintaildb_memory()` and `pragma_database_size()` report 0 bytes in use (and the limit
  as `Unlimited`), and a query's memory is the same at 100 MB and 4 GB. C++ baseline tracks its hash
  tables and buffers in the buffer manager and keeps to the limit (TPC-H Q9 at SF1 peaks at 117 MiB
  with `memory_limit = '100MB'`, 167 MiB at 4 GB). See §10 item 6.
- **Concurrency:** a server-wide limit on running queries (a semaphore). Further queries wait in a
  queue with a timeout, so a burst of queries doesn't start 200 × `threads` workers.
- **Max result size:** until streaming lands (§5).
- **Storage quota (phase 244):** `max_database_size` in `[tenants.<database>]` (sizes as `memory_limit`'s: `KB`,
  `MB`, `GB` are powers of 1000, `KiB`, `MiB`, `GiB` of 1024; it needs `data_dir`) caps the database's file plus its
  WAL. The server measures each such database every 2 s (`pragma_database_size()` used blocks times the block size,
  plus the WAL file). While it is past its quota, statements that could grow it (`INSERT`, `UPDATE`, `CREATE`,
  `ALTER`, `COPY`, `MERGE`, ...) are refused before they run: Postgres `53100` (`disk_full`), Flight
  `RESOURCE_EXHAUSTED`, both naming `max_database_size`. Reads, `DELETE`, `DROP` and `CHECKPOINT` still run, so a
  tenant can make room; once a measure finds it under its quota again, it takes writes again. The check is soft: a
  statement that started under the quota may take it past, by as much as that statement writes.
- **Tenant quotas (phase 238):** `[tenants.<database>]` gives one database its own `max_connections`,
  `max_running_queries`, `statement_timeout_ms`, `memory_limit` and `threads`; what it leaves out is `[limits]`'s.
  The server-wide `max_connections` and `max_running_queries` hold as well, so a tenant's quota is a share of them,
  and a database at its quota leaves the rest to the others. A session past its database's `max_connections` is
  refused when it connects (Postgres `53300`, naming the database; Flight `RESOURCE_EXHAUSTED`), counted in
  `pintaildb_connections_refused_total` and the audit log. A query waits first for its database's turn, then for the
  server's, so one waiting on its quota holds none of the server's turns; past `queue_timeout_ms` it fails with
  `53000`, naming the quota. The timeout, memory and threads become the database's settings when it opens, locked
  as `[limits]`'s are. A Postgres session takes its database's place at its startup message, before its password is
  checked, as it takes the server's.

## 8. Operations

- **Config:** one TOML file: listen addresses, TLS cert and key, data directory, users, per-tenant
  limits. Command-line flags override it.
- **Shutdown:** on SIGTERM, stop accepting connections, wait up to a grace period, cancel what is
  left, then `CHECKPOINT` each database and close it.
- **Health:** HTTP `/healthz` (process up) and `/readyz` (databases open).
- **Metrics:** Prometheus `/metrics`: sessions, running and queued queries, query latency, bytes
  sent, memory used, spill bytes. Per open database, `pintaildb_memory_used_bytes`,
  `pintaildb_memory_limit_bytes` and `pintaildb_temporary_storage_bytes` come from `pintaildb_memory()`
  and `current_setting('memory_limit')`, read on a blocking thread at each scrape; a scrape that
  waits more than 5 s for them answers without them. Used memory reads what the buffer pool
  accounts for, which is not yet the table data (§10 item 6).
- **Logs:** structured (`tracing`) on stderr, as text or JSON lines (`[log] format`, `level`).
  One line per statement (target `pintaildb_server::statement`) with session, user, database,
  command tag, rows, duration and outcome, and the SQLSTATE when it failed; never the SQL text,
  the parameter values or the error message (they can hold personal data). Sessions log when
  they open and close; failed logins and refused clients log as warnings.
- **Audit log (phase 236, `src/audit.rs`):** `[audit]` with `path` and `statements` (`all` by default, `changes`, or
  `none`) writes a file of JSON lines apart from the log: a `login` line per login over either protocol (`ok`,
  `failed` with the reason, or `refused` for a client without TLS or past `max_connections`), a `statement` line per
  statement with its SQL text as it ran (after the Postgres translations; a simple query's statements one by one),
  its command, rows, duration, outcome and SQLSTATE, and a `session closed` line with its statement count. Each line
  has the time (UTC, milliseconds), protocol, session, user, database and client address. Parameter values are never
  written; `changes` leaves out statements that only read (`SELECT`, `VALUES`, `FROM`, `TABLE`, `SHOW`, `DESCRIBE`,
  `SUMMARIZE`, `EXPLAIN`, by their first word; `WITH` is kept, since it can start a write). The file is created
  readable by its owner only (0600) and opened to append, each line in one write, so sessions' lines never mix and
  the file can be rotated by copying and truncating it, or (since phase 260) by renaming it and sending SIGHUP, which
  opens a new file at its path (lines go to the renamed one until then; a file that can't be opened is logged and
  lines go on to the old one), as logrotate's `create` does with a `postrotate` of `kill -HUP`. A line is written as its statement ends, so a statement the
  process dies in has none; a line that can't be written is logged as an error and the statement is not refused.
  Flight's internal metadata queries (`GetTables` and the like) are not statements and have no lines. A Postgres
  login's line comes when its password is checked, before its first statement opens the database. Since phase 256 a
  `session closed` line says why in `ended`: `client` (the client closed its connection, or sent `CloseSession`),
  `idle` (a Flight session past `session_idle_secs`), `token expired`, `access revoked` (a reload of `[[users]]`
  took the user, or its database, away) or `shutdown`; and each reload of `[[users]]` has a `users reloaded` line:
  `outcome` `ok` with `users` (how many) and the names `added`, `removed` and `changed` (JSON arrays), or `failed`
  with its `reason`.
- **Packaging:** a Docker image with the binary only; the data directory is a mounted volume.
- **Backups:** `[backup]` with `dir`, `interval_minutes` (60) and `keep` (24). Each round, every
  `<data_dir>/<name>.db` whose file or WAL changed since its last backup is copied to
  `<dir>/<name>/<name>-<UTC start time>.db` by `ATTACH` + `COPY FROM DATABASE` on a connection of
  the server's own: one statement, so a consistent snapshot while clients keep writing, and a file
  that opens as it is. It is written as `.partial` and renamed when whole; the oldest beyond `keep`
  are removed. With `enable_external_access` off only that connection may reach the file
  (`pintaildb::Connection::allow_path`, which SQL cannot call), but while the copy runs the
  database's own clients see it attached as `pintaildb_backup`. A round takes one query slot,
  shutdown interrupts it, and `pintaildb_backups_total{outcome}` counts the backups. `dir` must be
  outside `data_dir`, or a backup could be opened as a database.

## 9. Leaving room for later levels

- **Object storage (Level 2):** done, phases 269–319, as `OBJECT_STORAGE_DESIGN.md` designed it: the engine reads
  and writes through a `FileSystem` trait (`pintaildb-common/src/file_system/`) with local, HTTP(S) and S3 file
  systems, and the server serves remote databases read-only: `[[databases]]` with a remote `path`, `[s3]` with its
  keys in a credentials file or the environment, `[limits] allow_remote_paths`, and the remote bytes and requests
  of each database in `/metrics` (§4.4 and phase 4g there).
- **Stateless compute:** a database registry that can open a database from a remote path, so a
  server can start anywhere.
- **Distributed queries:** not planned. Nothing in this design blocks a coordinator built on top
  later.

## 10. Engine changes this needs (outside the server crate)

Each one goes on its own branch and is useful without the server:

1. **Cancel flag** in `pintaildb_common::interrupt` + `Connection::interrupt_handle()`.
2. **Streaming query result** in `pintaildb-database` / `pintaildb` (pull chunks as the client reads).
3. **Check sandbox settings** (`enable_external_access`, `allowed_paths`, `lock_configuration`)
   and finish what is missing.
4. **Check the `pg_catalog` / `information_schema` coverage** that BI tools need.
5. Later: the **`FileSystem` trait** (§9).
6. **Memory accounting:** track query memory (hash tables, aggregate states, sort runs, cached
   blocks) in the buffer manager as C++ does, so `memory_limit` holds, `pintaildb_memory()` and
   `pragma_database_size()` report it, and queries spill or fail with an out-of-memory error at the
   limit. Phase 1's memory criterion depends on it.

## 11. Phases

| Phase | Delivers |
|---|---|
| 0 | Engine items 1 and 2 from §10 |
| 1 | `pintaildb-server`: Postgres protocol (simple + extended query), SCRAM auth, TLS, one database per tenant, limits, cancel, health and metrics, Docker image |
| 2 | Arrow Flight SQL endpoint (started: typed Arrow export in 199, queries and updates in 200, prepared statements and metadata in 202, transactions and cancel in 204, bulk ingest in 205, keys and type info in 207, nested types in ingest in 208, every ingest type as a parameter in 210, nested result types from typed vectors in 212, C++'s Arrow types for the rest in 213, the rest of C++'s Arrow layouts read in 216, text-only result types cast a column at a time in 217, the SQL in `GetSqlInfo` in 218, its casts in 221, `GetSchema` and `PollFlightInfo` in 223, session options in 225, large client messages in 226, calls given up interrupted in 228, compressed results and batches in 229, TPC-H from 8 sessions checked in 230, real ADBC and pyarrow clients checked and statements without query rows run at `GetFlightInfo` in 233) |
| 3 | Token auth (OIDC), audit log, per-tenant quotas (started: audit log in 236, quotas per database in 238, JWT logins over Flight SQL in 240 and over Postgres in 241, keys from `jwks_uri` in 243, storage quota in 244, databases from a token claim in 247, Postgres token sessions end with their token in 248, a Flight JWT session per database in 252, users reloaded on SIGHUP in 255, why sessions ended and user reloads in the audit log in 256, failed logins limited per address in 259, the audit file reopened on SIGHUP in 260, checked against Keycloak in 261, Postgres `OAUTHBEARER` logins in 265) |
| 4 | Object storage (designed in `OBJECT_STORAGE_DESIGN.md`, phase 268; nothing built yet) |

**Done for phase 1:** `psql` connects over TLS, runs TPC-H Q1–Q22 on a server database and gets
the same results as the CLI; Ctrl-C cancels a long query; 50 concurrent clients run without
going over the memory limit; `cargo clippy --workspace --all-targets -- -D warnings` passes.

**Phase 1 status (2026-12-03, phases 188–198).** Everything in the phase 1 row is built (phases 167–185).
`tools/server_acceptance/run.sh` checks the criteria above on a TPC-H SF1 file, with release builds:

| Criterion | Result |
|---|---|
| psql over TLS runs Q1–Q22 like the CLI | Passes: TLS 1.3 with `sslmode=verify-full`; all 22 results byte-for-byte the CLI's. A client without TLS is refused. |
| Ctrl-C cancels a long query | Passes: psql sends the cancel and the query ends at once; the session goes on. |
| 50 concurrent clients within the memory limit | Not yet. 50 clients over TLS get the right results in about 5 s, but the server holds about 0.9–1.1 GiB at its peak whether `memory_limit` is 500 MB or 4 GB, because the engine does not enforce the limit (§7, §10 item 6). |
| clippy | Passes. |
| Docker image | Passes: the image builds (`--build-arg JOBS=2` caps the compile jobs), turns healthy, takes psql over TLS, stops on `docker stop` in under a second after a checkpoint, and keeps its data in the volume across a restart. It is 159 MB (phase 198): the binary is 58 MB with function names but no line tables (`--build-arg DEBUG=line-tables-only` keeps them, for 403 MB). With `[backup]` on and a volume at `/var/backups/pintaildb`, it writes a backup each round, and copying one over `sales.db` while the container is stopped restores it. |

Phase 1 is done once the engine enforces `memory_limit` and the third check passes.

**Done for phase 2:** a Flight SQL client logs in over TLS, runs TPC-H Q1–Q22 and gets the engine's own Arrow
results; several sessions do so at once; it prepares and binds, ingests, runs transactions and cancels; ADBC's
metadata calls (`GetSqlInfo`, catalogs, schemas, tables, keys, type info) answer; clippy passes.

**Phase 2 status (2026-12-04, phases 199–233).** Everything in the phase 2 row is built. `tests/flight_sql.rs`
checks it with arrow-flight's own client, and `tools/flight_acceptance/` with real ADBC and pyarrow clients:

| Criterion | Result |
|---|---|
| TPC-H Q1–Q22 like the engine | Passes (phase 230): 8 sessions at once each run all 22 at SF 0.01, and every result is the engine's in-process Arrow batch, schema and values. TLS is checked by its own test. |
| Prepared statements, ingest, transactions, cancel | Pass: each has its tests (phases 202–210, 228). |
| ADBC's metadata calls | Pass (phases 202, 207, 218, 221). |
| clippy | Passes. |
| A real ADBC or pyarrow client | Passes (phase 233, `tools/flight_acceptance/run.sh`, SF 0.1, TLS, zstd): TPC-H Q1–Q22 through the ADBC driver equal the CLI's answers; metadata, parameters, ingest, session options and `CloseSession` work; a 24 MB batch from pyarrow is ingested. It found that ADBC's DDL did not run until its result was read, fixed in 233. Not part of `cargo test`: the clients come from PyPI. |

**Done for phase 3:** a client logs in with a token of an OIDC provider over both protocols, the keys fetched from
the provider and rotated, and its session ends with its token; users, passwords and the databases each may open
change without a restart, and a user's access taken away ends its sessions; the audit log has every login (failed
and refused ones too), statement, session end and change of users, and can be rotated; each database can have its
own quotas of sessions, running queries, time, memory, threads and storage; repeated failed logins are refused for
a while; clippy passes.

**Phase 3 status (2026-12-05, phases 236–261).** Everything in the phase 3 row is built, and each criterion has its
tests in `tests/postgres_clients.rs` and `tests/flight_sql.rs` (and the unit tests of `src/oidc.rs`,
`src/lockout.rs`):

| Criterion | Result |
|---|---|
| Token logins over both protocols, keys fetched and rotated, sessions end with their token | Passes against a provider of the tests' own (ES256 tokens they sign, its JWKS served over HTTPS by the test; phases 240, 241, 243, 247, 248, 252), and against Keycloak 25.0.5 (phase 261, `tools/oidc_acceptance/run.sh`, Docker, over HTTPS): RS256 tokens of a password grant log in over psql 18 and Flight SQL, a listed user and one by `databases_claim`; another user's token and a changed signature are refused; the first token of a key Keycloak made after the server's fetch logs in; a psql session ends when its 15 s token expires; the audit log has it all. With `postgres_auth = "oauthbearer"` (phase 265), psql 18 logs in with only `oauth_issuer` and `oauth_client_id`: libpq runs Keycloak's device flow, whose code the script enters and approves in Keycloak's pages with curl, and the discovery round counts as no failed login. It found that a new key's tokens failed until the next fetch, fixed in 261. Not part of `cargo test`: it needs Docker and the Keycloak image. |
| Users changed without a restart, access taken away ends sessions | Passes (phase 255): reload with `Server::reload_users` and SIGHUP to the binary; sessions end at their next statement or call. |
| Audit log | Passes (phases 236, 256, 260): logins, statements with their SQL, session ends with why, user reloads; rotated by copying or by renaming and SIGHUP; the file is 0600. |
| Per-database quotas | Pass (phases 238, 244): sessions, running queries, statement time, threads and storage are held. `memory_limit` is set per database, but the engine does not yet keep to it (§7, §10 item 6). |
| Failed logins refused for a while | Passes (phase 259), over both protocols, counted per address. |
| clippy | Passes. |

Phase 3 is done; only the memory quota waits for the engine's memory accounting.

## 12. Open questions

1. Postgres protocol first, or Flight SQL first if the first users are data tools, not BI tools?
2. One process for all tenants, or one process (container) per tenant? The second is simpler to
   isolate and to limit, the first uses the machine better.
3. Can a read-only replica be served from the same file by another process (`read_only = true`),
   for scaling reads on one machine?
4. Name of the binary: `pintaildb-server` or `pintaild`?
