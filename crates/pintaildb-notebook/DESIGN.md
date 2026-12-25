# pintaildb-notebook: design

For people working on the crate. To use it, see [`README.md`](README.md).

PintailDB Notebook: a local web app in which SQL is written in cells and each cell's result is shown under it, as a
scrolling grid, a chart or a column profile. `pintaildb notebook [FILE]` opens the database, serves the page (built
into the binary) on 127.0.0.1 (or `--listen`'s address) behind a random token, and opens the browser; notebooks are saved as `.pnb` JSON files
in one folder. The same code runs a notebook with no browser (`--run`) for scheduled reports and CI checks. The
server uses `pintaildb` for the database, `pintaildb-parser`'s tokenizer for formatting SQL and reading `$name` inputs,
and `pintaildb-common` for display widths; the page is Svelte 5 with CodeMirror 6, Apache Arrow and the FacetViz chart
library. `pintaildb-cli` uses this crate for its `notebook` subcommand, `pintaildb-python` for `pintaildb.notebook()`, and the `pintaildb-notebook` binary does the
same on its own. The user's guide is the notebook page of the manual
(`https://pintaildb.github.io/pintaildb/interfaces/notebook.html`).

## How it works

```
browser: web/src (Svelte)                                  pintaildb notebook --run (headless.rs)
  │  JSON requests, Authorization: Bearer <token>             │
  │  results come back as Arrow IPC streams                   │
  ▼                                                           │
axum server (lib.rs, tokio)  ── Host check, token check       │
  │                 │                                         │
  │                 ├── notebooks::Folder ── .pnb files in the notebook folder
  │                 └── explore: catalog, profiles, peeks ── connections of their own
  │  spawn_blocking                                           │
  ▼                                                           ▼
Kernel: one thread, one Connection ── query_stream ── a few chunks ahead ── pages of rows
```

Every cell of a notebook runs on the kernel's one connection, so a `SET`, a temporary table or an open transaction
made by one cell is there for the next.

## Design

**The page talks HTTP, and results travel as Arrow.** There is no socket that stays open: the page sends a request per
action (`/api/run`, `/api/results/{id}`, `/api/notebooks/...`, `/api/schema`, ...) and the server answers with JSON or,
for rows, an Arrow IPC stream with the result id, row count, elapsed time and whether the rows are done in response
headers. The page decodes the stream with `apache-arrow` and reads values from the Arrow buffers, so timestamps,
decimals and large integers keep their full value.

**One kernel, and every result kept.** `Kernel` owns one `Connection` on a thread of its own and runs every job
there. A run streams its rows through a channel of a few chunks (`Connection::query_stream`), so a result of millions
of rows is never all in memory: `/api/run` answers with the first page (2,000 rows unless the page asks for another
number), and the grid asks for the next pages as it scrolls. The connection stays in that query until its rows have
been read or the result is closed, so before a run takes the connection the kernel reads the rest of the open result
and keeps it (`Kept`): in memory up to `Limits::memory` for all kept results together, then as an Arrow IPC stream in
a file of its own, read back as the page asks. A result that takes longer than `Limits::time` or writes more than
`Limits::disk` is cut there, and a page past its rows answers 410 with how many it kept; the page closes a result it
no longer shows (`DELETE /api/results/{id}`), and past `Limits::results` the one read longest ago goes. Runs take turns in the order they came, and each can carry a name so Stop (`/api/cancel`) interrupts
that run, or takes it out of the queue, and nothing else. The page keeps the same order on its side (`turns.ts`), so a
waiting cell shows "Queued".

**Cells are SQL rewritten as little as possible.** A SQL cell runs as written, with two additions. Inputs (input
cells) are set as connection variables before the cell, each written as a literal from its kind, and `$name` in the
cell becomes `getvariable('name')` (`params.rs`). A named cell's last query is also kept as a temporary view of that
name, so a later cell reads it with `FROM name` (`named.rs`). The server knows where each part of the script it ran
came from, so an engine error's `LINE n:` and caret are mapped back to a line and column of the cell as written
(`location.rs`), and the editor marks that place. A run cell runs another notebook of the folder on the same
connection, at most 8 deep and never round a cycle (`chain.rs`).

**A notebook is a small JSON file with a version.** `notebooks::Notebook` is `{"format": "pintaildb-notebook/2",
"database", "results", "cells"}`; each cell has an id, a kind (`sql`, `markdown`, `input`, `run`), its source, and,
only when set, its name, what is folded, how its result is shown, an input's kind, a run cell's arguments and, when
the notebook keeps results, its last output. The server reads only what it needs and keeps the rest as written. A
read returns the file's version, the SHA-256 of its bytes; a save, rename or delete names the version it was made
from and is refused with 409 when the file changed since, so an edit made elsewhere is never lost silently. A save
writes beside the file and moves it into place. Paths must end in `.pnb` and stay inside the folder: no `..`, no
root, no hidden folder, no link leading out. A notebook records the database it was saved with, and opening the
notebook alone opens that database. The Untitled notebook is kept in the user's data folder (`state.rs`), not in the
browser. The file is written to diff well (`notebooks::to_file`): each source a list of its lines, keys in one order;
`/1` files, whose sources are one string, are read too. `pintaildb notebook diff OLD NEW` (`diff.rs`) shows two
notebooks' changes cell by cell, and serves as git's diff driver for `.pnb` files.

**The server is reachable only by the page that was given the token.** It listens on 127.0.0.1 (port 8765, or a free
one; another address only with `--listen`), prints a URL with a 48-hex-digit token, and opens the browser there. The page takes the token out of the
address bar and sends it as a bearer token on every `/api` request; the comparison takes the same time whatever the
guess. Requests whose `Host` is not `127.0.0.1`, `localhost` or `[::1]` on that port are refused, which stops another
site from reaching the API through DNS rebinding (with `--listen`, any IP address passes, as rebinding needs a name), and every answer carries a content security policy that lets the
page load nothing from elsewhere. A download link can't send a header, so an export gets a ticket instead, good once
and for two minutes.

**What a save replaces can be had back.** `Folder` (`notebooks.rs`) passes the bytes a save replaces to `versions.rs`,
which keeps them when they are worth it (5 minutes apart, after a pause, before a cell is dropped, over a file someone
else wrote) and thins them out; a delete is a move to the trash there. Both are plain `.pnb` files under
`.pintaildb-notebook/` in the notebook folder. A version that can't be kept doesn't stop a save, but it does stop a
restore, and a notebook that can't go to the trash isn't deleted.

**A session starts again without its kernel.** `Kernel::restart` makes the new connection first, so a failure changes
nothing, then stops the running query, refuses the runs that waited, closes every result and hands the connection to
the kernel thread, where the old one closes. `App::setup` (the file search path) runs on the new one too. Results go on
being numbered, so a page never reads another's rows by an old id.

**The page can stop its own server, never a shared one.** `POST /api/stop` rings what `serve_until` waits for, as a
signal does: the kernel's queries are interrupted and the requests begun get 5 seconds to end. The route is in
`router` only. `user_routes`, which a shared server uses, doesn't have it, as there it would end everyone's work, and
`--no-stop` refuses it on a personal server that others use too (`can_stop` in `/api/info` tells the page whether to
offer it).

**A server nobody uses can stop itself.** With `--stop-after`, `idle.rs` counts a request with the token as use from its
begin to its end. The page's own half-minute listing carries `X-PintailDB-Unattended` when nobody touched the page since
the last one, and doesn't count. A cell that runs counts though its page is gone, and so do uncommitted changes, which
the kernel's `SessionWatch` tells. `serve_until` is given the wait for it beside the signal and the page's Stop.

**Exploring never disturbs the kernel.** The schema tree and completion (`/api/schema`), a table's first rows, a
column's profile and an input's list of choices are read on connections of their own (`explore.rs`), so they never
close the result a cell has open; they see the database's tables but not the kernel's temporary ones.
What only the kernel's connection has, its open transaction and its temporary tables, it leaves in a `SessionWatch`
before each query whose rows it streams and after each run; `/api/schema` adds it, so that never waits for a query.
A cell's
plan, an export (`COPY` to CSV, Parquet or JSON), a filter or sort over more rows than the page holds, and a chart of
a result the page hasn't all of (`/api/chart`: the statement grouped by the chart's x and split column in the engine,
`chart_sql`) run on the kernel, in the notebook's session, on the cell's last statement.

**Headless runs are the same runs.** `--run` (`headless.rs`) runs the cells in order as Run all does in the page:
inputs set first (saved values, or `--set NAME=VALUE`), named cells' views made, run cells run in place. The first
failing cell stops the run with exit code 1. `--report FILE` writes what the cells show as one HTML file with no
script or as Markdown. A cell showing its Chart tab has its chart in the HTML report: worked out of every row by
`chart_sql`, plotted by the page's rules and drawn as SVG by `chart.rs`, since FacetViz needs a browser to lay text
out.

**The web app is built into the binary.** `build.rs` embeds every file of `web/dist` (the output of
`npm run build`) as the `ASSETS` table. `web/dist` is not in git and cargo doesn't build it, so the build serves
`src/fallback.html` when it is missing, and warns when the web sources are newer than `web/dist`.

## Where to add things

| To add | Start in |
|---|---|
| an API route | its handler and a `.route(...)` in `router` in `src/lib.rs` (blocking work through `spawn_blocking`), and its client function in `web/src/api.svelte.ts` |
| a cell kind | `CellKind` in `src/notebooks.rs`; how it runs in `src/chain.rs` and `src/headless.rs`; a `*Cell.svelte` component, `newCell` in `web/src/notebook.ts` and the cell list in `web/src/App.svelte` |
| a field of a cell | `Cell` in `src/notebooks.rs`, with `skip_serializing_if` so files without it stay as they are |
| something the page shows about a result or table | `src/explore.rs` for what the server reads, a component in `web/src/` for how it is drawn |
| a report format | `src/headless.rs` (`report_html`, `report_markdown`) and `web/src/report.ts`, which make the same report |

## Files

The Rust and web sources, their tests, and the build files.

### Rust (`src/`, `build.rs`)

| File | What it does |
|---|---|
| `build.rs` | Embeds every file of `web/dist` (the output of `npm run build`) as the `ASSETS` table in `$OUT_DIR/assets.rs`; falls back to `src/fallback.html` when `web/dist` is missing, and warns when the web sources are newer than `web/dist`. |
| `src/lib.rs` | The server: `main` parses the options (`Options`, `Startup`), `App` holds the database, kernel, notebook folder and token, `serve` and `router` answer the `/api` routes (`/run`, `/results/{id}`, `/notebooks`, `/schema`, `/explain`, `/format`, `/export`, ...) and check the bearer token and `Host`; `run_cell` runs one cell. |
| `src/main.rs` | The `pintaildb-notebook` binary: calls `pintaildb_notebook::main`, the same as `pintaildb notebook`. |
| `src/kernel.rs` | `Kernel`: one connection on a thread of its own that runs every cell, streams result rows in `Page`s (`run`, `page`), keeps the rest of a result when the next run needs the connection (`Kept`, in memory then in a file, within `Limits`), and closes or cancels results (`close`, `cancel`). |
| `src/connections.rs` | The Connections panel's server side (`/api/connections`): the kinds of connection and their options (`KINDS`), a connection made as a persistent secret from them alone (`create_sql`), listed redacted, removed, a URL checked (`which_secret`, `glob`), and the ones a notebook names but the machine lacks (`missing`, which `--run` checks). |
| `src/diff.rs` | `pintaildb notebook diff`: two notebooks compared cell by cell (matched by id; added, removed, moved, a source as a line diff), also as git's diff driver. |
| `src/expect.rs` | What a SQL cell expects of its result (`Expect`: its rows or its first value, compared), checked by `/api/run` (`x-expect`, `x-expect-text`; a result longer than its page is counted with `Kernel::keep_rest`) and by `--run`. |
| `src/explore.rs` | What the page needs around a result: the catalog for the schema tree and completion (`schema`), a table's first rows (`peek`), a column's profile (`column_profile`), a cell's plan, its result written to a file to download, and the query that works a chart out of every row of a result (`chart_sql`). |
| `src/notebooks.rs` | Notebook files: `Notebook` and `Cell` (the `.pnb` JSON format), and `Folder`, which lists, reads, writes, renames and deletes them, refusing paths outside the folder and saves based on an older version. |
| `src/versions.rs` | `Versions`: the earlier versions of each notebook (which saves make one, which are thinned out) and the trash, in the folder's hidden `.pintaildb-notebook`. |
| `src/chain.rs` | Run cells: `run` runs another notebook's SQL cells on the same connection with the inputs given (`inputs_given`), at most `MAX_DEPTH` deep, refusing cycles. |
| `src/named.rs` | Named cells: `Script` runs the cell with its last query also kept as a temporary view of that name (`check_name` checks the name), and maps an error's place back to the cell. |
| `src/params.rs` | Inputs: `setup` sets each input as a connection variable from a checked `literal`, and `rewrite` / `inline` turn `$name` in a cell into `getvariable('name')`. |
| `src/location.rs` | `locate`: reads the `LINE n:` and caret lines of an engine error back into a line and column of the cell's SQL for the editor to mark. |
| `src/format.rs` | `format`: formats SQL (keywords in capitals, a clause a line, long lists and conditions one item a line), changing only whitespace and keyword case. |
| `src/chart.rs` | Charts for a report made without a browser: the spec a cell saved or the page would suggest (`spec_of`), plotted from the rows `chart_sql` works out (`plot`, the page's rules), drawn as one SVG in the page's light colours (`svg`). |
| `src/idle.rs` | `--stop-after`: when the notebook was last used (`Activity`), the wait for a server nobody uses (`unused`), and the time as written and in words. |
| `src/history.rs` | The history of runs (`--history`): each run's folder with `run.json`, its report and a CSV snapshot of each result, compared with the run before; the oldest runs dropped past `--keep`. |
| `src/remote.rs` | Opening the notebook from another computer: the `ssh` command printed to whoever starts it over ssh, the addresses to print for `--listen`, and which `Host`s are answered. |
| `src/schedule.rs` | `pintaildb notebook schedule DIR`: cron lines (`Cron`) read from the notebooks' `schedule`, the notebooks due run each minute as `--run --history` runs them. |
| `src/webhook.rs` | The POST a failed (or recovered) run sends to `--webhook URL`, over http or https (rustls, the Mozilla roots), in 10 seconds. |
| `src/headless.rs` | `pintaildb notebook FILE --run`: `main` runs the cells in order without a browser, exits 1 on the first failure, and writes a report with `report_html` or `report_markdown`; takes inputs from a JSON file (`--set-file`), writes the named cells' results with `COPY` to a folder (`--output`), and prints a JSON summary (`--json`, cells as `history::cell_entry` gives them). |
| `src/shared.rs` | The notebook as a service many log in to (`pintaildb-server`'s `[notebook]`): a `Hub` of sessions (a login form or a trusted proxy's header, an HttpOnly cookie) and of apps, one per user and database, made at the first request and swept when idle; the host says who may log in through `Directory`. |
| `src/server.rs` | `Server`: the notebook served in the background of another program, on files it opens or a database already open, until `stop` or the page's own Stop; `serve_until`, which stops the command's server too. |
| `src/state.rs` | `Store`: keeps the cells of the Untitled notebook in the user's data folder (`default_dir`, or `PINTAILDB_NOTEBOOK_DATA`). |
| `src/upload.rs` | A data file dropped on the page: `check_name` and `place` save a copy in the notebook folder under a free name, never writing over a file. |
| `src/fallback.html` | The page served when the binary was built without `web/dist`; it says how to build the web app. |

### Rust tests (`tests/`)

| File | What it does |
|---|---|
| `tests/run.rs` | Running SQL through the API: pages of rows as Arrow, errors with their place, a result kept and read on after another run, cancel. |
| `tests/large.rs` | Results too large to hold: paging to the end, cancel and close while rows stream. |
| `tests/notebooks.rs` | Notebook files through the API and the command line: list, read, save with versions, opening a notebook with the database it was saved with. |
| `tests/chain.rs` | Run cells: one notebook running another's cells on its connection, with saved or given inputs and the views of named cells. |
| `tests/diff.rs` | `pintaildb notebook diff`: exit codes, `/1` and `/2` files, git's diff driver arguments. |
| `tests/explore.rs` | The schema, a cell's plan, and exports. |
| `tests/chart.rs` | Charts worked out by the engine: aggregates of every row, the split column's first values, a sample of every row, the filter and inputs. |
| `tests/schedule.rs` | Runs recorded and compared (`--history`), the webhook on a failure and a recovery, and `schedule` running the notebooks due at a minute. |
| `tests/headless.rs` | `--run`: the exit code when a cell fails, and `--report` as HTML or Markdown, with the charts of cells showing them. |
| `tests/serve.rs` | The server over real HTTP: the web app's files, the token on `/api`, the `Host` check, and stopping it from the page. |

### Web app (`web/src/`)

| File | What it does |
|---|---|
| `web/src/main.ts` | Mounts `App.svelte` on the page. |
| `web/src/App.svelte` | The notebook: its cells, the file it is saved in, Run all, the header and the sidebar and tables panels. |
| `web/src/SqlCell.svelte` | A SQL cell: the editor, Run / Stop, and the result grid or error under it. |
| `web/src/RunButton.svelte` | The round run / stop button at the left of a SQL cell and a run cell. |
| `web/src/MarkdownCell.svelte` | A Markdown cell, shown rendered and edited on double-click or Enter. |
| `web/src/InputCell.svelte` | An input cell: a value SQL cells read as `$name`; changing it runs the cells that read it. |
| `web/src/InputControl.svelte` | The control that sets an input's value (a field, a switch, a choice's pills or list), shared by the cell and the Inputs panel; a number out of range is not kept. |
| `web/src/InputsPanel.svelte` | The Inputs panel: each input as a card, the New input and Change form, and moving an input between the panel and the cells. |
| `web/src/RunCell.svelte` | A run cell: picks another notebook of the folder and its inputs, and runs it on this connection. |
| `web/src/Editor.svelte` | The CodeMirror 6 editor of a SQL or Markdown cell, with the run keys and error marks. |
| `web/src/ResultGrid.svelte` | The rows of a result, drawn only where in view, fetching more pages as it scrolls. |
| `web/src/ChartView.svelte` | The Chart tab of a result: columns, aggregate and kind of chart, drawn with FacetViz. |
| `web/src/ColumnProfile.svelte` | A column's profile: NULLs, distinct values, min, max, mean and a histogram or the commonest values. |
| `web/src/TableColumnProfile.svelte` | The profile of a table's column in the tables panel, read by the server. |
| `web/src/TablePeek.svelte` | The first rows of a table or view, shown beside the tables panel. |
| `web/src/SchemaTree.svelte` | The tables panel: tables and views with their columns, a filter, and "Query" to add a cell. |
| `web/src/Sidebar.svelte` | The notebooks of the folder, the outline of the open one, and its connections. |
| `web/src/Connections.svelte` | The Connections section: the database's connections (redacted), which the open notebook uses, the form that adds one, and the URL check. |
| `web/src/CommandPalette.svelte` | The command palette: finds an action by its words and runs it. |
| `web/src/History.svelte` | The History dialog: the open notebook's earlier versions, what changed since one, and restoring it. |
| `web/src/Trash.svelte` | The Trash dialog: deleted notebooks to restore or remove for good. |
| `web/src/FindBar.svelte` | Find and replace in the text of every cell. |
| `web/src/api.svelte.ts` | The client of the server's API: keeps the token, sends it on each request, and wraps the routes (`info`, runs, pages, notebooks, ...). |
| `web/src/catalog.svelte.ts` | `catalog`: the schema the page knows, refreshed after a cell runs (`refreshCatalog`), with named cells' views (`setCellView`). |
| `web/src/completion.ts` | SQL completion from the catalog: `completionNamespace`, `looseCompletions`, `ranked`, and `quoter` for names that need quotes. |
| `web/src/notebook.ts` | The notebook in the page: `newCell`, `toFile`, and helpers for inputs and named cells (`paramsOf`, `usersOf`, `reads`). |
| `web/src/format.ts` | Text of result cells read from the Arrow buffers (`columnOf`), with timestamps, decimals and large integers in full. |
| `web/src/chart.ts` | A chart of a result's rows: `ChartSpec`, the aggregate over x and the sampled points FacetViz draws (`plot`), or the same from the rows the server worked out of every row (`plotServer`). |
| `web/src/chartOptions.ts` | `chartOptions` and `chartSvg`: the FacetViz options of a result's chart, for the page and as an SVG. |
| `web/src/profile.ts` | `profile`: a column's profile worked out from the rows the page holds. |
| `web/src/report.ts` | `reportHtml` and `reportMarkdown`: the notebook as one offline HTML file or Markdown, from what the cells show. |
| `web/src/markdown.ts` | `renderMarkdown`: Markdown to HTML with raw HTML and script links refused. |
| `web/src/copy.ts` | `tsv` and `markdownTable`: a result's values as text to paste; `toClipboard`, also where the browser offers no clipboard. |
| `web/src/theme.svelte.ts` | `theme` and `chooseTheme`: light, dark or the system's. |
| `web/src/turns.ts` | `inTurn` and `busy`: runs, plans and downloads go to the connection one at a time, in order. |
| `web/src/untitled.ts` | `loadUntitled` and `keepUntitled`: the cells of the Untitled notebook, kept by the server or the browser. |
| `web/src/app.css` | The page's styles, and its colours as `light-dark()` pairs (the chart's own are in `chartOptions.ts`). |

### Web build and browser tests (`web/`)

| File | What it does |
|---|---|
| `web/package.json` | The page's dependencies and scripts: `npm run build` (into `web/dist`), `check` (svelte-check), `e2e` (Playwright). |
| `web/index.html`, `web/vite.config.ts`, `web/tsconfig.json` | The page's entry and its Vite and TypeScript settings. |
| `web/playwright.config.ts` | The browser tests' settings. |
| `web/e2e/server.ts` | Starts `pintaildb-notebook` on an in-memory database with a fresh folder and hands its URL with the token to the tests. |
| `web/e2e/helpers.ts` | Helpers the browser tests share, such as forgetting the Untitled notebook so a test starts as a first visit. |
| `web/e2e/notebook.spec.ts` | The notebook from the browser: run, scroll, stop, save, explore, chart, export. |
| `web/e2e/restart.spec.ts` | Restarting the session from the page, and running all in the new one. |
| `web/e2e/session.spec.ts` | The open transaction in the header, and temporary tables in the Tables panel. |
| `web/e2e/stop.spec.ts` | Stopping the server from the page: asked first, the latest edit saved, not offered with `--no-stop`. |
| `web/e2e/versions.spec.ts` | Earlier versions compared and restored, and the trash. |
| `web/e2e/a11y.spec.ts` | Accessibility: axe finds no WCAG 2.1 A/AA problems on the notebook's views, in light and in dark. |
