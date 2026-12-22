# The notebook from Python

`Connection.notebook(...)` and `pintaildb.notebook(...)` start the notebook web app (the same one as the shell's
`pintaildb notebook` command) inside the Python process, on threads of its own, and return at once with a `Notebook`
object. The web app runs its SQL on *its own* connections to the same database, so it sees the database's tables but
nothing that belongs to one Python connection.

The Python side is small: [`notebook` in _default.py](../../crates/pintaildb-python/python/pintaildb/_default.py),
[`Connection.notebook` in lib.rs](../../crates/pintaildb-python/src/lib.rs) and
[notebook.rs](../../crates/pintaildb-python/src/notebook.rs). The server itself is the
[`pintaildb-notebook` crate](../../crates/pintaildb-notebook/src/lib.rs), mainly
[`Server` in server.rs](../../crates/pintaildb-notebook/src/server.rs).

## Step 1: the Python call picks a database

There are three ways in, and they differ only in where the database comes from:

| Call | Goes to | Database |
|---|---|---|
| `con.notebook(notebook=None, *, dir=None, port=8765, open_browser=True, no_stop=False)` | `Server::on` | `con`'s database (shared, not reopened) |
| `pintaildb.notebook(connection=con, ...)` | `con.notebook(...)` | `con`'s database |
| `pintaildb.notebook(open_browser=False)` (no files, no connection) | `default_connection().notebook(...)` | the default connection's database |
| `pintaildb.notebook("sales.db", "q.pnb", read_only=..., ...)` (files, no connection) | `open_notebook` → `Server::open` | a database the notebook opens itself |

[`notebook` in _default.py](../../crates/pintaildb-python/python/pintaildb/_default.py) does the routing, and checks two
things in Python before anything else:

```python
>>> pintaildb.notebook(connection=con, read_only=True, open_browser=False)
InvalidInputException: read_only is for a database file that notebook() opens, not for a connection
>>> pintaildb.notebook("a.db", "q.pnb", connection=con, open_browser=False)
InvalidInputException: With a connection, give at most one file: the notebook (.pnb)
```

`read_only=True` with no files raises the same `read_only` error, because no files means the default connection.

[`Connection.notebook` in lib.rs](../../crates/pintaildb-python/src/lib.rs) checks that the connection is open
(`ConnectionException: Connection already closed` if not), clones its `Arc<Database>` (a shared handle to the open
database), and calls `Server::on` with the GIL released.

## Step 2: the files are sorted out

Both `Server::on` and `Server::open` first call
[`Startup::of` in the notebook crate's lib.rs](../../crates/pintaildb-notebook/src/lib.rs), the same code the shell
command uses. It splits the files by extension: `.pnb` is a notebook, anything else a database. Then:

- **On a connection**, only a notebook may be given: a database file is refused.
- **More than one** database or notebook is refused.
- **The notebook folder** (the folder the page lists and saves `.pnb` files in) is `dir` if given, else the notebook's
  folder, else the database file's folder (not for a CSV, Parquet or JSON data file), else the current folder.
- **A notebook alone** (no connection) opens the database recorded in it, relative to the notebook. If that file is
  missing, it is an error; if the notebook file does not exist yet, it is made on the first save.
- **A notebook on a connection** runs on that connection's database, whatever it was saved with.

These messages come back as `InvalidInputException`:

```python
>>> con.notebook("sales.db", open_browser=False)
InvalidInputException: Invalid Input Error: sales.db is not a notebook (.pnb): a notebook on an open connection uses that connection's database
>>> pintaildb.notebook("a.db", "b.db", open_browser=False)
InvalidInputException: Invalid Input Error: give at most one database and one notebook (.pnb)
>>> pintaildb.notebook("g.pnb", port=0, open_browser=False)        # saved with gone.db, which isn't there
InvalidInputException: Invalid Input Error: g.pnb was saved with the database ./gone.db, which isn't there; give the database too
>>> pintaildb.notebook("/elsewhere/x.pnb", dir=".", port=0, open_browser=False)
InvalidInputException: Invalid Input Error: /elsewhere/x.pnb is not inside the notebook folder /…/agent-b/w
>>> pintaildb.notebook(dir="nope", port=0, open_browser=False)
InvalidInputException: Invalid Input Error: nope: No such file or directory (os error 2)
>>> pintaildb.notebook(port=70000, open_browser=False)
OverflowError: out of range integral type conversion attempted     # port is a u16
```

Only for the files route, `Server::open` then opens the database (`Database::open(path, read_only)`, or one in memory
when no database is named). A CSV, Parquet or JSON file opens as views over it in an in-memory database.

## Step 3: the server starts on its own threads

[`Server::start` in server.rs](../../crates/pintaildb-notebook/src/server.rs) does the rest, still with the GIL released:

1. Makes a **token**: 24 random bytes as 48 hex digits.
2. Builds the `App`, which starts the **kernel**
   ([`Kernel::start` in kernel.rs](../../crates/pintaildb-notebook/src/kernel.rs)): one new connection to the database,
   owned by a thread named `pintail-notebook-kernel`. Every cell runs on this connection, one at a time, in order.
3. Runs `SET file_search_path = '<notebook folder>'` on the kernel's connection, so cells find data files beside the
   notebook.
4. Builds a tokio runtime with 2 worker threads named `pintaildb-notebook`.
5. Binds **127.0.0.1:port** (or `listen`'s address); if the port is taken, a free one instead (`port=0` always picks a free one).
6. Spawns a thread `pintaildb-notebook-server` that serves until told to stop.

None of these are Python threads: `threading.enumerate()` shows nothing new. Some requests that are not cell runs
(`/api/info`, the schema browser, peeks at a table, column profiles) open a short-lived connection of their own on a
blocking thread.

Back in Python, [`started` in notebook.rs](../../crates/pintaildb-python/src/notebook.rs) wraps the `Server` in a
`Notebook`, registers its `stop` with `atexit`, and, when `open_browser` is true, runs `open` (macOS), `xdg-open` or
`cmd /C start`. If that fails it issues a `RuntimeWarning` ("Couldn't open a browser; open URL") instead of raising.
(The browser path was read from the code, not run here.)

## Step 4: what the `Notebook` object gives you

```python
>>> nb = con.notebook(port=0, open_browser=False)
>>> nb.running
True
>>> nb
<pintaildb.Notebook on :memory:: http://127.0.0.1:62886/?token=<token>>
```

| Member | What it does underneath |
|---|---|
| `url` | `http://127.0.0.1:<port>/?token=<48 hex digits>` |
| `running` | waits zero time on the "ended" flag of the server thread |
| `stop()` | rings the stop signal, then waits (without the GIL, checking for Ctrl+C every 50 ms) until the server thread ends. Calling it again does nothing. |
| `wait()` | waits like `stop()` without asking to stop; Ctrl+C (`KeyboardInterrupt`) stops the notebook and `wait()` returns normally |
| `with ... as nb:` | `__exit__` calls `stop()` |
| `repr` | `<pintaildb.Notebook on NAME: URL>`, or `...: stopped>` |

`wait()` is for scripts: end a script with it to keep serving until Ctrl+C. Run as a child process, sent SIGINT while in
`wait()`, the script printed `after wait; running = False` and exited with code 0, no traceback. `wait()` also returns
when another thread calls `stop()` (after 0.3 s with a `threading.Timer(0.3, nb.stop)`), and returns at once on a
stopped notebook.

The page is open to anyone who can reach 127.0.0.1 and has the token. Every `/api` request must send
`Authorization: Bearer <token>`, and every request must carry a `Host` of `127.0.0.1:port`, `localhost:port` or
`[::1]:port` (this blocks DNS-rebinding attacks from other web sites):

```python
GET /                     -> 200, the page ("PintailDB Notebook")
GET /api/info             -> 200 {"database":":memory:","keeps_state":true,"notebook":null,"notebook_dir":"…","read_only":false,"version":"v0.1.2"}
GET /api/info, wrong token -> 401 {"error":"open the link printed in the terminal; it carries the token"}
GET /api/info, Host: evil.example:80 -> 403 {"error":"this server answers only on 127.0.0.1:8765 and localhost:8765; over an ssh tunnel, use the same port on both sides"}
```

## Step 5: what the notebook can and cannot see

The kernel is a separate connection to the same database, so the rule is: **database-wide things are shared,
connection-local things are not.** With `con` holding a table `t`, a temporary table `tmp`, a registered DataFrame
`reg`, a local DataFrame variable `frame`, `SET threads = 3`, and a Python function `twice`, cells in
`con.notebook(...)` gave:

| Cell | Result | Why |
|---|---|---|
| `SELECT * FROM t` | works | tables are in the database |
| `SELECT * FROM tmp` | `Catalog Error: Table with name tmp does not exist!` | temporary tables belong to one connection |
| `SELECT * FROM reg` | not found | `register` is per connection |
| `SELECT * FROM frame` | not found | the kernel has no Python frame to look in |
| `SELECT current_setting('threads')` | `3` | a global setting |
| `SELECT twice(21)` | `42` | functions made with `create_function` are in the database's catalog |
| `CREATE TABLE made AS ...` | `con` sees `made` | same database |
| `CREATE TEMP TABLE nbtmp AS ...` | `con` does not see it | the kernel's own |
| `SET threads = 2` | `con` then sees `2` | a global setting goes both ways |

`file_search_path` is set on the kernel only: `con` still reads `''`.

Transactions are separate too. While `con` had an open transaction that updated `t`, the notebook still read the
old value, and an `UPDATE t` from the notebook failed with `TransactionContext Error: Conflict on update!`. A
transaction begun in the notebook was likewise not visible to `con`.

**The notebook outlives the connection.** It holds its own reference to the database, so `con.close()` (or
`pintaildb.close()` for the default connection) does not stop it, and cells keep running on that database. After
`pintaildb.close()`, the next module call opens a *new* default database, which does not have the notebook's tables.

**A notebook on a file** (the files route) opens the database in this process. Within the same process,
`pintaildb.connect("data/sales.db")` worked while the notebook was serving it, and saw the table a cell had made.
Read-only refuses writes: `Cannot execute statement of type "CREATE" on database "sales" which is attached in
read-only mode!`.

The Untitled notebook's cells are kept in the user's data folder: `PINTAILDB_NOTEBOOK_DATA` if set, else
`~/Library/Application Support/pintaildb/notebook` on macOS (see
[state.rs](../../crates/pintaildb-notebook/src/state.rs)).

## Step 6: stopping

`stop()`, the `with` exit, Ctrl+C in `wait()`, the page's Stop (unless `no_stop=True`), and the `atexit` hook all do the same thing
([`serve_until` in server.rs](../../crates/pintaildb-notebook/src/server.rs)):

1. Mark the kernel as closing: runs still waiting for their turn fail with "the kernel thread stopped".
2. Interrupt the running query and close the open result; keep interrupting every 50 ms for up to 5 s, in case a
   query had not begun when the first interrupt came.
3. Stop accepting connections, let requests finish (up to 5 s), shut the runtime down, and end the server thread,
   which drops the app, its kernel connection and its reference to the database.

With two slow cells sent at once, `stop()` returned in well under a second; one request answered
`INTERRUPT Error: Interrupted!`, the other `the kernel thread stopped`. The Python connection was not affected:
`con.execute("SELECT 1")` still worked. After `stop()`, the URL refuses connections (`URLError`).

Dropping the `Notebook` object does **not** stop it. The `atexit` hook holds a reference, and the server thread does
not depend on the Python object:

```python
nb = pintaildb.notebook(port=0, open_browser=False)
url = nb.url
del nb; gc.collect()
urllib.request.urlopen(url).status    # 200: still served; it stops when the program ends
```

At the end of the program the `atexit` hook stops it, so queries end and the database file is closed cleanly. The
`Notebook` object cannot be weakly referenced (`TypeError: cannot create weak reference to 'pintaildb.Notebook'
object`).

## Gotchas

**`pintaildb.notebook(":memory:")` makes a file named `:memory:`.** On the files route the name is not special: it is
not a `.pnb`, so it is taken as a database path and opened as a file in the current folder. `pintaildb.connect(":memory:")`
does not do this.

```python
import pintaildb, os
pintaildb.connect(":memory:").execute("CREATE TABLE a(x INT)")
print(os.listdir("."))            # []
nb = pintaildb.notebook(":memory:", port=0, open_browser=False); nb.stop()
print(os.listdir("."))            # [':memory:']   (a 12288-byte database file)
```

The page still shows the name as `:memory:`, so nothing tells you it is on disk. Call `pintaildb.notebook()` with no
files, or `pintaildb.connect().notebook()`, for one in memory.

**The default port is fixed, the URL is not.** `port=8765` is only the first try; a second notebook (or anything else
on 8765) gets a random free port. Always read `nb.url`.

## In short

| Question | Answer |
|---|---|
| What server? | the `pintaildb-notebook` web app (axum on tokio), on 127.0.0.1 unless `listen` says otherwise, token in the URL |
| On which threads? | Rust threads: `pintaildb-notebook-server`, 2 tokio workers, `pintail-notebook-kernel`, blocking helpers; not Python threads, and they take the GIL only to call a Python function a cell uses |
| Which database? | the connection's (`con.notebook`, or the default connection with no files), else one opened from the files |
| Which connection? | its own kernel connection for cells, plus short-lived ones for info and schema requests |
| Sees | tables, views, global settings, Python functions made with `create_function` |
| Doesn't see | temporary tables, `register`ed objects, Python variables, the connection's open transaction |
| Ends | on `stop()`, `with` exit, Ctrl+C in `wait()`, the page's Stop (not with `no_stop=True`), or program exit; not when the object or the connection goes away |
