# Notebook

The notebook is a page in your browser where you write SQL in cells and see each result under its cell, as a table,
a chart or a query plan. You save the cells to a file and open them again later. The `pintaildb` shell, or
the Python package, serves the page from your own machine; nothing is sent anywhere else.

## Start it

```bash
pintaildb notebook                  # a database in memory
pintaildb notebook sales.db         # a database file
pintaildb notebook report.pnb       # a notebook, with the database it was saved with
pintaildb notebook sales.db q.pnb   # a database and a notebook
pintaildb notebook trips.parquet    # a data file: in memory, with views over the file
```

The command prints a link with a token and opens it in your browser:

```text
PintailDB Notebook on sales.db

    http://127.0.0.1:8765/?token=...

Press Ctrl+C to stop.
```

Keep the terminal open while you work. Closing the browser tab leaves the server running, so you can open the link
again. To stop it, press Ctrl+C in the terminal, or choose **Stop the notebook server…** in the notebook's **⋯** menu
(or in Commands, Ctrl/⌘+K). The page asks first, saves the open notebook, and then stops the server for every page open
on it, with the queries still running. If others use your notebook too, over a forwarded port say, start it with
`--no-stop`: then only Ctrl+C in the terminal stops it.

When you start the notebook again, it prints a new link with a new token. A page still open from before tells you so: paste the new link into it, and it keeps the edits it
had not saved yet.

When you give a data file (CSV, Parquet or JSON) in place of a database, the notebook opens a database in memory
with views over the file: one named `file`, and one named after the file. The header says "in memory · views over
trips.parquet". Tables you create there are gone when the notebook stops.

While the notebook has a database file open, the file is locked. Another process can't open it to write, and can't
open it at all while the notebook writes to it; it gets the error "Could not set lock on file". To share a file, open
it read-only (`--read-only`) in both.

Relative paths in SQL (`FROM 'data.csv'`) are read from the notebook's folder, so a notebook finds its files
wherever you start it from.

### Open a notebook that runs on another computer

The notebook answers only on the computer it runs on. If you start it on a server, the link doesn't open on your
laptop: there, `127.0.0.1` is the laptop itself. There are two ways in.

#### Through an ssh tunnel

The tunnel brings the server's port to your laptop. It is encrypted, and nobody else on the network can reach the
notebook:

1. On the server, start the notebook and leave it running:

   ```bash
   pintaildb notebook sales.db --no-browser
   ```

   Over ssh, it prints the command for the next step, with your name and the server's address in it.
2. On your laptop, run that command in a terminal, and leave it running. It prints nothing:

   ```bash
   ssh -N -L 8765:127.0.0.1:8765 ana@server.example
   ```

3. Open the link that the server printed, with its `?token=...`, in your laptop's browser.

If it doesn't open:

- **"this server answers only on …"**: the port must be the same on both sides of the tunnel. Take the one in the link;
  it isn't 8765 if that was taken on the server.
- **"Address already in use"** from `ssh`: something on your laptop has that port, often another notebook. Start the one
  on the server with another, such as `--port 8770`.
- **The page asks for the new link**: the notebook was started again since, and has a new token. Paste the link it
  printed last.

To have the tunnel whenever you log in, and no command to type, add it to `~/.ssh/config` on your laptop. Then start
the notebook from `ssh notebook`, and the link opens:

```text
Host notebook
  HostName server.example
  User ana
  LocalForward 8765 127.0.0.1:8765
```

#### On an address of the server

With `--listen`, the notebook answers on an address that other computers reach, and you open the printed link there
with no tunnel:

```bash
pintaildb notebook sales.db --listen 10.0.0.2
```

Give the server's address on the network your laptop is on. `--listen 0.0.0.0` is every address it has, on all its
networks; the links printed are then the ones most likely to work. Use this only on a network you trust:

- Anyone who can reach the address and has the link can run any SQL, and so read and change the database, and read and
  write files as you can.
- Nothing is encrypted: someone who watches the network sees the link, the queries, their results, and credentials you
  type in the Connections section.

If the page doesn't open, a firewall on the server may block the port. On a Mac, allow `pintaildb` to receive
connections, under **System Settings → Network → Firewall → Options**. The link must have the address in it: the
notebook refuses a computer's name, such as `http://server.example:8765`, which keeps other sites out.

#### For several people

Whoever has the link can read and change the database, so share it with care. A notebook for several people, each
with a login, is [part of the server](server.md#the-notebook).

### Stop when nobody uses it

A server you forget goes on, and keeps the database file locked. With `--stop-after` it stops by itself:

```bash
pintaildb notebook sales.db --stop-after 2h
```

The time is a whole number and `s`, `m`, `h` or `d`, at least `1m`. It starts again whenever someone uses the notebook:
runs a cell, edits, or moves the mouse or types in the page. A tab that is only open doesn't count. The server never
stops while a cell runs, nor while a transaction has changes that aren't committed
([An open transaction](#an-open-transaction)). Like any stop, it ends the session: its temporary tables go, and so does
a database in memory.

### From Python

The Python package has the notebook in it, so it needs no shell. `python -m pintaildb notebook` takes the same files
and options as `pintaildb notebook`:

```bash
python -m pintaildb notebook sales.db
```

In a program, `pintaildb.notebook("sales.db")` or `con.notebook()` starts it in the background: see
[Notebook](python.md#notebook) on the Python page.

### Options

`pintaildb notebook --help` lists them.

| Option | What it does |
|---|---|
| `--dir DIR` | the folder of notebooks to list and save to (default: the notebook's folder, else the database file's, else the current one) |
| `--listen ADDRESS` | the address to listen on (default `127.0.0.1`, this computer only; see [Open a notebook that runs on another computer](#open-a-notebook-that-runs-on-another-computer)) |
| `--port N` | the port to listen on (default 8765; a free one when that is taken) |
| `--no-browser` | print the link, but don't open a browser |
| `--read-only` | open the database read-only |
| `--no-stop` | don't let the page stop the server: only Ctrl+C in the terminal does |
| `--stop-after TIME` | stop the server when nobody has used the notebook for TIME, as `45m`, `2h` or `1d` (see [Stop when nobody uses it](#stop-when-nobody-uses-it)) |
| `--run` | run the notebook's cells here, with no browser, and stop (see [Run a notebook from the command line](#run-a-notebook-from-the-command-line)) |
| `--set NAME=VALUE` | with `--run`: the value of input `$NAME` |
| `--set-file FILE` | with `--run`: the inputs' values from a JSON object; `--set` overrides it |
| `--output DIR` | with `--run`: write each named cell's result to DIR, all its rows |
| `--output-format F` | with `--output`: `parquet` (default), `csv` or `json` |
| `--json` | with `--run`: print a summary of the run as JSON on stdout |
| `--report FILE` | with `--run`: write a report to FILE |
| `--rows N` | with `--report` or `--history`: the most rows of each result in the report and the snapshot |
| `--no-sql` | with `--report` or `--history`: leave the SQL of each cell out of the report |
| `--history DIR` | with `--run`: record the run under DIR (see [Scheduled runs](#scheduled-runs)) |
| `--keep N` | with `--history`: the most runs of the notebook to keep (default 100) |
| `--webhook URL` | with `--run`: call URL when the run fails, and when it succeeds after a failed run |

`pintaildb notebook diff OLD NEW` compares two notebooks ([Notebooks in git](#notebooks-in-git)), and
`pintaildb notebook schedule DIR` runs a folder's notebooks on their schedules ([Scheduled runs](#scheduled-runs)).

## Cells

A notebook is a list of cells of three kinds:

- **SQL** cells, which run;
- **Markdown** cells, for notes;
- **Input** cells, values that SQL cells read (see [Inputs](#inputs)).

`+ SQL`, `+ Markdown` and `+ Input` add a cell. A cell's toolbar moves it up or down and runs the cells above it. Its
**⋯** menu changes its kind, duplicates it, runs it and the cells below it (**Run this and below**), clears its
output, or deletes it (you can undo that). **SQL** and **Result** in a SQL cell's header fold its SQL (to its first
line) or its result (to the line with the row count and time). The notebook file keeps the folds.

Every cell runs on the same connection, so what one cell sets up, the next one sees: `SET`, `USE`, temporary tables,
an open transaction. A cell may hold several statements; it shows the result of the last one. To start over, see
[Restart the session](#restart-the-session).

### Keys

| Keys | What they do |
|---|---|
| Shift+Enter | run the cell and go to the next (a new one at the end) |
| Ctrl/⌘+Enter | run the cell and stay |
| Alt+Enter | run the cell and add one below |
| Ctrl/⌘+Shift+Enter | run all cells (stops at the first that fails) |
| Ctrl/⌘+S | save |
| Ctrl/⌘+K | commands: run any action by name, open a notebook, go to a heading or named cell |
| Ctrl/⌘+Shift+F | find and replace in every cell |
| Shift+Alt+F in a SQL cell | format its SQL |
| ↑ / ↓ on the first or last line | go to the cell above or below |
| Ctrl/⌘+Z outside a cell | undo deleting a cell (again for the one before) |
| Escape | show a Markdown cell you are editing |
| Enter on a Markdown cell | edit it |
| ? | list these keys |

**Keyboard shortcuts** in the **⋯** menu lists them too.

### Running

While a query runs, its cell's border pulses blue and the cell shows the time. **Stop** (■) ends the query.

The cells of a page run one at a time, in the order you ran them. A cell waiting for another shows **Queued**; its
Stop takes it out of the queue without touching the query that is running. **Run all** during a run waits its turn.
When Run all stops at a cell that fails, it says which and moves to that cell. Closing or reloading the page stops
its queries.

A Markdown cell that is shown, not being edited, has no border or tint, so it reads as part of the page. It gets them
back while it is selected or being edited.

### An open transaction

When a cell runs `BEGIN` and no cell has ended the transaction, the header says **Transaction open**. Until it is
committed, only the notebook's session sees its changes, and they are lost if the server stops or the session restarts.
Click it for **Commit**, which keeps the changes, and **Roll back**, which undoes them; both are in Commands too.

It says **Transaction failed** when a statement failed in the transaction. The database then refuses every query until
the transaction is rolled back, and **Roll back** does that.

### Restart the session

**Restart the session…** in the **⋯** menu gives the cells a new connection, without stopping the server. It is the way
to check that a notebook works from its first cell on, or to get out of a setting or a transaction you no longer want.

- What the cells set up is gone: `SET`, `USE`, temporary tables and the views of [named cells](#named-cells). Changes
  in a transaction that wasn't committed are rolled back.
- The database stays as it is, with its tables, attached databases and connections, also when it is in memory.
- Queries that run or wait end, as with Stop.
- The results shown stay, marked [out of date](#out-of-date-results). Rows that weren't read yet are gone; run the cell
  again to see them.

**Restart and run all** then runs every cell from the top. All the notebooks and tabs you have open on one server use
the same session, so a restart is for all of them.

### Named cells

**+ name** in a SQL cell's header names its result. Later cells read its rows with `FROM name`, as a table, and the
editor completes the name and its columns. When the cell runs, its last statement (a query) becomes a temporary view
of that name, after the statements before it have run, so it may read a table they made. A view runs its query each
time it is read, so `random()` or `now()` give new values each time.

- Run the named cell before the cells that read it. Run all runs them in order.
- Renaming the cell, or clearing its name, drops the old view at its next run.
- A name is letters, digits and `_`, not starting with a digit, and belongs to one cell.
- The **Tables** panel shows the views under `temp.main`. The notebook file keeps the names.

**Run this and the cells that read name**, in the cell's ⋯ menu or in Commands (Ctrl/⌘+K), runs a named cell, then
the cells whose SQL reads its name (`FROM name`, `JOIN name`), and the cells that read those in turn. Each runs after
the cells it reads, wherever it sits in the notebook: if `t2` and `t3` read `t1`, and another cell joins `t2` and
`t3`, that cell runs last, even when it is above them. Cells that depend on nothing between them keep the notebook's
order. After a named cell has run, its header offers **Run the N cells that read it**, which runs the same cells
without it. Changing an input, and **Run the cells that are out of date**, run their cells in this order too. A cell that reads a named cell that has
not run since the page opened fails with "does not exist". It then says which cell that is, with **Run it, then this
cell**.

### Expectations

**+ expect** in a SQL cell's header says what its result should be, which turns a notebook into a set of data checks:

- **rows** compared with a whole number: `rows = 0` for a query that finds the rows breaking a rule (orders with no
  customer, negative amounts, duplicate keys), `rows ≥ 1` for a table that mustn't be empty;
- **first value**, the first column of the first row, compared with a number or text: `value ≥ 1000` for a
  `SELECT count(*)`, `value = ok` for a status. For a statement it is what the statement did (the rows it changed).

The comparisons are `=`, `≠`, `<`, `≤`, `>` and `≥`. A value is compared as a number when it and the value expected
both read as numbers (`1e9` too), else as the text the result shows (a date as `2026-12-13`); NULL and no rows never
match.

The server checks it each time the cell runs, and the line above the result says how it went: `✓ Expected rows = 0: 0
rows.` or `✗ Expected rows = 0, but there are 3 rows.` A result that doesn't hold fails the cell, so **Run all** stops
there, and so do `--run` (exit code 1) and a [scheduled run](#scheduled-runs), which calls its webhook. To count the rows
of a result longer than its first page, the server reads it to its end as it keeps a result when another cell runs,
within the same [limits](#limits): a result cut by them gives only a least number of rows, and an expectation that
number can't settle fails, saying so. The rows stay there for the table to scroll through.

The file keeps it on the cell: `"expect": { "of": "rows", "op": "=", "value": "0" }` (`of` is `rows` or `value`;
`op` one of `=`, `!=`, `<`, `<=`, `>`, `>=`). Reports, from the page or `--run --report`, show the line too.

### Out of date results

A result older than what it reads says so on its line: **Out of date**, with the reason and **Run again**. The rows
under it are dimmed. A result is out of date when:

- its SQL was edited since it ran;
- a named cell it reads (or one that cell reads) ran with other SQL since;
- an input it reads (directly or through a named cell) changed since;
- the [session was restarted](#restart-the-session) since.

Changing an input runs its cells again, so they are out of date only when that run stopped before them. A named cell
run again with the same SQL leaves its readers as they are. Changes to tables (an `INSERT` in another cell) are not
tracked. **Run the N cells that are out of date** in Commands (Ctrl/⌘+K) runs them all, in order.

### Inputs

An **Input** cell holds a value that SQL cells read as `$name`, for example `WHERE region = $region`. Its header
has its name (a new one is `input1`, selected so you can type over it) and its kind:

- **Text**, **Number**, **Date** or **True or false**;
- **Choice from a query**: the values of the first column of a query you write
  (`SELECT DISTINCT region FROM sales ORDER BY 1`), at most 1000. **Read** reads them again. The value has the type
  of that column.

Changing the value (Enter, leaving the field, or picking a choice or a date) runs again the cells that read `$name`,
and the cells that read their names in turn; the header says how many. An empty number, date or choice is NULL. If
you change a value while Run all (or another list of cells) is running, its cells run with the new value when that
ends. **Run the cells that read inputs** in Commands runs every cell that reads an input.

In a SQL cell, typing `$` offers the inputs' names, with their kinds and values. Hovering over `$name` shows its value,
or that no input has that name. A cell that reads `$name` when there is no input of that name says so, with **Add an
input $name**, which opens the Inputs panel's form with the name filled in and the kind the SQL suggests (a number
in arithmetic or a `LIMIT`, a date before `::DATE` or an interval, text otherwise).

#### The Inputs panel

**Inputs**, the first tab of the panel on the right, lists every input of the notebook as a card: its label, its
`$name`, its kind, its value to set, a help line, and how many cells it runs when it changes. A card under the pointer
outlines the cells that read it. **Run the cells that read a changed input**, at the bottom, can be turned off to
set several inputs before running (Run all then runs with them); the browser remembers it.

**+ New input** opens a form: the name, a label, the kind, the value (for a choice, the query of its values), for a
number the smallest and largest value it takes, and a help line. An input made there shows in the panel alone,
unless **Also show it as a cell in the notebook** is ticked. The **⋯** of a card changes it, shows it as a cell (or
goes to its cell), or deletes it; an input cell's **⋯** has **Show in the Inputs panel only**. A notebook with inputs
in the panel alone opens with the panel on them. A number out of its range is refused, in the panel, in its cell and
in `--set`.

Each run sets every input as a variable of the connection (`SET VARIABLE "name" = value`), and `$name` reads it as
`getvariable('name')`. The value goes in as a typed literal, never as SQL text. `$name` inside a string, a quoted
name or a comment is left as it is. A named cell that reads an input makes a view that reads it too, so the cells
that read the view follow the input. A plan and an export read the inputs as a run does. The notebook file keeps each
input's name, kind and value.

### Run another notebook

A **run cell** (**+ Run notebook**, or **Add a cell that runs another notebook** in Commands) runs another notebook
from the same folder: its SQL cells, in order, on this notebook's connection. What they create stays for the cells
below: tables, and the views of their named cells. So one notebook that prepares data can be shared by several that
read it. Pick the notebook in the cell; **Open** opens it in place of this one.

It is laid out as a SQL cell: the run button at the left, then the notebook it runs and when it last ran. A box below
lists the inputs of that notebook, if it has any:

- an input left empty keeps the value saved in that notebook;
- an input given a value runs with it;
- `$name` gives it the value of this notebook's input `name`, and changing that input runs the run cell again.

The run button, Shift+Enter or Ctrl/⌘+Enter runs it, and Run all runs it in its turn. It then says how many cells
ran and which views the cells below can read; **The cells it ran** lists each with its time. The first cell that
fails stops the run: the run cell says which cell of which notebook failed, and where, with a button to open that
notebook. Run all stops there too. **Stop** ends the run.

A run cell in the notebook it runs runs its own notebook in turn, at most 8 deep. A notebook that runs itself, or the
notebook that runs it, is refused before anything runs.

The other notebook runs on the database open now, whichever database it was saved with. Its inputs are variables of
the same connection: an input of the same name in both notebooks is one variable, set by whichever ran last.

### Commands, formatting and find

**Commands** (Ctrl/⌘+K, or the notebook's **⋯** menu) lists what the page can do by name, with its keys: run all,
save, find, a new or renamed notebook, add a cell, run or format the current cell, the sidebar, the theme, the keys.
It also lists the other notebooks, to open one, and the outline's headings and named cells, to go to one. Type words
of a name to narrow the list; ↑ and ↓ pick, Enter runs, Escape closes.

**Format SQL** (Shift+Alt+F, or the cell's **⋯** menu) lays out a cell's SQL: keywords in capitals, each clause
(`SELECT`, `FROM`, `WHERE`, `GROUP BY`, a join, ...) on its own line, a long select list one item per line, long
conditions one `AND` or `OR` per line, subqueries and CTEs indented, a blank line between statements. Strings, quoted
names, comments and your names are left as they are; a keyword used as a name or function (`range`, `left(s, 2)`)
keeps its case. Ctrl/⌘+Z undoes it. SQL it can't lay out without changing its meaning is left alone, and the header
says so.

**Find and replace** (Ctrl/⌘+Shift+F, or the notebook's **⋯** menu) searches the text of every cell, SQL and
Markdown, and says how many matches there are in how many cells. Enter goes to the next match (opening a folded SQL
or Markdown cell to show it), Shift+Enter to the one before; **Aa** matches case. The chevron shows **Replace**, for
the match shown, and **Replace all**. Ctrl/⌘+Z in a cell undoes the replacements in it. Escape closes the bar.

### Errors

An error underlines its place in the cell and gives the line and column. When the error suggests a name ("Candidate
bindings", "Did you mean"), a **Use** button puts that name in place of the one it didn't know.

## Results

### The table

The **Table** tab shows the rows, ten at a time to start. Drag the handle under the table to make it taller (or focus
it and use the arrow keys); double-click the handle to fit the rows. The cell keeps that height when it runs again.
When columns are out of view, a shadow marks that edge and the line above says "(scroll →)".

On the Table tab, one bar sits over the table: the tabs, then **Filter rows**, then the icons of **Columns**, **Copy**
and **Export** on the right. On the Chart and Plan tabs, the tabs and **Export** have a row of their own.

Each column shows its type, and NULL is shown in italics. DOUBLE and REAL columns show the same number of decimals on
every row (as many as the values need, rounded to 12 significant digits), with thousands grouped (`3,151,307.81`);
DECIMAL is grouped too. Hover to see the full value. Other values show as the shell shows them. A small result's
table is only as wide as its columns. After a run, the cell's header says when it ran.

Only the rows and columns in view are drawn, and more rows are fetched as you scroll, up to 200,000. Past that,
**Load more** fetches the next ones, so dragging the scrollbar to the end doesn't load millions of rows into the
browser.

**Filter rows** keeps the rows that contain what you type (case doesn't matter), in any column or in the one you pick
at the end of the box. NULL never matches. Escape clears the filter. When the page has all the rows of the result, it
filters them at once. When the result has more rows than the page has read, the query runs again, filtered, so it
finds every matching row; the line under the table says so. Values are matched as text, as `CAST(x AS VARCHAR)`
writes them, which can differ from what the grid shows for a few types (the digits of a DOUBLE, for example). The
result of a statement that is not a query is filtered in the page only.

**Sort**: click a column's name to sort by it, again to reverse, and a third time for the result's own order. NULL is
last either way. When the page has all the rows, they are sorted in the page and the row numbers stay those of the
result. Otherwise the query runs again, sorted (and filtered, if there is a filter), and the row numbers are those of
the sorted rows. Such a result stays this way until you clear the filter and the sort, which runs the query once more
as it was. Only the cell's last statement runs again, not the ones before it.

**Column widths**: drag the right edge of a column's header to resize it, and double-click it to fit the values.

**Select and copy**: click a value to select it. The arrow keys move, Ctrl/⌘+C copies the value in full, and Enter
(or a double-click) opens it under the table, with JSON pretty-printed; Escape closes it. Shift+click, or Shift and
the arrow keys, select a range of cells, which Ctrl/⌘+C copies as tab-separated text that pastes into a spreadsheet as
cells (a value with a tab, a line break or a quote is quoted; NULL is empty). **Copy** above the table copies every
row shown, with the column names, as tab-separated text or as a Markdown table (at most 100,000 rows).

**Columns** hides the columns you don't need. A hidden column isn't drawn, copied, filtered on or put in a report,
and a badge on the button says how many are hidden. With more than five columns, the menu has **Find a column**;
**Show all** brings them back. The notebook file keeps which columns are hidden, by name.

**Column profile**: the small bars beside a column's name open its profile under the table: the number of rows, NULLs
and distinct values, the smallest and largest, the mean of numbers, and how the values are spread (a histogram of 20
bars for numbers with many values, else the most common values with their counts). It is of the rows loaded, or of
those the filter keeps.

Every cell's result can be scrolled to its end, also after other cells ran. The notebook has one connection, which
is inside a query until its rows have all been read, so running another cell (or a plan, or an export) first reads
the rest of the open result and keeps it: in memory up to 256 MB for all results together, then in a file of its
own. That wait is at most 5 seconds, and a result keeps at most 1 GB in its file; past either, it keeps the rows it
has, and scrolling past them says how many it kept and asks you to run it again for the rest. **Stop** on the cell
that waits cuts the result it waits for, too. Running a cell again, clearing it or deleting it lets its last result
go, and the notebook keeps the last 64 results read.

### Charts

The **Chart** tab draws a chart of the cell's result:

- **X**: the column across. Dates and times make a time axis; text makes categories.
- **Y**: one or more number columns. To start, it picks the first number column that isn't a key (`id`, `..._id`).
- **Split by**: a text column; each of its values gets its own series.
- **Aggregate**: what to do with rows that share an x: sum, avg, count, min, max, or none (every row a point). It
  starts as sum when x repeats.
- **Chart**: column, bar, line, area, scatter or pie; auto picks a line for dates and columns for text. A pie has
  one Y column and no split.
- **Stack**: for column, bar and area charts with two or more series: side by side, stacked, or 100% stacked (each x
  split into its shares of the total).

When the page has all the result's rows, it draws the chart from them. When it doesn't (the result is larger than
the rows loaded), the database works the chart out of every row: it runs the cell's last statement again, with its
inputs and the table's filter and sort, grouped by x (and by the split column) with the aggregate picked, and the
line under the chart says "Charted from all N rows of the result". The result you scroll stays as it is. With
aggregate none (every row a point), the chart is of an even sample of 50,000 rows, in the result's order. A split
chart has a series for each of the first 12 values of the split column that come, and the database gives at most
100,000 values of x; the line under the chart says when it left some out. A notebook opened with saved results isn't
run again to chart them: their chart is of the rows saved.

A series shows at most 5,000 points, evenly sampled, and a category axis its first 200 values; the line under the
chart says when.

The notebook file keeps the tab a cell has open (Chart or Plan) and the chart you set up, so the cell shows them again
when it runs after you open the notebook. If the result no longer has the columns the chart was set up for, the cell
shows the suggested chart instead.

### Plans

The **Plan** tab shows the plan of the cell's last statement. **Explain** shows the plan; **Explain analyze** runs
the statement again and shows the time and rows of each step.

### Export

**Export** saves the whole result of the cell's last statement as CSV (with a header), Parquet or JSON lines
(`.jsonl`). It runs the statement again with `COPY`, so it isn't limited to the rows on screen.

Only a query (`SELECT`, `FROM`, `VALUES`, `WITH`, `SHOW`, `DESCRIBE`, `SUMMARIZE`, `PIVOT`) has rows to export, chart
or explain analyze. A statement such as `INSERT` shows its row count.

## Data files

Drag a CSV, TSV, Parquet or JSON file from your desktop onto the page. It is copied into the notebook folder, and a
new cell after the current one queries it (`SELECT * FROM 'sales.csv' LIMIT 100`) and runs. The browser gives the
page the file's contents, not where it is on disk, so the notebook keeps a copy beside it and finds it wherever the
notebook is opened.

Dropping the same file again uses the copy that is there; another file with the same name is saved as
`sales-2.csv`. A file in the folder is never overwritten. The largest file you can drop is 4 GiB. For larger files, or
to read a file where it is, write its path in a cell.

### Connections

Files in cloud storage and behind web servers are read by their URL, as `SELECT * FROM 's3://sales/2026/*.parquet'`,
`FROM 'az://lake/orders.csv'` or `FROM iceberg_scan('s3://lake/orders')`. The **Connections** section of the panel on the right
keeps the credentials they need:

| Kind | URLs | Credentials |
|---|---|---|
| Amazon S3, and S3-compatible storage (MinIO, Ceph) | `s3://` | an access key (with a region, an endpoint, a session token), or the AWS credential chain (environment, `~/.aws`, SSO, instance role) |
| Cloudflare R2 | `r2://` | an account ID and an access key |
| Google Cloud Storage | `gs://`, `gcs://` | an HMAC key |
| Azure Blob Storage | `az://`, `azure://`, `abfss://` | a connection string, the Azure credential chain (`az login`, managed identity, environment), or a service principal |
| HTTP(S) | `https://`, `http://` | a bearer token |

**Add** asks for a name, the kind and its credentials, and the URLs it is for (`s3://sales/`): a URL uses the
connection whose URL is the longest start of it, and a connection with none is for every URL of its kind. **Check a
URL**, in the same form, says which connection a URL would use and lists the first files there.

A connection is a persistent secret of the database (`CREATE PERSISTENT SECRET`), kept in a file of its own under
`~/.pintaildb/stored_secrets` (the `secret_directory` setting), readable by you alone. So it works for every notebook,
for `--run` and scheduled runs, and in the shell and Python, and a secret made with SQL shows in the list too. Secret
values are never sent back to the page: the list shows them as `redacted`. Removing a connection removes it for all of
them.

The notebook file keeps only the names of the connections it uses (the box by each one; a new connection is ticked for
the open notebook): `"connections": ["sales_s3"]`. Opened on a machine that lacks one, the section shows it as **not set
up here**, with **Set up** to add it under that name; `--run` stops before the first cell and says which ones are
missing (exit code 1). A `CREATE SECRET` written in a SQL cell works too, but is saved in the notebook file with its
credentials: use the Connections section for anything you will share or commit.

## Tables and completion

**Tables**, the second tab of the panel on the right (the first is [Inputs](#the-inputs-panel)), lists the tables
and views with their columns. The button beside **⋯** (or **Show the tables** in Commands) shows the panel and **✕** hides
it; the browser remembers that, and which tab. In a window narrower than 1100 pixels the panel is a drawer over the
cells, closed with Escape or a click beside it. To have the inputs, tables and connections in the sidebar, choose
**Layout: Data in the sidebar** in the **⋯** menu: **Data** at the top of the sidebar then shows them, and **Files** the
notebooks. Type in **Find a table or
column** to filter by name.

- A table shows its row count as the catalog keeps it (`1.2K rows`; hover for the exact count) and, opened, its
  comment.
- Each column shows its type, **PK** when it is part of the primary key, **UQ** when it is part of a unique key, and,
  when it has them, `not null`, its default and its comment.
- The bars beside a column profile it: rows, NULLs, about how many distinct values, the smallest and largest, the mean
  of numbers, and a histogram or the most common values. A table of more than 10 million rows is profiled from a
  sample of one million rows, and says so.
- Tables are sorted by name, ignoring case. With more than one schema, each has its own heading.
- Click a name to put it in the cell you are editing, or **Query** to add a cell that selects the table's first 100
  rows and runs it.
- The eye beside a table or view shows its first 10 rows in a box beside the list, without adding a cell. Escape or a
  click elsewhere closes it.
- The bin at the right of a table or view drops it from the database (`DROP TABLE` or `DROP VIEW`), after asking:
  **Drop** drops it, **Cancel** or Escape keeps it. If the database refuses (another table's foreign key points at
  it, or the database is read-only), the panel says why and keeps the table. A view that reads a dropped table stays,
  and fails when it is read. The views of named cells have no bin: the cell makes them again when it runs.
- Temporary tables and views are at the end, under **temporary · this session**. They are the notebook's own, so they
  have no eye and no profile, which are read outside its session; a temporary view is listed without its columns,
  unless it is a named cell's.
- The list is read again after each run, or with **Refresh**. A table made in a
  [transaction that is still open](#an-open-transaction) shows once it is committed.

Each section of the sidebar (Notebooks, Outline, Connections) folds by its heading; the browser remembers which are folded.

As you type, the editor offers table names, column names (after `t.`, the columns of `t`), SQL keywords (in
capitals), and every function `pintaildb_functions()` lists: scalar, aggregate and window functions, macros, table
functions such as `read_csv` and `range`, and pragmas.

## Reports

**Export as a report…** in the notebook's **⋯** menu (or in Commands) saves the notebook as one file to read
elsewhere:

- **HTML**: one file that opens offline in any browser and prints well. It has the Markdown, rendered; each SQL
  cell's code; the first rows of its result, with the column types; its chart, when its Chart tab is open (drawn in
  the light theme); and each input's value, also listed under the title. The file holds no script and loads nothing.
- **Markdown**: the Markdown cells as written, SQL in fenced code blocks, results as Markdown tables; no charts.

The report shows what the cells show now. A cell that has not run says so, and one that failed shows its error.
**Run all cells first** runs them before the report is made. You choose whether to include each cell's SQL (turn it
off for readers who only want the results) and how many rows of each result (10 to 1000; the line above each table
says out of how many). The file is made in the page and downloaded as the notebook's name with `.html` or `.md`.

## Run a notebook from the command line

`--run` runs a notebook's cells in order with no browser, then stops: for a report made on a schedule, or a check in
CI. It runs them as **Run all** does: inputs are set first, a named cell's view is made for the cells after it, and a
run cell runs its notebook. It prints a line per cell (its rows, or what a statement did, and how long it took).

Take this notebook, `sales.pnb`, with a Markdown cell, an input `$region`, and three SQL cells, the second one named
`picked`:

```json
{
  "format": "pintaildb-notebook/2",
  "database": ":memory:",
  "cells": [
    { "id": "a1", "kind": "markdown", "source": "# Sales by region" },
    { "id": "a2", "kind": "input", "source": "north", "name": "region", "input": { "type": "text" } },
    { "id": "a3", "kind": "sql", "source": "CREATE TABLE sales AS SELECT * FROM (VALUES ('north', 10), ('south', 20), ('north', 5)) t(region, amount)" },
    { "id": "a4", "kind": "sql", "name": "picked", "source": "SELECT region, sum(amount) AS total FROM sales WHERE region = $region GROUP BY region" },
    { "id": "a5", "kind": "sql", "source": "SELECT total * 2 AS doubled FROM picked" }
  ]
}
```

```bash
pintaildb notebook sales.pnb --run
```

```text
cell 3: Done · 3 rows changed, 2 ms
cell 4 (picked): 1 row, 3 ms
cell 5: 1 row, 5 ms
Ran 3 cells in 17 ms.
```

The first cell that fails stops the run, and the exit code is 1; otherwise it is 0. With a typo in the last cell
(`totl` for `total`):

```text
cell 3: Done · 3 rows changed, 4 ms
cell 4 (picked): 1 row, 3 ms
cell 5: failed: Referenced column "totl" not found in FROM clause!
Candidate bindings: "total" (line 1, column 8)
Stopped at cell 5 after 14 ms.
```

The options that go with `--run`:

| Option | What it does |
|---|---|
| `--set NAME=VALUE` | the value of input `$NAME`, in place of the one saved in the notebook; give it once per input |
| `--report FILE` | write what the cells show, as **Export as a report…** does: HTML (`.html`) or Markdown (`.md`) |
| `--rows N` | the most rows of each result in the report, 1 to 1000 (default 50) |
| `--no-sql` | leave each cell's SQL out of the report |

```bash
pintaildb notebook sales.pnb --run --set region=south --report sales.md
```

```text
cell 3: Done · 3 rows changed, 19 ms
cell 4 (picked): 1 row, 3 ms
cell 5: 1 row, 4 ms
Ran 3 cells in 33 ms.
Wrote sales.md.
```

The report is written even when a cell fails: it shows the error, and the cells after it as not run. Each result's
line says how many rows it had, since the run reads every result to the end. A cell that shows its **Chart** tab has
its chart in an HTML report: the chart you set up (or the one the tab suggests), of every row of the result, as the
database works it out, with a line under it saying how many rows it charted. The notebook draws it itself, without a
browser, so it looks close to the chart in the page but not exactly the same. A Markdown report has no charts. The
database is the one the notebook was saved with, or the one you give on the command
line, as when you open the notebook in the browser.

### A notebook as a step of a pipeline

Three more options make a notebook something another program calls with inputs and reads the results of, as a
function: a step of a pipeline (Airflow, make, a shell script) that takes its parameters from a file and leaves its
results as files.

| Option | What it does |
|---|---|
| `--set-file FILE` | the inputs' values from FILE, a JSON object: `{"region": "south", "year": 2026}`. A `$` before a name may be left in; numbers and booleans are taken as their text, `null` as no value. `--set` gives a value over the file's |
| `--output DIR` | when every cell ran, write the result of each named cell to DIR as `NAME.parquet`: every row, with the columns' types. DIR is made when it isn't there; files of the same names are replaced |
| `--output-format F` | the files' format: `parquet` (the default), `csv` (with a header) or `json` (JSON lines, `NAME.jsonl`) |
| `--json` | print a summary of the run on stdout as JSON, the lines a cell on stderr |

```bash
echo '{"region": "south"}' > inputs.json
pintaildb notebook sales.pnb --run --set-file inputs.json --output out --json > run.json
```

```json
{
  "notebook": "sales.pnb",
  "status": "ok",
  "started": "2026-12-13T09:00:00Z",
  "ms": 31,
  "inputs": { "region": "south" },
  "cells": [
    { "cell": 3, "kind": "sql", "status": "done", "summary": "Done · 3 rows changed" },
    { "cell": 4, "kind": "sql", "name": "picked", "status": "rows", "rows": 1 },
    { "cell": 5, "kind": "sql", "status": "rows", "rows": 1 }
  ],
  "outputs": [{ "name": "picked", "file": "out/picked.parquet", "format": "parquet", "rows": 1 }]
}
```

A cell's `status` is `rows`, `done` (a statement), `failed` (with its `error`) or `not run`; a cell with an
[expectation](#expectations) has `expect` (`status` `pass` or `fail`, and its `text`). A run that fails has `"status":
"failed"`, `failed_at` (the cell's number) and `error`, and writes no outputs, so a step after it never reads half a
run's files; the exit code is 1. `report` and `run` give the report written and the [history](#scheduled-runs) folder.

## Scheduled runs

A notebook can run on a schedule, with a history of its runs and a webhook called when one fails.

**Give it a schedule.** In the page, the notebook menu's **Schedule…** takes a cron line, in UTC: minute, hour, day of
the month, month, day of the week. A field is `*`, a number, a range `1-5`, a list `1,15`, any of these with a step
(`*/15`, `9-17/2`); months and days can be named (`jan`, `mon`), and Sunday is 0 or 7. When both the day of the month
and the day of the week are given, either one matching is enough, as in cron. `@hourly`, `@daily`, `@weekly`,
`@monthly` and `@yearly` work too. The line is kept in the notebook file as `"schedule": "30 6 * * mon-fri"`, so you can
also write it there. **Save as** and **New** make notebooks with no schedule.

**Run the scheduler.** `pintaildb notebook schedule` runs the notebooks of a folder (and its subfolders, three deep)
when their schedules say, until you stop it. Run it where it can keep running: a terminal, a systemd or launchd
service, a container.

```bash
pintaildb notebook schedule reports/ --webhook https://hooks.slack.com/services/...
```

```text
Running the scheduled notebooks of /srv/reports (times in UTC; 2 now); history in /srv/reports/.pintaildb-runs. Ctrl-C stops.
  daily.pnb  0 6 * * *  next: 2026-12-14 06:00 UTC
  team/checks.pnb  */30 9-17 * * mon-fri  next: 2026-12-14 09:00 UTC
2026-12-14 06:00 UTC: running daily.pnb
cell 2: 3 rows, 12 ms
Ran 1 cell in 15 ms.
Changed since the last run: cell 2 (2 → 3 rows).
Recorded the run in /srv/reports/.pintaildb-runs/daily/20261214T060000Z.
2026-12-14 06:00 UTC: daily.pnb ran
```

It reads the folder each minute, so a schedule you add, change or remove counts from the next minute. Notebooks due at
the same minute run one after another, each as `--run` runs it, on the database it was saved with; a minute that
passes while runs take long is skipped, and the log says so. A schedule it can't read is named once, with why.
`--list` prints the scheduled notebooks and when each runs next, and stops.

| Option | |
|---|---|
| `--history DIR` | where runs are recorded; default `DIR/.pintaildb-runs` in the notebook folder (hidden from the notebook list) |
| `--keep N` | the most runs of each notebook to keep, default 100 |
| `--webhook URL` | the URL to call when a run fails (below) |
| `--rows N`, `--no-sql` | as for `--report`: the rows of each result in a run's report and snapshot, and its SQL left out |

**The history of runs.** Each run gets a folder of its own, `<history>/<notebook>/<UTC time>/`:

- `run.json`: when it started, how long it took, `ok` or `failed` (with the cell and the error), the inputs' values,
  and each SQL or run cell's outcome: its rows, its statement's summary, or its error;
- `report.html`: the report `--report` would write;
- `cell-N.csv`: a snapshot of each result, its first rows (`--rows`) as CSV.

Each run is compared with the one before: a result whose snapshot or number of rows changed is marked `"changed":
true` in `run.json`, and the run's last lines say which. Compare two runs' snapshots with any diff tool. Only the newest
`--keep` runs of a notebook are kept.

`--run` records a run the same way when you give it `--history DIR`, for a notebook you run from your own scheduler
or from CI:

```bash
pintaildb notebook daily.pnb --run --history runs/ --webhook https://example.com/hook
```

**Webhooks.** With `--webhook URL` (http:// or https://), a run that fails sends a POST with JSON, and so does the
first run without errors after one that failed (that needs a history to know). The `text` line is what Slack,
Mattermost and Teams incoming webhooks show; the rest is for your own tools:

```json
{ "text": "PintailDB notebook daily.pnb failed at cell 2: Binder Error: ...", "status": "failed",
  "notebook": "daily.pnb", "started": "2026-12-14T06:00:00Z", "ms": 15, "cell": 2, "error": "Binder Error: ...",
  "run": "/srv/reports/.pintaildb-runs/daily/20261214T060000Z" }
```

`"status": "recovered"` has no `cell` or `error`. A webhook that fails, or doesn't answer in 10 seconds, is reported
on the log and doesn't change the run's outcome. The URL is given on the command line, not kept in the notebook: a
webhook URL is a secret, and notebook files go into git.

## Notebook files

**New** saves a notebook to a `.pnb` file in the notebook folder. A name like `reports/q1` creates the folder too
(`.pnb` is added).

Edits are saved a second after you stop typing, so the header shows a **Save** button only when a save failed
(Ctrl/⌘+S saves at any time). Click the title to rename the notebook in place (Enter renames, Escape cancels), or to
give an Untitled notebook a file. The **⋯** menu has **Save as…** (a copy under a new name, which stays open),
**Rename…** and **Delete…**. When the notebook has inputs, Save as lists them, so you can give the copy other values
(a "north" and a "south" copy of one notebook); the copy then runs the cells that read the inputs you changed.

The sidebar lists the folder's notebooks, newest first: each with its name, its folder and how long ago it changed;
hover for the full path. It reads the folder again when you come back to the page, every half minute, and when you
click ↻, so notebooks made elsewhere show up.

### The file format

A `.pnb` file is JSON:

```json
{
  "format": "pintaildb-notebook/2",
  "database": "sales.db",
  "cells": [
    { "id": "a1", "kind": "sql", "source": ["SELECT 42"], "collapsed": { "output": true } },
    { "id": "b2", "kind": "sql", "source": ["SELECT day, sales", "FROM t"], "name": "daily",
      "view": { "tab": "chart", "chart": { "x": 0, "y": [1], "aggregate": "sum", "kind": "line", "of": "day\u0000sales" } } },
    { "id": "c3", "kind": "input", "source": ["north"], "name": "region",
      "input": { "type": "choice", "sql": "SELECT DISTINCT region FROM t", "of": "text" } }
  ]
}
```

- `schedule`, when there is one, is when `pintaildb notebook schedule` runs the notebook: a cron line in UTC
  ([Scheduled runs](#scheduled-runs)).
- `connections`, when there are some, are the names of the [connections](#connections) the notebook reads with;
  their credentials are never in the file.
- `database` is the database the notebook was saved with: a path relative to the notebook's folder, an absolute
  path, or `:memory:`. Opening the notebook alone opens that database. Saving keeps it, even when the session has
  another database open; a banner says so, and **Use this database** changes it to the open one.
- A cell's `kind` is `sql`, `markdown`, `input` or `run`, and `source` is its text as a list of its lines. A file
  can also give it as one string, as notebooks of format `pintaildb-notebook/1` (PintailDB 0.1.2 and before) do;
  this version reads those and saves them as `/2`. A version before this one can't open a `/2` notebook.
- `collapsed` says what is folded (`source`, `output`); it is left out when nothing is.
- `view` is the tab and chart the cell shows: columns by their position in the result, `of` the column names they were
  picked for, and `hidden` the names of hidden columns. It is left out when the cell shows its table as at first.
- `name` is the name later cells read the result by.
- `expect` is what the cell expects of its result ([Expectations](#expectations)); left out when it expects nothing.
- An input cell's `source` is its value, `name` the `$name` SQL reads it as, and `input` its kind (`type`: `text`,
  `number`, `date`, `boolean` or `choice`; for a choice, its `sql` and the type `of` its values). `input` may also
  give its `label` and `help` in the Inputs panel, a number's `min` and `max`, and `"panel": true` for an input shown
  in the panel alone. PintailDB 0.1.3 and before ignore these and show the input as a cell.
- A run cell (`"kind": "run"`) has the path of the notebook it runs, in the folder, as its `source`, and in `args` the
  values it gives that notebook's inputs, by name (`{"region": "south"}`, or `{"region": "$where"}` for this
  notebook's `$where`). `args` is left out when it gives none.

### Saved results

Results are not saved in the file, unless you turn on **Save results in the file** in the **⋯** menu (or in
Commands). Then the file keeps each SQL cell's result as it shows: its first rows (at most 1,000, fewer when they are
wide: 512 KB per cell, 8 MB per notebook) or its error. The notebook opens with them shown, each saying when it ran
("saved Dec 9, 2026, 6:50 AM: the first 1,000 of 1,500 rows") until the cell runs again. A run is then a change to
save, like an edit. A result filtered or sorted by re-running the query isn't kept.

The rows are in the file as they are, so turn this off for a notebook you share whose results others shouldn't see.
In the file, `"results": true` is set, and each SQL cell's `output` holds the rows as an Arrow IPC stream in base64
(`arrow`), how many rows the result had (`rows`, `done`), whether it is a query's result, how long it took (`ms`) and
when it ran (`ran`); or the `error`.

### Changes on disk

If the file changes on disk while it is open (in an editor, say), the next save is refused, and the save state in the
header changes to **Changed on disk**, with three choices: **Reload it** (take the file's cells), **Keep mine** (your
cells replace the file's) or **Save mine as…** (your cells go to a new file, and that one is left as it is). It says
how many cells differ. If the file was deleted, you can save it again or close it.

A save that fails (because the notebook server stopped, say) is tried again, with a banner, and your edits are kept in
the browser meanwhile. The page asks before you leave a notebook, or close the tab, with edits that aren't saved.

### Earlier versions

Edits are saved as you type, so the notebook keeps earlier versions to go back to. **History…** in the **⋯** menu
lists them by time, and shows what changed since the one you pick, cell by cell. **Restore this version** makes the
notebook what it was then. The notebook as it is now is kept as a version first, so you can undo a restore the same
way.

A save keeps the version it replaces when:

- the last one kept is 5 minutes older, or the notebook was left alone for 5 minutes;
- the save drops a cell with text in it;
- someone else changed the file, and you chose to save over it.

All versions of the last day are kept, then the last one of each day, 200 at most for a notebook. They don't include
[saved results](#saved-results). The Untitled notebook has none: save it to a file to have them.

### Deleted notebooks

**Delete…** moves the notebook to the trash, and the message that says so has an **Undo**. **Trash**, under the list
of notebooks, shows what was deleted. **Restore** puts a notebook back with its earlier versions, under a free name
when another notebook has its name now. **Delete forever** removes it at once. After 30 days that happens by itself,
when the trash is opened or another notebook is deleted.

Versions and trash are files in `.pintaildb-notebook`, a hidden folder in the notebook folder. So they go where the
folder goes, and whoever can read the folder can read them, also a text you have since taken out of a notebook. Git
leaves the folder alone. To remove all versions and deleted notebooks, delete it.

### Notebooks in git

A saved notebook is laid out to diff well: each cell's source is a list of its lines, the keys come in the same order
every time, a cell keeps its id across saves, and a notebook saved with no change is the same file to the byte. So a
change to one line of a cell is a change to one line of the file.

`pintaildb notebook diff OLD NEW` shows what changed between two notebooks, cell by cell: cells added, removed or
moved, a changed source as a line diff, and the other parts of a cell that changed (its name, view, input, folds,
kept result) one line each. Its exit code is that of `diff`: 0 when they are the same, 1 when they differ, 2 when one
can't be read. `--color always|never|auto` colours the lines added and removed (auto: on a terminal, unless
`NO_COLOR` is set).

```text
--- a/sales.pnb
+++ b/sales.pnb
cell 2 (sql "SELECT region,"): changed
  view: none → {"tab":"chart"}
  @@ -1,4 +1,4 @@
   SELECT region,
  -  sum(amount)
  +  sum(amount) AS total
   FROM sales
   GROUP BY 1
cell 3 (sql "SELECT 3"): added
  +SELECT 3
```

To have `git diff`, `git log -p` and `git show` show notebooks this way, make it git's diff driver for `.pnb` files:

```bash
echo '*.pnb diff=pintaildb' >> .gitattributes
```

```bash
git config diff.pintaildb.command "pintaildb notebook diff"
```

### The Untitled notebook

A notebook not saved to a file yet (Untitled) is kept until you save it (**Save as…** in the header); the sidebar
lists it as **Untitled (unsaved)**. It is kept in your data folder:

| System | Folder |
|---|---|
| macOS | `~/Library/Application Support/pintaildb/notebook` |
| Linux | `~/.local/share/pintaildb/notebook` (or under `$XDG_DATA_HOME`) |
| Windows | `%APPDATA%\pintaildb\notebook` |

If only a `pintail/notebook` folder from an earlier version is there, the notebook goes on using that one.

Set `PINTAILDB_NOTEBOOK_DATA` to use another folder. Every notebook you start sees it, whatever its port, and a restart
doesn't lose it. Only you can read the folder, since the cells may hold what others shouldn't see. Without a home
folder, it stays in the browser.

The notebook keeps no list of the queries you ran: a notebook's cells are its record. (A `history.json` left in the
data folder by an earlier version is not read; you can delete it.)

### Outline

The sidebar's **Outline** lists the headings of the Markdown cells (`#` to `###`, not those in code blocks) and the
named cells, in order. Click one to go to its cell. As you scroll, the one at the top of the view is marked.

## Appearance

The status bar shows PintailDB's version and the notebook page's own.

The **⋯** menu in the header has the theme (System, Light or Dark) and the colour: **Teal** (the default), **Indigo**,
**Amber** (paper and brown ink) or **Contrast** (black and white), each with a light and a dark side. The browser
remembers both, and charts follow light or dark.

A cell has no box: its run button stands in the left margin with a line under it, and looks the same before and after it
runs. Each query sits in a box of its own, a step off the cell, and its result opens below on white (near-black at
night). One accent, teal unless another colour is chosen, marks what is picked or run: the run buttons, Run all, the selected cell's
line. Blue is for SQL keywords and a chart's first series. Amber marks what needs a look (a result out of date, a link to renew) and
red what failed. Every text colour has a contrast of at least 4.5:1 with its background.

## Security

- The notebook listens on 127.0.0.1 only, so other computers can't reach it, unless you start it with `--listen`.
- Every request needs the token from the printed link. The page keeps it for the browser tab and removes it from the
  address bar.
- Requests from other web sites are refused, including through DNS rebinding (the `Host` must be this machine, or an address with `--listen`).
- Markdown is shown with HTML turned off, so HTML in a notebook someone sent you is shown as text and never runs.
- An export is downloaded once, within two minutes, from a one-time link, and then deleted.
- Credentials given in the Connections section go to the database, which keeps them readable by you alone; the
  server never sends them back to the page, and leaves them out of its error messages.

The notebook can read and write whatever the database and SQL can (`COPY`, `ATTACH`, files you query). Open only
notebooks you trust, as you would run only SQL scripts you trust.

## A notebook for a team

`pintaildb-server` serves the notebook to its users when its configuration has a `[notebook]` section (see
[the server's notebook](server.md#the-notebook)). Each person logs in with their server user and password, or through
the single sign-on proxy in front of the server, and gets a kernel of their own on a database they may open. The
notebooks are one folder everyone shares, and so are their [earlier versions](#earlier-versions) and the trash. The status bar shows who is logged in, **Change database**, and **Log out**.
What differs from the notebook on your own machine:

- the database's limits and file sandbox apply: without the server's `external_access = true`, exports to a file and
  dropped data files are refused;
- nobody can stop the server from the page: **Log out** ends only your own session;
- the Connections section is not there: the server's operator sets up the credentials for remote data;
- `--run`, `diff` and `schedule` are commands of your own machine, on a copy of the folder.

## Limits

- A result whose rest takes more than 5 seconds or 1 GB to read is cut when another cell runs (see
  [Results](#results)).
- The browser keeps the rows it has loaded: a few million rows of a few columns take a few hundred MB.
- Charts are drawn from rows in the browser, at most 1,000,000 rows.
- A notebook is for one person at a time. Two browser tabs on one notebook see each other's saves as a change on
  disk.
