# pintaildb-cli: design

For people working on the crate. To use it, see [`README.md`](README.md).

The `pintaildb` binary, the interactive SQL shell of PintailDB. It opens a database file (or one in memory), reads
SQL and dot commands from the terminal, a pipe, a file or the command line, and prints each result in the output
mode the user picked: the default box table, CSV, JSON, Markdown, HTML and others. At a terminal it gives line
editing, history, Tab completion and syntax colours. `pintaildb notebook` hands over to the notebook web app of
`pintaildb-notebook`. SQL runs through the public API of `pintaildb`; `pintaildb-parser` splits input into statements,
`pintaildb-common` supplies display widths, storage version names and the process allocator, and `pintaildb-core`
the JSON text of values for the `json` modes. No other crate depends on it.

## How input becomes output

```
terminal (rustyline: editing, history, Tab, colours)   or   pipe / -f file / -c / extra arguments
  │
  ▼
Shell::process_input       collect lines until a `;` ends the statement (sql_is_complete)
  │                        a line starting with `.` at the start of a statement is a dot command
  ├──► commands::do_meta_command ──► find the command in COMMANDS, run its handler
  ▼
Shell::execute_sql         pintaildb_parser::parse_ast_with_text: one (statement, text) per statement
  │
  ▼
Connection::query          one statement at a time; stop at the first error
  │
  ▼
render_result ──► box_renderer (duckbox) │ renderers (csv, json, markdown, ...) │ table_metadata (DESCRIBE)
  │
  ▼
stdout, or the file of `.output` / `.once` / `.excel`
```

## Design

**The shell is one struct around one connection.** `Shell` in `src/main.rs` holds the `Database`, its
`Connection`, the output mode and separators, the row and width limits, where output goes, and the settings of
`.bail`, `.echo`, `.timer` and the rest. Every dot command and every statement works on it. Options on the command
line are read in two passes: the ones that matter before the database opens (`-readonly`, `-safe`,
`-storage-version`, `-init`), then, after `~/.pintaildbrc` or the `-init` file has run, the ones that should win
over it (`-csv`, `-json`, `-c`, `-f`, ...). `-safe` turns off external access and locks the configuration.

**A statement ends at a `;` the shell can see.** Lines collect until one adds a `;` and `sql_is_complete` finds that
the text ends in a `;` outside quotes, nested block comments, line comments and dollar-quoted strings. Only then is
the text parsed, so a statement can span many lines and a `;` inside a string doesn't end it. The parser returns
each statement with its own text, and each runs on its own: a failure stops the rest, and its error is printed with
the line and position it points at (`format_error`). When the parser itself rejects the text, the shell still sends
it to the engine, so that the error aborts a transaction that is open, as it would for any other client. On errors,
`.bail` decides whether to stop; by default a file or the init file stops at its first error and the terminal
doesn't.

**A dot command is a row in one table.** `COMMANDS` in `src/commands.rs` lists each command's name, argument count,
handler, usage, help text and the shortest prefix that names it, so `.mo` is `.mode`. Running a command, `.help`,
Tab completion and the "Did you mean" of a typo all read that one table. Commands that list the catalog
(`.tables`, `.databases`, `.schema`, `.indexes`) are SQL queries on the connection (`pintaildb_columns()`,
`pragma_database_list`, `sqlite_master`, `pintaildb_indexes()`), so they show what the engine knows and the shell
keeps no catalog of its own.

**Output modes share one entry point and two renderers.** `RenderMode` names every mode. `render_result` sends
`duckbox` (the default), `explain` and `prettyprint` to `box_renderer`, and every other mode to `renderers::render`,
which first casts each value to text (or to JSON text for `json` and `jsonlines`) and then draws columns (`column`,
`table`, `box`, `markdown`, `latex`) or rows (`csv`, `list`, `line`, `html`, `insert`, `quote`, ...). Some results
skip the mode: INSERT, UPDATE, DELETE, MERGE and COPY only update the change counters, DESCRIBE in duckbox mode is
drawn as a table card by `table_metadata`, and EXPLAIN prints its plan text.

**The box table fits the terminal.** `box_renderer` measures every value by its display width. When a result has
more than `.maxrows` rows (40 by default), it shows that many: half from the top and half from the bottom, with three
lines of dots between (a result at most three rows over the limit is shown whole). When it is wider
than the terminal (or `.maxwidth`), it shortens the widest columns first and then drops columns from the middle
outwards, in their place a `…` column. The footer says what was left out, with the hint "use .last to show entire
result".
`.last` draws the last result again without those limits. The last result is also kept for SQL: a replacement scan
on the connection makes the table name `_` read it.

**A table name alone is a query.** `src/table_name.rs` looks at a line before the engine parses it, since a parse error ends an
open transaction. A statement that is only a name, and no statement by itself as `COMMIT` is, gets `FROM ` in front. If there is no
such table but the parser takes the name for a misspelled statement, the shell shows the parser's error.

**An unfinished statement stays in the line editor.** `EditorHelper`'s `validate` decides what Enter does: `goes_on` in
`src/multiline.rs` says whether the input is an unfinished statement, which gets another line, or something for the shell (a
finished statement, a dot command, `.edit`, `exit` without the dot). rustyline draws no prompt before the further lines and can't
draw an input higher than the window. So an input with no room left (`Window::has_room`) goes to the shell unfinished, which
keeps it in `sql` and reads on with the continuation prompt.

**Completion asks the engine.** Tab on a dot command completes from `COMMANDS`; Tab in SQL runs
`CALL sql_auto_complete(...)` on the shell's own connection, which the shell lends to the line editor while it
waits for a line. So completion knows the tables, columns and functions of the open database and the keywords that
can come next, and the shell keeps no list of its own. `src/completion.rs` decides which candidates Tab offers and
how much of the line one replaces.

**Highlighting is pure.** `highlight::Highlighter` returns coloured text and never writes. It colours SQL as it is
typed (`tokenize_sql`), dot commands (`tokenize_dot_command`) and error messages on stderr (`tokenize_error`), with
per-element colours set by `.highlight_colors` and dark, light or mixed palettes. Colours are off when `NO_COLOR` is
set, and error colours only go to a terminal unless `.highlight_errors` says otherwise.

**Output goes where the last command sent it.** `.output FILE` sends everything to a file, `.once` only the next
result. `.excel` and `.once -e` / `-x` write the next result to a temporary file, then open it with the system's
default program (`open`, `xdg-open` or `start`) and go back to the previous mode.

## Where to add things

| To add | Start in |
|---|---|
| a dot command | a `cmd(...)` row in `COMMANDS` and its handler in `src/commands.rs` |
| an output mode | a `RenderMode` variant and its name in `src/main.rs`, its parsing in `Shell::set_output_mode`, and its drawing in `src/renderers.rs` |
| a command-line option | `OPTIONS` in `src/main.rs`, and its handling in one of the two passes of `run()` |
| a keyboard shortcut | `SHELL_SHORTCUTS` and `bind_shortcuts` in `src/shortcuts.rs` |
| a colour element | the `highlight_elements!` table in `src/highlight.rs` |

## Files

Every source and test file.

### `src/`

| File | What it does |
|---|---|
| `src/main.rs` | The shell: `run()` parses the options and runs the init file and input loop; `Shell` holds the connection and the output settings, runs statements (`execute_statement`) and renders their results (`render_result`); `RenderMode` lists the output modes; `Interactive` and `ReaderInput` read lines from the line editor or a pipe; `format_error` prints errors. |
| `src/commands.rs` | The dot commands (`.mode`, `.headers`, `.read`, `.import`, `.tables`, ...): the `COMMANDS` table, `do_meta_command` that parses and runs one, and `metadata_completions` for Tab. |
| `src/completion.rs` | Tab completion: `completions` takes dot commands from the command table and SQL from `sql_auto_complete` on the shell's connection; `offered` and `replaced_end` decide what Tab inserts or lists. |
| `src/highlight.rs` | Colours: `Highlighter` keeps the per-element colours and dark/light/mixed modes, highlights SQL (`tokenize_sql`), dot commands (`tokenize_dot_command`) and errors (`tokenize_error`), and serves `.highlight*` and `.display_colors`. Pure: it returns text and never writes. |
| `src/renderers.rs` | The output modes other than the box table (`csv`, `json`, `jsonlines`, `markdown`, `html`, `insert`, `line`, `list`, `latex`, ...): `convert` casts a result's values to text and `render` draws it for a `RenderMode`. |
| `src/box_renderer.rs` | The default box table: `render` lays out a result with box characters, `BoxRendererConfig` holds the row and width limits, columns and rows that don't fit are elided, and `try_format_large_number` writes a large number in words ("1.23 million"). |
| `src/box_renderer/json.rs` | `format_value`: pretty-prints a nested or JSON value over several lines when its column is too narrow for it. |
| `src/box_renderer/tests.rs` | Tests of the box renderer's output for many result shapes and width limits. |
| `src/saved.rs` | `.save` and `.run`: statements kept as files `NAME.sql` in the user's folder, which is readable only by them. |
| `src/multiline.rs` | What Enter does to a statement of several lines: `goes_on`, and `Window::has_room` for the height of the input. |
| `src/shortcuts.rs` | Keyboard shortcuts: `SHELL_SHORTCUTS` is the table `.help shortcuts` prints, and `bind_shortcuts` binds the same keys in rustyline. |
| `src/table_metadata.rs` | `render_table_metadata`: draws a box per table (columns, types, constraints, estimated rows) grouped by database and schema, packed side by side, from `TableInfo`s and a `MetadataConfig`; used by `.tables`, `.databases` and `DESCRIBE`. |
| `src/table_metadata/tests.rs` | Tests of the table-metadata renderer against the expected outputs in the `.txt` files beside it. |
| `src/highlight/tests.rs` | Tests of error and SQL highlighting, colour commands and `.display_colors` against the expected outputs in the `.txt` files beside it. |
| `src/highlight/*.txt` | Expected `.display_colors` outputs (plain, bold-underline, underline). |
| `src/table_metadata/*.txt` | Expected `.tables` / `DESCRIBE` drawings (TPC-H tables, long names, several databases, width limits, ...). |

### `tests/`

| File | What it does |
|---|---|
| `tests/command_help.rs` | Runs the binary and checks `.help` and the help a dot command prints after a bad option. |
| `tests/excel_output.rs` | Runs the binary and checks that `.excel` and `.once -e` write the next result to a temporary file and open it. |
| `tests/shell_sql.rs` | Runs the binary with a table name alone as a statement, `getenv`, and `.log`. |
| `tests/shell_history.rs` | Queries `shell_history()` at a prompt on a pseudo-terminal. |
| `tests/without_effect.rs` | Types dot commands that do nothing yet on a pseudo-terminal, where they say so. |
| `tests/saved_queries.rs` | Saves, runs, lists and deletes a query on a pseudo-terminal, and runs it from a script. |
| `tests/multiline.rs` | Types statements of several lines on a pseudo-terminal: changing an earlier line, the history, a paste, one higher than the window. |
| `tests/parameters.rs` | Runs the binary and checks that a statement with a `?` parameter is refused, and one with a `?` in a MATCH_RECOGNIZE pattern is not. |
