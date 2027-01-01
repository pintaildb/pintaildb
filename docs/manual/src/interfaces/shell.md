# The pintaildb shell

`pintaildb` is the command-line shell of PintailDB. You type SQL and dot commands (such as `.mode` or `.tables`), and
it prints each result as a table. It also runs SQL from the command line, from a file or from a pipe, so you can use it
in scripts. To get it, see [Install](../getting-started/install.md).

## Start the shell

Run `pintaildb` with no arguments to open a database in memory. Everything in it is gone when you quit.

```bash
pintaildb
```

```text
v0.4.2 (pintaildb)
Enter ".help" for usage hints.
```

In a terminal with colors, a picture of a pintail comes first. To leave it out, put `.startup_text version` (only the
version) or `.startup_text none` (nothing) into the file `.pintaildbrc` in your home folder.
Version 0.4.2 doesn't have this yet; it comes with a later version.

Type a statement and end it with a semicolon. A statement can span several lines: the shell runs it when you press
Enter after the semicolon, and until then you can [change all of its lines](#statements-of-several-lines).
Type `.quit` or `.exit`, or press Ctrl+D on an empty line, to leave.
Without the dot, `exit` and `help` only show which command to use. In an unfinished statement dot commands do not work: end it
with `;`, or drop it with Ctrl+C.

To work with a database file, give its name. The shell creates the file if it does not exist.

```bash
pintaildb shop.db
```

To open a file without changing it, add `-readonly`. Statements that write then fail:

```bash
pintaildb -readonly shop.db -c "INSERT INTO items VALUES (4, 'cup', 3.00)"
```

```text
Invalid Input Error: Cannot execute statement of type "INSERT" on database "shop" which is attached in read-only mode!
```

## Run SQL without the prompt

`-c` runs one command and exits. You can give `-c` more than once; the commands run in order. `-s` does the same as
`-c`.

```bash,run
pintaildb shop.db \
    -c "CREATE TABLE items (id INTEGER, name VARCHAR, price DECIMAL(6,2))" \
    -c "INSERT INTO items VALUES
            (1, 'pen', 1.50), (2, 'notebook', 4.25), (3, 'bag', 19.99)"
pintaildb shop.db -c "SELECT * FROM items"
```

```text
┌───────┬──────────┬──────────────┐
│  id   │   name   │    price     │
│ int32 │ varchar  │ decimal(6,2) │
├───────┼──────────┼──────────────┤
│     1 │ pen      │         1.50 │
│     2 │ notebook │         4.25 │
│     3 │ bag      │        19.99 │
└───────┴──────────┴──────────────┘
```

A second argument after the database name is run as a command too:

```bash,run
pintaildb shop.db "SELECT max(price) FROM items"
```

```text
┌──────────────┐
│  max(price)  │
│ decimal(6,2) │
├──────────────┤
│        19.99 │
└──────────────┘
```

`-f FILE` runs the SQL and dot commands in a file and exits:

```bash,run
echo "SELECT name, price FROM items ORDER BY price;" > report.sql
pintaildb shop.db -f report.sql
```

```text
┌──────────┬──────────────┐
│   name   │    price     │
│ varchar  │ decimal(6,2) │
├──────────┼──────────────┤
│ pen      │         1.50 │
│ notebook │         4.25 │
│ bag      │        19.99 │
└──────────┴──────────────┘
```

When the input is not a terminal, the shell reads SQL from it, so you can pipe SQL in or redirect a file:

```bash,run
echo "SELECT count(*) AS n FROM items;" | pintaildb shop.db
pintaildb shop.db < report.sql
```

```text
┌───────┐
│   n   │
│ int64 │
├───────┤
│     3 │
└───────┘
┌──────────┬──────────────┐
│   name   │    price     │
│ varchar  │ decimal(6,2) │
├──────────┼──────────────┤
│ pen      │         1.50 │
│ notebook │         4.25 │
│ bag      │        19.99 │
└──────────┴──────────────┘
```

### Errors and the exit code

The exit code is 1 when a statement failed, and 0 otherwise. With `-f` (and `.read`) the shell stops at the first
error. When it reads from a pipe it reports the error and goes on with the next statement, unless you give `-bail`:

```bash,run
printf "SELECT 1 AS a;\nSELEC 2;\nSELECT 3 AS c;\n" > bad.sql
pintaildb < bad.sql
```

```text
┌───────┐
│   a   │
│ int32 │
├───────┤
│     1 │
└───────┘
Parser Error: syntax error at or near "SELEC"
Did you mean "SELECT"?

LINE 1: SELEC 2;
        ^^^^^
┌───────┐
│   c   │
│ int32 │
├───────┤
│     3 │
└───────┘
```

With `pintaildb -bail < bad.sql`, the output stops after the error.

## Command-line options

```text
pintaildb [OPTIONS] [FILENAME [SQL]]
```

`FILENAME` is the database file; without it the database is in memory. An option can start with `-` or `--`.

| Option | What it does |
|---|---|
| `-c COMMAND`, `-s COMMAND` | run COMMAND (SQL or a dot command) and exit |
| `-f FILENAME` | run the commands in FILENAME and exit |
| `-cmd COMMAND` | run COMMAND, then go on reading input |
| `-init FILENAME` | run FILENAME in place of the init file |
| `-no-init` | don't run the init file |
| `-no-stdin` | exit after the options are processed, without reading input |
| `-readonly` | open the database read-only |
| `-safe` | start in safe mode (see [Safe mode](#safe-mode)) |
| `-bail` | stop at the first error |
| `-echo` | print each command before it runs |
| `-batch` | read input as from a script, even at a terminal |
| `-interactive` | read input as at a terminal, even from a pipe |
| `-box`, `-csv`, `-json`, `-jsonlines`, `-markdown`, `-html`, `-line`, `-list`, `-column`, `-table`, `-quote`, `-ascii` | set the output mode (see [Output modes](#output-modes)) |
| `-header`, `-noheader` | turn column headers on or off |
| `-nullvalue TEXT` | print TEXT for NULL (default `NULL`) |
| `-separator SEP` | the column separator in `list` mode (default `\|`) |
| `-newline SEP` | the row separator (default `\n`) |
| `-storage-version VER` | the storage compatibility version of the database file (default `v0.10.0`) |
| `-version` | print the version and exit |
| `-h`, `-help` | print the options and exit |

`pintaildb -help` prints this list.

## Dot commands

A line that starts with a dot is a command to the shell, not SQL. It takes no semicolon. `.help` lists all of them;
`.help PATTERN` shows the ones that match, and `.help -all PATTERN` adds the details of each.

### Output

| Command | What it does |
|---|---|
| `.mode MODE` | set the output mode (see [Output modes](#output-modes)) |
| `.headers on\|off` | show or hide column headers |
| `.nullvalue TEXT` | print TEXT for NULL |
| `.separator COL ?ROW?` | the column and row separators of `list` and similar modes |
| `.maxrows COUNT` | the most rows the default table shows (default 40; `-1` for all) |
| `.maxwidth COUNT` | the widest the default table may be, in characters (`0`: the terminal's width) |
| `.columns`, `.rows` | show each result with its columns as rows, or back to rows (the default) |
| `.last` | show the last result again, in full |
| `.thousand_sep SEP`, `.decimal_sep SEP` | separators for numbers in the default table |
| `.large_number_rendering all\|footer\|off` | write large numbers in words ("1.23 billion") in the default table |
| `.width NUM1 NUM2 ...` | minimum column widths in `column` mode |
| `.output ?FILE?` | send output to FILE, or back to the screen with no FILE |
| `.once FILE` | send the next result only to FILE |
| `.excel` | open the next result in your spreadsheet program |
| `.status on\|off` | print the rows and the time after each statement you type (default on) |
| `.timer on\|off` | print how long each statement took |
| `.changes on\|off` | print how many rows each statement changed |

### Database and schema

| Command | What it does |
|---|---|
| `.open ?OPTIONS? FILE` | close the database and open FILE (`--readonly`, `--new`) |
| `.databases` | list the attached databases and their files |
| `.tables ?PATTERN?` | draw the tables, with their columns and row counts |
| `.schema ?PATTERN?` | print the `CREATE` statements |
| `.indexes ?TABLE?` | list the indexes |
| `.import FILE TABLE` | load a CSV, JSON or Parquet file into TABLE, creating it if needed |
| `.dump ?TABLE?` | print the database (or a table) as SQL |
| `.summary TABLE\|FILE` | show each column's type, share of NULLs, minimum and maximum |
| `.files PATTERN` | list the files matching PATTERN and the columns in which they differ |

### Scripts and the system

| Command | What it does |
|---|---|
| `.read FILE` | run the commands in FILE |
| `.save NAME`, `.run NAME` | keep the last statement under a name, and run it again (see [Saved queries](#saved-queries)) |
| `.print TEXT` | print TEXT |
| `.echo on\|off` | print each command before it runs |
| `.bail on\|off` | stop at the first error |
| `.log FILE\|off` | write a line to FILE for each statement (see [Log what runs](#log-what-runs-log)) |
| `.cd DIRECTORY` | change the working directory |
| `.shell CMD ARGS...`, `.system CMD ARGS...` | run a command in the system shell |
| `.safe_mode` | turn on safe mode |
| `.show` | print the current settings |
| `.version`, `.about` | print the version, or a short description |
| `.help ?PATTERN?` | list commands; `.help shortcuts` lists the keys |
| `.quit`, `.exit ?CODE?` | leave the shell |

### Colors

| Command | What it does |
|---|---|
| `.highlight on\|off` | syntax highlighting of what you type |
| `.highlight_mode mixed\|dark\|light` | colors for a dark or light terminal |
| `.highlight_errors on\|off` | color in error messages |
| `.highlight_results on\|off` | color in results |
| `.highlight_colors COMPONENT COLOR` | the color of one element (keywords, strings, ...) |
| `.display_colors` | show the colors you can use and their names |

The shell also accepts these commands, which do nothing yet, so that scripts with them run: `.auto_format`, `.binary`,
`.maxbytes`, `.maxcellwidth`, `.progress_bar`, `.read_line_version` and `.render_errors`. At the prompt they say that they have no
effect. `.connect_command`, `.manual`, `.multiline`, `.serve_command`, `.singleline`, `.ui_command` and `.web` fail with
"unsupported in the current version of the CLI". `.help` and Tab name none of them; in version 0.4.2 they still do.

### Long results: `.pager`

At the prompt, a result that does not fit the window opens in a pager, `less`, where you can scroll with the arrow keys and the
space bar, search with `/` and leave with `q`. This happens when a result has 50 lines or more and is higher than the window, or
when a box is wider than the window, as `.last` often draws it. In the default mode a long result is
shortened to 40 rows, so it is printed as always; `.last` shows all of it in the pager.

| Command | What it does |
|---|---|
| `.pager` | show the settings |
| `.pager automatic` | use the pager for results that do not fit (the default) |
| `.pager on` | use it for every result |
| `.pager off` | never use it |
| `.pager set_row_threshold N` | use it for results with N lines or more |
| `.pager 'less -SR'` | the command to run |

Without a command set here, the shell runs what `PINTAILDB_PAGER` or `PAGER` names, or `less -SRX`. On Windows, and where
`less` is not installed, there is no default: results are printed until you set one. Scripts, pipes, `-c` and `-safe` never use
a pager.
Version 0.4.2 doesn't have this yet; it comes with a later version.

### The prompt: `.prompt`

The prompt shows the database you work in, `memory` when no file is open, with its schema if that is not `main`. A `*` after it
means that a transaction is open (`BEGIN` without `COMMIT` yet), a `!` that it failed and needs `ROLLBACK`:

```text,no-check
memory D ATTACH 'shop.db'; USE shop;
shop D BEGIN;
shop* D COMMIT;
shop D 
```

A file's database has the file's name, without folder and ending. One you `ATTACH` appears only once `USE` makes it the current
one; until then the prompt stays as it was. `memory` means that nothing is saved. Version 0.4.2 always shows `D`; this comes with a
later version.

`.prompt MAIN CONTINUE` sets other texts. The second one shows only where a statement gets higher than the window.
Put it in `~/.pintaildbrc` to keep
it. `.prompt 'D '` gives the short prompt of version 0.4.2 and before, and `.prompt` alone shows the texts in use. Parts of the
first text in brackets are filled in each time:

| Part | What it shows |
|---|---|
| `{setting:current_database}`, `{setting:current_schema}` | the database, the schema |
| `{setting:current_database_and_schema}` | both, without the schema if it is `main` |
| `{setting:transaction}` | `*` in an open transaction, `!` in a failed one |
| `{sql:SELECT ...}` | the value of a query, which runs on a connection of its own |
| `{color:NAME}` | color what follows; also `bold`, `underline` and `reset` |
| `{highlight_element:prompt}` | the color that `.highlight_colors` sets for the prompt |
| `{max_length:N}` | cut the prompt after N characters |

Write `\{` for a bracket itself. For example, a prompt with the time:

```text,no-check
.prompt "{sql:SELECT strftime(now(), '%H:%M')} {setting:current_database} D "
```

### Load a file into a table

```bash,run
printf "city,population\nOslo,709000\nBergen,291000\n" > cities.csv
pintaildb shop.db
```

<!-- doccheck: db shop.db -->
```sql
.import cities.csv cities
.tables
```

```text
 ─────────────── shop ──────────────── 
 ─────────────── main ──────────────── 
┌───────────────┐┌────────────────────┐
│     items     ││       cities       │
│               ││                    │
│ id    integer ││ city       varchar │
│ name  varchar ││ population bigint  │
│ price decimal ││                    │
│               ││       2 rows       │
│    3 rows     │└────────────────────┘
└───────────────┘
```

```sql
.schema cities
```

```text
CREATE TABLE cities(
    city VARCHAR,
    population BIGINT
);
```

`.import` picks the reader from the file's extension. `--csv`, `--json` or `--parquet` chooses it, and other
`--name value` pairs are passed to the reader, as in `read_csv`.

`.summary` takes a table, a file or a pattern of files, and reads Parquet files by column name. It is a short form of
`SUMMARIZE`.

`.files` lists the files that match a pattern, the first 20 by name, and says whether they have the same columns. That helps when
reading several files fails because their columns differ: each column that is missing from some of them or has more than one type
is shown, with the first and last file of each:

```text
.files 'trips/*.parquet'
```

For Parquet files it then prints the `read_parquet(..., union_by_name = true)` query that reads them together.

`.files *.db` lists database files. One with a single table is compared by the columns of that table. One with several is listed
with their names and not compared; `.open` it and use `.tables` to see what is inside. Version 0.4.2 gives only the number of
files, and stops at a database with several tables.

## Output modes

The default mode, `duckbox`, draws a table with the column types under the names. A long result shows its first and
last rows, with a count of the rows under the table; `.maxrows` sets how many it shows and `.last` shows the whole
result. `.mode` with no match lists the modes:

| Mode | Output |
|---|---|
| `duckbox` | a table with types; long results are cut in the middle (the default) |
| `box` | a table drawn with box characters |
| `table` | a table drawn with `+`, `-` and `\|` |
| `column` | columns lined up, no borders |
| `csv` | comma-separated values |
| `tabs` | tab-separated values |
| `list` | values separated by `\|` (see `.separator`) |
| `line` | one value per line, `name = value` |
| `json` | a JSON array of objects |
| `jsonlines` | one JSON object per line |
| `markdown` | a Markdown table |
| `html` | an HTML `<table>` |
| `latex` | a LaTeX `tabular` |
| `insert` | `INSERT` statements (`.mode insert TABLE` names the table) |
| `quote` | values quoted as SQL literals |
| `ascii` | columns and rows separated by the 0x1F and 0x1E characters |
| `tcl` | TCL list elements |
| `trash` | no output (the query still runs) |

Some examples:

```bash,run
pintaildb -csv shop.db -c "SELECT id, name, price FROM items WHERE id <= 2"
```

```text
id,name,price
1,pen,1.50
2,notebook,4.25
```

```bash,run
pintaildb -markdown shop.db -c "SELECT id, name, price FROM items WHERE id <= 2"
```

```text
| id |   name   | price |
|---:|----------|------:|
| 1  | pen      | 1.50  |
| 2  | notebook | 4.25  |
```

```bash,run
pintaildb -line shop.db -c "SELECT id, name, price FROM items WHERE id <= 2"
```

```text
   id = 1
 name = pen
price = 1.50

   id = 2
 name = notebook
price = 4.25
```

In the shell:

```sql
.mode jsonlines
SELECT id, name FROM items WHERE id <= 2;
.mode insert items_copy
SELECT * FROM items WHERE id = 1;
.mode duckbox
```

```text
{"id":1,"name":"pen"}
{"id":2,"name":"notebook"}
INSERT INTO items_copy(id,name,price) VALUES(1,'pen',1.50);
```

`.mode duckbox` goes back to the default table.

In the default table, `.thousand_sep` groups digits, and `.large_number_rendering all` writes large numbers in words:

```sql
.thousand_sep ,
SELECT 1234567.891 AS x, 9876543210 AS y;
```

```text
┌───────────────┬───────────────┐
│       x       │       y       │
│ decimal(10,3) │     int64     │
├───────────────┼───────────────┤
│ 1,234,567.891 │ 9,876,543,210 │
└───────────────┴───────────────┘
```

## Time a query

After each statement you type at the prompt, the shell prints how many rows it gave or wrote, and the time it ran, without the
time to show the result:

```text,no-check
memory D INSERT INTO items FROM range(5);
5 rows inserted in 3 ms
```

Only a terminal gets this line, not a file, a pipe, `-c` or `.read`. In modes such as `csv` or `json` it follows only statements
that give no rows, so you can copy a result as it is. `.status off` turns it off.
Version 0.4.2 doesn't have this yet; it comes with a later version.

`.timer on` prints the time each statement took: the wall-clock time (`real`) and the CPU time of the process
(`user`, `sys`), in seconds. `.timer on DIGITS` sets how many decimals the real time has (default 3).

```sql
.timer on
SELECT sum(range) AS total FROM range(10000000);
.timer off
```

```text,no-check
┌────────────────┐
│     total      │
│     int128     │
├────────────────┤
│ 49999995000000 │
└────────────────┘
Run Time (s): real 0.019 user 0.016261 sys 0.001403
```

`.timer off` stops it.

## Run a file: `.read`

`.read FILE` runs the SQL and dot commands in FILE, as if you had typed them. It stops at the first error in the
file. A file may `.read` another, but not itself.

```sql
.read report.sql
```

```text
┌──────────┬──────────────┐
│   name   │    price     │
│ varchar  │ decimal(6,2) │
├──────────┼──────────────┤
│ pen      │         1.50 │
│ notebook │         4.25 │
│ bag      │        19.99 │
└──────────┴──────────────┘
```

## Write results to a file: `.output` and `.once`

`.output FILE` sends every result after it to FILE, until `.output` with no file sends them back to the screen.
`.once FILE` sends only the next result to FILE. The results are written in the current mode, so set the mode first:

```sql
.mode csv
.once cheap.csv
SELECT name, price FROM items WHERE price < 5;
SELECT 'back on screen' AS msg;
```

```text
msg
back on screen
```

`cheap.csv` then holds:

```text
name,price
pen,1.50
notebook,4.25
```

A FILE that starts with `|` is a command, which gets the output on its standard input. `.once -e` opens the next
result in a text editor (from `PINTAILDB_EDITOR`, `EDITOR` or `VISUAL`; `vi` when none is set), and `.once -x` (or
`.excel`) opens it as CSV in your spreadsheet program. `--bom` puts a UTF-8 byte-order mark at the start of the
file.

## Log what runs: `.log`

`.log statements.log` writes a line for each SQL statement that runs from then on: when it started (in UTC), how long it took,
the statement, and `ok` or the error. The file is written on at its end. `.log stdout` and `.log stderr` write to the terminal
instead, and `.log off` stops it.

```text
2027-01-01 16:20:12.5 UTC | 0.012 s | SELECT count(*) FROM orders; | ok
2027-01-01 16:20:15.1 UTC | 0.001 s | FROM ordrs; | error: Catalog Error: Table with name ordrs does not exist!
```

A statement that carries a password or a key, such as `CREATE SECRET`, is not written out, as far as the shell recognizes it (see
[Editing, history and keys](#editing-history-and-keys)). In version 0.4.2, `.log` does nothing.

## SQL that only the shell has

The name of a table or view alone runs as a query for all of it, also with its schema and database:

```sql
CREATE TABLE ducks AS SELECT * FROM (VALUES ('pintail'), ('teal')) v(name);
ducks;
```

`getenv('NAME')` gives the environment variable `NAME`, or an empty text if it is not set:

```bash,run
REGION=north pintaildb -csv -c "SELECT getenv('REGION') AS region"
```

```text
region
north
```

It is refused in safe mode and with `enable_external_access` off. `shell_history()` is a table of what you typed at the prompt,
with the columns `id`, the number that `.history` shows, and `sql`. In a script it is empty.

```sql,no-run
SELECT id, sql FROM shell_history() WHERE sql ILIKE '%orders%';
```

Version 0.4.2 has none of these three.

## The init file

When the shell starts, it first runs `~/.pintaildbrc`, if the file exists. Put the dot commands and SQL you want in
every session there. `-init FILE` runs another file in its place, which is a handy way to try one out:

```bash,run
printf '.mode markdown\n.nullvalue (null)\n' > settings.sql
pintaildb -init settings.sql -c "SELECT 1 AS a, NULL::VARCHAR AS b"
```

```text
| a |   b    |
|--:|--------|
| 1 | (null) |
```

`-no-init` runs no init file at all. Options on the command line, such as `-csv`,
apply after the init file, so they win over it. When a statement in the init file fails, the shell stops there and
exits.

## Safe mode

`-safe` or `.safe_mode` turns on safe mode, for running SQL you don't trust. The shell then refuses `.open`,
`.read`, `.import`, `.output`, `.once`, `.excel`, `.cd`, `.save`, `.run` and `.log`, and SQL can't read or write files or call
`getenv`. Safe mode can't be turned off in the session.

```bash,run
pintaildb -safe -c "SELECT * FROM 'cities.csv'"
```

```text
Permission Error: Cannot access file "cities.csv" - file system operations are disabled by configuration
```

## Editing, history and keys

At a terminal, the shell has a line editor. The commands you type are kept in `~/.pintaildb_history` (set
`PINTAILDB_HISTORY` to use another file), and Up and Down move through them. Each one is saved as it starts. The shell keeps
the last 1000.

A command that carries a password or a key is not written to that file: `CREATE SECRET`, a value given for a name such as
`password`, `token` or `secret_access_key`, or an address like `postgres://user:password@host`. Up and `.history` still have it
until you leave the shell. A command that only mentions such a word, such as `SELECT password_hash FROM users`, is saved. The
shell can't recognize every secret, for example one in the `VALUES` of an `INSERT`, and what is already in the file stays there
until you delete it. Version 0.4.2 saves every command; this comes with a later version.

`.history` lists them with numbers, and `.history 10` only the last ten. `.edit` opens the statement you are typing, or else the
last one, in a text editor, and `.edit 12` opens number 12 of that list; `\e` is short for `.edit`. Save and close the editor, and
the text is back at the prompt: change it further, or press Enter to run it. If the editor ends with an error (`:cq` in vi), the
statement stays as it was. The editor is the one that `PINTAILDB_EDITOR`, `EDITOR` or `VISUAL` names, with its options, such as
`code --wait`; `vi` when none is set.
Version 0.4.2 has neither command yet and keeps 100 commands; this comes with a later version.

Ctrl+C stops the query or dot command that is running, and the shell goes on with your data in place. If the work does not
stop, pressing Ctrl+C three times quits the shell. In a script, or with `-c` or `-f`, Ctrl+C ends the program.
In version 0.4.1 and before, Ctrl+C ends the shell.

### Statements of several lines

Enter adds a line while the statement is not finished. Up and Down move between its lines, so you can correct the first line
without typing the rest again; from the first line, Up goes on to the history, and Down comes back. Once the statement ends with a
semicolon, Enter runs it, whichever line the cursor is on. Ctrl+X adds a line to a finished statement. Ctrl+U clears the line the
cursor is on, and Ctrl+C drops the whole statement.

When a statement gets nearly as high as the window, the lines so far stay as they are and it goes on below them; `.edit` opens
all of it.
In version 0.4.2, each line is fixed once you press Enter; this comes with a later version.

### Keys

`.help shortcuts` lists the keys:

| Keys | What they do |
|---|---|
| Enter, Ctrl+J, Ctrl+G | submit the input, or add a line to an unfinished statement |
| Ctrl+C | cancel the input, or stop the query that is running |
| Ctrl+D | exit (on an empty line); otherwise delete the character under the cursor |
| Ctrl+X | insert a newline, also in a finished statement |
| Ctrl+L | clear the screen |
| Ctrl+Z | suspend the shell |
| Tab | complete |
| Ctrl+A / Home, Ctrl+E / End | go to the start or end of the line |
| Ctrl+B / Left, Ctrl+F / Right | move one character |
| Alt+B / Alt+Left, Alt+F / Alt+Right | move one word |
| Ctrl+H / Backspace | delete the character before the cursor |
| Ctrl+K | delete to the end of the line |
| Ctrl+U, Alt+R | delete the whole line |
| Ctrl+W, Alt+Backspace | delete the word before the cursor |
| Alt+D | delete the next word |
| Ctrl+T | swap the character under the cursor with the one before |
| Alt+T | swap the word with the one before |
| Alt+C, Alt+L, Alt+U | capitalize, lowercase or uppercase the next word |
| Alt+\\ | remove the spaces around the cursor |
| Up, Down | move between the lines of a statement, then through the history |
| Ctrl+P, Ctrl+N | the previous or next command in the history |
| Ctrl+R, Ctrl+S | search the history backward or forward |
| Ctrl+Up, Ctrl+Down | the first or last command in the history |
| Right, End | take over the grey suggestion (at the end of the input) |
| Alt+Right, Alt+F | take over one word of the grey suggestion |

### Saved queries

`.save NAME` keeps the last statement you typed, and `.run NAME` runs it again, also in a later session and on another database:

```text,no-check
shop D SELECT count(*) AS items FROM items;
shop D .save item_count
Saved item_count: SELECT count(*) AS items FROM items;
shop D .run item_count
```

`.run` alone lists the saved queries, and Tab completes their names. `.save --replace NAME` overwrites one, and
`.save --delete NAME` deletes it. A name has letters, digits, `_` and `-`; capitals make no difference.

`.run` also works in a script or from the command line: `pintaildb shop.db -c ".run item_count"`. `.save` works only at the
prompt.

Each query is a file of its own, such as `item_count.sql`, in the folder `.pintaildb_queries` in your home folder (set
`PINTAILDB_QUERIES` to use another one), so you can change it in an editor or copy it to another machine. A statement that
carries a password or a key is not saved; as with the history, the shell can't recognize every secret.
Version 0.4.2 doesn't have this yet; it comes with a later version.

### Suggestions from the history

As you type, the shell shows the rest of the last command that started the same way, in grey after the cursor. Right or End takes
it over, and Alt+Right takes one word of it. Enter runs only what you typed. A command of several lines is shown up to the end
of its line, with `…` after it, and is taken over whole. Commands that mention a secret,
password, token or access key, or have an address with a password (`postgres://user:password@host`), are not suggested.

`.render_completion off` turns the suggestions off; put it in `~/.pintaildbrc` to keep them off. They need color, so they are
off as well with `.highlight off` or `NO_COLOR`.
Version 0.4.2 doesn't have this yet, nor the hints for `exit` and `help` without the dot; both come with a later version.

### Completion

Tab completes what you are typing. At the start of a line that begins with `.` it completes dot commands. In SQL it
completes keywords, table and column names, functions, and file names inside quotes (`FROM 'ci` becomes
`FROM 'cities.csv'`). When only one choice fits, Tab takes it. When several fit, Tab fills in what they have in common, and a
second Tab lists them, each with its type or with what it is:

```text,no-check
D SELECT * FROM items WHERE 
id      integer       "name"  varchar       price   decimal(6,2)
```

Your own columns and tables come first. Once the query names its tables, only their columns are offered. Where nothing is
typed yet, functions are left out: type the first letters to see them. Names that only resemble what you typed are offered
when none starts with it.

Version 0.4.2 lists more, in alphabetical order; this comes with a later version.

The shell also completes:

- after a dot command, its argument: file names for `.read`, `.import`, `.open` and the like, table names for
  `.schema`, and mode names for `.mode`;
- after `table.` or an alias and a dot, that table's columns;
- the columns of the local files a query reads, as in `FROM 'trips.parquet' WHERE fa`.

The SQL suggestions come from the `sql_auto_complete` table function, which you can call yourself:

```sql
SELECT suggestion FROM sql_auto_complete('SELECT * FROM ''ci') LIMIT 3;
```

```text
┌─────────────┐
│ suggestion  │
│   varchar   │
├─────────────┤
│ cities.csv' │
│ cheap.csv'  │
└─────────────┘
```

### Syntax highlighting

As you type, the shell colors keywords, strings, numbers and comments. Error messages are colored too, with the
place of the error marked. `.highlight off` turns highlighting off; `.highlight_mode dark` or `light` picks colors for
your terminal's background. `.highlight_colors keyword red` changes the color of one element; with a wrong element
name it lists the names. Set the `NO_COLOR` environment variable to turn highlighting off.

## The notebook

`pintaildb notebook` opens the PintailDB notebook in your browser: SQL in cells, with tables, charts and query plans.
See [Notebook](notebook.md).
