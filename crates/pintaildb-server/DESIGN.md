# pintaildb-server: design

For people working on the crate. To use it, see [`README.md`](README.md).

`pintaildb-server` runs PintailDB as a network service: one process serves its databases to many clients over the
Postgres wire protocol (`psql`, Postgres drivers, BI tools) and, when configured, over Arrow Flight SQL (ADBC,
pyarrow, Polars). It adds TLS, password and token logins, per-database quotas, query cancel, health checks,
Prometheus metrics, an audit log and scheduled backups. It is a library plus the `pintaildb-server` binary. It uses
the engine only through the public API of `pintaildb`; the protocols come from `pgwire` and `arrow-flight` on tokio.
No other crate depends on it. The design notes are in `docs/PINTAILDB_SERVER_DESIGN.md`.

## How a client is served

```
Postgres client ──► TCP listener ──► pgwire ─┐            Flight SQL client ──► tonic (gRPC) ─┐
                                             ▼                                                ▼
                    TLS required unless `plaintext = true`; failed-login lockout by address
                    max_connections (server, then the database's [tenants] quota)
                    login: SCRAM-SHA-256 password, or an [oidc] JWT
                                             │
                                             ▼
                    a session: one pintaildb::Connection to the database it named
                    (database opened on first use, shared by all its sessions)
                                             │  each statement: wait for a query permit
                                             │  (max_running_queries, queue_timeout_ms),
                                             ▼  storage quota check, then spawn_blocking
                    pintail engine ──► rows streamed back as the query makes them
                                       (Postgres DataRows / Arrow record batches)

HTTP listener ([http]): GET /healthz, /readyz, /metrics only; it runs no SQL.
Notebook listener ([notebook]): the notebook in the browser, a login per user, a kernel (a connection) per user and
database (pintaildb_notebook::shared, asking src/notebook.rs who may log in).
```

## Design

**The network is async and the engine is not.** Listeners, logins and protocol messages run on tokio; every call
into the engine (opening a database, connecting, running a statement) goes to a blocking thread through
`spawn_blocking`. A query's chunks pass from that thread to the client's task through a small bounded channel
(`Connection::query_stream`), so a large result is never all in memory and a slow client slows the query instead
of filling memory. When the client stops reading, the next send fails and the query ends with an interrupt.

**A session is one connection, made when it is first needed.** Each Postgres socket gets its own `Session`; its
`Connection` is made at the first statement, after login has checked that the user may open the database it asked
for (as in Postgres, the user's name when it names none). Every session of a database shares one `Database`, opened
the first time any session needs it: a `[[databases]]` entry (a local file or a remote one read with the server's
`[s3]` settings), else `<data_dir>/<name>.db`, else an in-memory database. Opening it sets the database's limits as
global settings (`max_execution_time`, `memory_limit`, `threads`) and, unless `external_access = true`, turns
external access off, allows only the settings clients may change, and locks the configuration. Always, it calls
`Database::refuse_client_credentials`: no statement over any protocol can give credentials for remote files, nor use
those of the server's machine. The folders of `[[remote_files]]` are the exception, which `Database::grant_remote_files`
lets its statements read with the server's keys. A new statement on a
session closes the result still streaming on it, as one connection can hold only one.

**Every query waits for a permit.** `limits.max_running_queries` is a semaphore over the whole server; a database
with a `[tenants]` quota has its own, taken first, so a database at its quota holds none of the server's permits
while it waits. A query that waits longer than `queue_timeout_ms` fails with SQLSTATE `53000`. Sessions are counted
the same way: past `max_connections` (the server's or the database's) a client is refused with `53300`. A permit is
held until the query's last row has been sent, so a streaming result counts as running.

**Postgres clients get what they expect, without changing the engine.** Each session starts by creating TEMP
macros for the `pg_catalog` functions and tables that `psql`'s `\d` commands, drivers and BI tools query and the
engine lacks (`compat::setup`). Each statement passes through `compat::translate`, which works on tokens: it points
those names at the macros, drops syntax the engine doesn't parse (`COLLATE pg_catalog.default`, `OPERATOR(...)`),
and answers `SET` and `SHOW` of Postgres-only settings itself. Values go on the wire as their Postgres types, in text
or binary, read from the typed vectors (`encode.rs`, `pgtypes.rs`); types Postgres doesn't have go as text. The
server reports version `16.0` followed by `(PintailDB <version>)`. In the extended protocol a statement is prepared
on the session's connection; one that can't be prepared (several statements, say) runs as a simple query.

**Logins are checked before a session exists, and again later.** Passwords are stored as SCRAM-SHA-256 salt and
salted password (`pintaildb-server hash-password` makes them), and with TLS the exchange is bound to the TLS session
(SCRAM-SHA-256-PLUS). A user without a password logs in with a JWT from an `[oidc]` provider: sent as the password
inside TLS, or with `postgres_auth = "oauthbearer"` through the `OAUTHBEARER` SASL method. The token's asymmetric
signature, issuer, audience and expiry are checked against the provider's keys, and with `databases_claim` a token can
log in a user the configuration doesn't list. Failed logins from one address, over both protocols, lock it out for
a while (`lockout.rs`). SIGHUP reloads `[[users]]` from the configuration file; a session whose user is gone, or may
no longer open its database, ends at its next statement, and so does one whose token has expired.

**Flight SQL sessions are logins, not sockets.** A Flight client logs in with the handshake (HTTP Basic credentials
of a `[[users]]` entry, the database in a `database` header) and gets a bearer token that names its session: one
connection, one of `max_connections`, closed after `flight.session_idle_secs` unused. A JWT can stand in for the
session token. `GetFlightInfo` prepares a query and `DoGet` runs it when its ticket is read, streaming
Arrow record batches converted from the engine's vectors with no row format between. The service also takes updates,
prepared statements with parameters, a session transaction, cancel, bulk ingest through `DoPut` (all or nothing) and
the catalog calls ADBC and BI tools make. Queries take permits, and are counted, logged and audited, as Postgres ones
are.

**A database can be held to a size.** `[tenants.<database>] max_database_size` starts a task that measures the
database's used blocks and WAL on a schedule. While it is at the quota, statements that could grow it (`INSERT`,
`UPDATE`, `CREATE`, `COPY`, `ALTER`, `MERGE`, an ingest) are refused with `53100` and those that read or free space
still run. The check is between measures, so a database can go somewhat past it.

**Operations need no SQL.** The HTTP listener answers three GETs with no HTTP library: `/healthz` (the process
answers), `/readyz` (it takes clients) and `/metrics` (Prometheus counters of sessions, queries, outcomes, durations,
rows and bytes, and each open database's memory). The `healthcheck` subcommand asks `/readyz`, for container health
checks. The audit log is a JSON-lines file, readable by its owner only, of logins, refusals, session ends and each
statement's SQL and outcome, never parameter values; SIGHUP reopens it for rotation. Backups run on a schedule:
each changed database of `data_dir` is copied with `COPY FROM DATABASE` into a timestamped file, written as
`.partial` and renamed when whole, keeping the newest `keep`.

**Shutdown ends work before it closes files.** On a stop signal the server stops taking clients, waits up to
`shutdown_grace_ms` for sessions to end, then interrupts the queries left and any running backup, waits up to ten
seconds for them to stop, runs `CHECKPOINT` on every writable file database, and closes them.

## Where to add things

| To add | Start in |
|---|---|
| a `pg_catalog` function or table clients query | a TEMP macro in `SETUP` and, if the name must be rewritten, `translate` in `src/compat.rs`; the queries clients send are collected in `tests/catalog_queries.sql` |
| a Postgres setting clients `SET` or `SHOW` | `Settings` and `translate` in `src/compat.rs` |
| a type on the Postgres wire | `pg_type` and the row encoding in `src/encode.rs`, its formats in `src/pgtypes.rs` |
| a Flight SQL call | the `FlightSqlService` impl in `src/flight.rs`; calls that layer doesn't route go in `src/flight_service.rs` |
| a configuration setting | `Config` and `Config::check` in `src/config.rs`, and a commented line in `pintaildb-server.example.toml` |
| a limit a client may change with `SET` | `SESSION_SETTINGS` in `src/lib.rs` |
| a metric | `Metrics` in `src/metrics.rs` |
| an operations endpoint | `answer` in `src/http.rs` |

## Files

The sources, the configuration examples and the tests.

### Binary and server core

| File | What it does |
|---|---|
| `src/main.rs` | The `pintaildb-server` binary: `serve` loads the configuration, starts the listeners and handles SIGHUP (reload users, reopen the audit log) and shutdown signals; also the `worker`, `healthcheck` and `hash-password` commands. |
| `src/lib.rs` | `Server`: opens the databases, accepts Postgres clients (`serve`), checks logins, keeps the sessions, answers readiness and metrics (`readiness`, `render_metrics`), reloads users (`reload_users`) and shuts down gracefully (`shutdown`); `hash_password` makes a SCRAM salted password. |
| `src/config.rs` | `Config`: the TOML configuration (listen address, `data_dir`, `[[databases]]`, `[[users]]`, `[tls]`, `[cluster]`, `[http]`, `[flight]`, `[backup]`, `[audit]`, `[oidc]`, `[log]`, `[limits]`, S3 settings and per-database tenants). |
| `src/session.rs` | `Session`: one Postgres client's connection, the simple and extended query protocols on it (`Parser`, `Statement`), and statement logging. |
| `src/runs.rs` | `Runs`: the queries taken and the backup being written, each with an interrupt handle of its own, which cancel requests (`cancel`) and shutdown (`stop`) interrupt. |
| `src/compat.rs` | What Postgres clients query that the engine lacks: `setup` makes per-session TEMP macros for `pg_catalog` functions and tables, and `translate` rewrites statements and handles `SET` / `SHOW` of client settings. |
| `src/encode.rs` | Types, rows and errors on the Postgres wire: `pg_type`, `fields`, `rows` (from typed vectors), `parameters`, and `error` with its SQLSTATE (`sqlstate`). |
| `src/pgtypes.rs` | Values in Postgres text and binary formats: dates, times, timestamps, intervals, numerics and UUIDs (`Cell`, `numeric_text`). |
| `src/tls.rs` | `load`: the rustls acceptors of the Postgres and notebook listeners, from the `[tls]` certificate chain and key. |

### Logins and limits

| File | What it does |
|---|---|
| `src/oidc.rs` | Token logins (`[oidc]`): `Verifier` checks a JWT's asymmetric signature against the provider's JWKS, its issuer, audience and expiry, and takes the user name from a claim. |
| `src/lockout.rs` | `Lockout`: refuses logins from a client address after too many failures in a time window, over both protocols. |
| `src/quota.rs` | `Quota`: measures each database's size on a schedule (`measure_forever`) and refuses statements that could grow it past `max_database_size` with SQLSTATE `53100`. |

### Arrow Flight SQL

| File | What it does |
|---|---|
| `src/flight.rs` | The Flight SQL service (`[flight]`): handshake login with a bearer token, `FlightSession`s with idle timeout, queries and prepared statements streamed as Arrow record batches, catalog commands and ingest; `serve` runs it. |
| `src/flight_service.rs` | `Service`: wraps the Flight SQL service to answer `GetSchema` and `PollFlightInfo` as well. |
| `src/flight_session_options.rs` | The session actions `SetSessionOptions`, `GetSessionOptions` (current catalog and schema) and `CloseSession`, with their protobuf messages. |
| `src/flight_catalog.rs` | Key and type metadata: `primary_keys`, `foreign_keys` (`GetImportedKeys`, `GetExportedKeys`, `GetCrossReference`) and `xdbc_type_info`. |
| `src/flight_sql_info.rs` | `sql_info`: what `GetSqlInfo` answers about the server and its SQL, with keywords and functions read from the engine. |

### Operations

| File | What it does |
|---|---|
| `src/notebook.rs` | The notebook (`[notebook]`): `Users`, the server's `[[users]]` as `pintaildb_notebook::shared::Directory` (password logins against the SCRAM salted passwords, with lockout and audit; the databases a user may open, opened as the server shares them), and `serve`. |
| `src/http.rs` | The operations listener (`[http]`): `GET /healthz`, `GET /readyz` and `GET /metrics`. |
| `src/metrics.rs` | `Metrics`: counters of sessions, queries and their outcomes and durations, rows and bytes, rendered for Prometheus. |
| `src/audit.rs` | `AuditLog` (`[audit]`): a JSON-lines file of logins, refusals, session ends and each statement's SQL and outcome, reopened on SIGHUP. |
| `src/backup.rs` | Scheduled backups (`[backup]`): `run_backups` copies each changed database with `COPY FROM DATABASE` into a timestamped file and keeps the newest `keep`. |

### Configuration examples

| File | What it does |
|---|---|
| `pintaildb-server.example.toml` | A commented example configuration: listen address, data folder, TLS, limits, the HTTP and Flight listeners, logging and users, with backups, the audit log, token logins and remote databases as commented-out sections. |
| `docker/pintaildb-server.toml` | The configuration of the container image, listening on every address with databases in `/var/lib/pintaildb`. |
| `docker/default.toml` | The configuration the image runs with when none is mounted, to which `docker/pintaildb-server.sh` adds the user `pintaildb`. |
| `docker/pintaildb-server.sh` | The image's entry point: makes the default configuration where none is mounted, and picks the build for the processor. |
| `docker/README.md` | How to build and run the container image. |
| `docker/DOCKERHUB.md` | The image's page on Docker Hub: what it is and how to run it. |
| `docker/publish-page.sh` | Puts that page and the short description on Docker Hub; `--check` only checks them against its limits. |

### Tests

| File | What it does |
|---|---|
| `tests/postgres_clients.rs` | A real Postgres driver (`tokio-postgres`) against an in-process server: login, the simple and extended query protocols, streamed results, cancel requests, the file sandbox, TLS and the limits. |
| `tests/catalog_queries.sql` | The catalog queries `psql`, pgjdbc, SQLAlchemy and DBeaver send, one block each, which the Postgres tests run. |
| `tests/flight_sql.rs` | A real Flight SQL client (`FlightSqlServiceClient`) against an in-process server: login, updates, streamed queries, errors, sessions, TLS and the metrics. |
| `tests/real_provider.rs` | Flight SQL logins with tokens of a real OIDC provider (Keycloak), against a server `tools/oidc_acceptance/run.sh` started; ignored by a plain `cargo test`. |
| `tests/tls/` | Test-only CA, certificate and key for `localhost`, used by the TLS tests. |
