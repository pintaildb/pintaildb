# pintaildb-database: design

For people working on the crate. To use it, see [`README.md`](README.md).

The client layer of PintailDB. It owns database instances and their connections, and runs SQL text on them
statement by statement: it parses the text, decides which database and which transaction each statement runs in,
hands it to the engine to bind, plan and execute, and gives back the result. Around that it keeps the settings,
transactions, ATTACH, secrets, prepared statements, EXPLAIN output, triggers, `EXPORT` / `IMPORT DATABASE`,
logging and profiling. It uses `pintaildb-common`, `pintaildb-parser`, `pintaildb-core`, `pintaildb-tpch` and
`pintaildb-tpcds`, `pintaildb-ext-host` (for `LOAD` of `.pintaildb_extension` files and the linked-in SDK extensions), plus the extension crates behind cargo features (`httpfs`, `excel`, `aws`, `azure`, `encodings`,
`inet`, `avro`, all on by default). The public `pintaildb` crate is built on it, and nothing else uses it directly.

## How a statement runs

```
DatabaseInstance        catalog, global settings, buffer pool, file and log, secrets, attached databases
  │  ClientContext::new         one per connection: session settings, transaction, prepared statements
  ▼
ClientContext::query(sql)
  │  pintaildb_parser             the text becomes statements, run one after the other
  │  run_statement              route to the database it names, join or start a transaction, take the lock
  │  pintaildb-core               bind ─► optimize ─► physical plan ─► run on the worker threads
  ▼
MaterializedQueryResult  (ResultCollection)      or      query_stream: chunks while a SELECT runs
```

The result of a call is that of its last statement. An error comes back with the line it is at, or as JSON
when `errors_as_json` is set; a panic while a statement runs becomes an error of that statement.

## Design

**A connection has one home database, and everything else is attached to it.** A `DatabaseInstance` holds a
catalog, its global settings, the `BufferPool` that `memory_limit` bounds, its file and write-ahead log if it has
one, its secrets, its file systems, the functions clients registered and its replacement scans. `ATTACH` opens
another `DatabaseInstance` that shares the settings and the buffer pool of the home database and goes into its
`attached` map under its lower-case name. A `ClientContext` keeps `home` (what it was made to) and `db` (the
database the current statement runs in): a statement that names another database is rewritten without that name
and run there (`route_to_database`), and `USE` changes which one is the default. Each database keeps its own
catalog, file and log; `DETACH` takes one out of the map, and it is checkpointed and closed once nothing holds it
any more. Databases attached with `HIDDEN` are left out of the listings but can still be named.

**Settings live in two places, and the session's value wins.** Every setting has a definition with a type, a
default and a scope (`GlobalOnly`, `LocalOnly`, `GlobalDefault`, `LocalDefault`). The definitions are generated
into `settings_table.rs` by `tools/generate_settings.py`. Values are kept in two `SettingValues`: the database's,
shared with what is attached to it, and the connection's. A lookup takes the session value, then the global one,
then the default, and the scope decides where a `SET` without `GLOBAL` or `SESSION` goes and which scopes are
refused. Options registered at run time (`add_extension_option`) are kept with the global values and behave like
the built-in ones. A few settings would change query results in ways the engine does not implement; they are
listed in `UNHONORED`, and setting one to anything but its default is an error, so nobody gets a different result
without knowing it.

**Outside a transaction a statement runs on the shared catalog under a lock; `BEGIN` gives it a fork.** Each
database has a `statements` read-write lock. Without a transaction (autocommit), a SELECT holds it for reading
and anything that writes holds it for writing, changes the database's catalog directly, and is committed to the
write-ahead log when it ends (`log_commit`); a write that can still fail at commit (a deferred key, say) takes a
snapshot of the catalog first, to restore on failure. `BEGIN` starts an `ActiveTransaction`; the first statement
that touches a database forks that database's catalog (`Catalog::fork`), and later statements run on the fork.
`COMMIT` applies each fork while holding that database's write lock, then logs it; `ROLLBACK` drops the forks and
detaches what the transaction attached. A transaction writes to at most one database (temporary objects aside). A
failed statement invalidates the transaction until `ROLLBACK`, unless
`default_transaction_invalidation_policy` spares errors that cannot have changed anything (binder, catalog, parser
and a few more). A connection that goes away rolls back what it did not commit. A commit that makes the log large
enough checkpoints the file, and a database checkpoints when it is dropped unless that was turned off.

**Extensions are compiled in, or loaded from a file.** The extension crates are optional dependencies behind cargo
features. A new database registers their functions into its function registry (`new_user_functions`) and their
file readers as replacement scans (`.xlsx`, `.avro`); those written on the extension SDK (excel) go through the same
host as a loaded one, with `pintaildb_ext_host::load_static`. `LOAD 'file.pintaildb_extension'` hands the file to
`pintaildb-ext-host`, which checks its footer before any of its code runs (an unsigned file needs
`allow_unsigned_extensions`), opens the library once per process and registers what it adds into the database;
`loaded_extensions` lists them. `LOAD` of a compiled-in name succeeds; for `httpfs`, `aws`,
`azure` and `icu` it also adds that extension's settings to the database once (and for `aws` its default secret
storage). With external access off, `LOAD` of any other name is refused.

**What a client registers belongs to the database.** Scalar, aggregate, table, cast and copy functions and types
registered through `pintaildb` go into the home database's `UserFunctions` registry, so every connection to it sees
them; the binder looks there after the built-in functions. Replacement scans can be registered on the database or
on one connection, and a connection tries its own before the database's.

**Results are materialized unless the caller streams them.** `query` returns a `MaterializedQueryResult`, whose
`ResultCollection` keeps the rows in memory and writes what `memory_limit` does not allow to a temporary file;
while the result is kept, its memory (past one block) counts against the buffer pool. `query_stream` runs the statements on a
thread of its own and hands the caller the columns, then the rows a chunk at a time. If the last statement is a
SELECT, its rows go through a bounded channel while it runs, so they are never all in memory and a slow reader
holds the query back; any other statement's result is gathered first and then handed over the same way. An error
from the reader stops the query, and a stream the reader closed does not invalidate the transaction.

**A prepared statement keeps its parsed statement and binds again each time it runs.** `prepare` binds once to
learn the parameter types and the result columns; `execute_prepared` runs the statement with the values, so it
always sees the catalog as it is at that moment.

**Some statements are run by the client rather than planned as one plan.** Triggers run as a chain of statements
in one transaction: the BEFORE bodies, the statement, then the AFTER bodies over transition tables of its rows
(`triggers.rs`). INSERT, UPDATE, DELETE, MERGE and COPY used as CTE bodies run first, each as a statement of its
own in the query's transaction, and the query reads their rows as a table (`dml_cte.rs`). Secrets, `EXPORT` /
`IMPORT DATABASE`, the TPC generators and the logging and profiling calls are handled here too.

## Where to add things

| To add | Start in |
|---|---|
| a setting | its definition, generated into `settings_table.rs` by `tools/generate_settings.py`; checks and conversions on SET in `on_set` in `settings.rs`; one that holds credentials is also listed in `client_credentials.rs` |
| a statement the client runs itself | `run_statement_inner` and `execute_statement` in `lib.rs`, or a file of its own like `triggers.rs` |
| an ATTACH option | `attach` in `lib.rs`, kept in `AttachOptions` |
| a compiled-in extension | an optional dependency and feature in `Cargo.toml`, its registration in `new_user_functions` / `new_replacement_scans`, and a `LOAD` arm in `lib.rs` if it has settings |
| a secret type or provider | `secret/default_secrets.rs`, or a file of its own under `secret/` |
| an EXPLAIN format | `explain.rs`, and `text_tree_renderer.rs` for the text boxes |

## Files

Every source file, by module.

| File | What it does |
|---|---|
| `src/lib.rs` | `DatabaseInstance` (open in memory, from a file or remote, `AttachOptions`), `ClientContext` (`query`, `prepare`, `execute_prepared`, `query_stream`), `MaterializedQueryResult`, `PreparedStatementData` and `TableDescription`. |
| `src/client_credentials.rs` | `refuse_client_credentials`: a database, such as a server's, whose connections can neither give credentials for remote files nor use or see those of the machine. |
| `src/remote_grants.rs` | `grant_remote_files`: the folders of remote files a database's connections may read with keys that are not theirs, such as a server's. |
| `src/dml_cte.rs` | INSERT, UPDATE, DELETE, MERGE and COPY as CTE bodies of a top-level query: each runs first, in the query's transaction, and its rows are read as a table of that name. |
| `src/explain.rs` | EXPLAIN output: plans become `ExplainNode` trees rendered as text boxes, JSON or the HTML page. |
| `src/export.rs` | `EXPORT DATABASE` (a COPY of each table plus `schema.sql` and `load.sql`) and `IMPORT DATABASE`. |
| `src/external_resources.rs` | External resources: `ExternalResourceType` registry, the managed `ExternalResource`s, their lifecycle callbacks and table functions. |
| `src/html_template.html` | The HTML page that `explain.rs` fills with a plan's JSON. |
| `src/logging.rs` | Per-statement loggers, the query log, logging settings, and `enable_logging`, `disable_logging` and `truncate_pintaildb_logs`. |
| `src/open_files.rs` | The database files this process has open: a file is taken before it is opened and let go once its database has closed, so that none is open twice. |
| `src/session.rs` | `SessionState`: a connection's open transaction and temporary tables, which a client reads from another thread through a `SessionWatch`. |
| `src/settings.rs` | Configuration options (`SET`, `RESET`, `PRAGMA x = y`): `SettingDefinition`, global and session `SettingValues`, `find_setting`, `lookup_setting`, `set_variable` and extension options. |
| `src/settings_table.rs` | The generated `SETTINGS` table: name, aliases, input type, scope and default of every setting. |
| `src/statement_lock.rs` | `StatementLock`: who may run a statement on a database, any number that read or one that writes, and how a streamed result gives it up. |
| `src/statement_type.rs` | `StatementType`, `StatementReturnType` and `StatementProperties`: what kind of statement a result or prepared statement came from and what it returns. |
| `src/text_tree_renderer.rs` | `TextTreeRenderer`: draws EXPLAIN plans as boxes, children stacked below and to the right. |
| `src/tpc.rs` | `CALL dbgen(...)` / `CALL dsdgen(...)`, which create and fill the TPC-H and TPC-DS tables, and `PRAGMA tpch(n)` / `PRAGMA tpcds(n)`. |
| `src/triggers.rs` | CREATE and DROP TRIGGER, and running trigger bodies before and after INSERT, UPDATE and DELETE with transition tables. |

### `src/secret/`

| File | What it does |
|---|---|
| `src/secret/mod.rs` | `SecretManager`: secret types, providers and the `memory`, `local_file` and `connection` storages; lookup by longest matching scope (`SecretEntry`, `SecretSettings`). |
| `src/secret/key_value.rs` | `KeyValueSecret`: scope, type, provider, name and redacted key-value map, with serialization and display (`SecretPersistType`, `SecretDisplayType`). |
| `src/secret/default_secrets.rs` | `SecretType`, `CreateSecretFunction`, `CreateSecretInput`, and the built-in `http` type with its `config` and `env` providers. |
| `src/secret/s3_secrets.rs` | The `s3`, `r2`, `gcs` and `aws` secret types with the `config` provider (feature `httpfs`). |
| `src/secret/aws_secrets.rs` | The `credential_chain` and `none` providers and the `aws_default` storage `LOAD aws` adds (feature `aws`). |
| `src/secret/azure_secrets.rs` | The `azure` secret type and its providers (feature `azure`). |
| `src/secret/statements.rs` | `CREATE SECRET`, `DROP SECRET` and the rows the secret table functions read (`BoundCreateSecret`, `SecretView`). |

The integration tests are in `tests/`; `tests/extension_load.rs` loads the demo extension (`extensions/demo`) from a
`.pintaildb_extension` file, calls each kind of function it adds, and checks that bad files are refused before any of
their code runs and that a panic is a query error.
